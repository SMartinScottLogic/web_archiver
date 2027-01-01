use std::{
    error::Error,
    fs::{File, create_dir_all},
    io::Write as _,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Result;
use common::types::FetchTask;
use email::{FromHeader, mimeheaders::MimeContentTypeHeader};
use mailparse::parse_content_disposition;
use reqwest::{
    Response, StatusCode,
    header::{CONTENT_DISPOSITION, CONTENT_TYPE},
};
use tokio::sync::mpsc::Sender;
use tracing::{debug, debug_span, error, info, instrument};
use uuid::Uuid;

use crate::{extractor::FetchedPage, frontier::db::frontier::FrontierDbTrait, settings::CONFIG};

#[instrument(
    name = "fetch_worker",
    level = "debug",
    skip(tx, db, client),
    fields(url = %task.url)
)]
pub async fn worker_loop_single<DB>(
    task: FetchTask,
    tx: Sender<FetchedPage>,
    tx_failed: Sender<FetchTask>,
    db: Arc<DB>,
    client: &reqwest::Client,
) where
    DB: FrontierDbTrait,
{
    let url = task.url.clone();
    debug!("Fetching page {} ...", &url);
    match fetch_page(client, &url).await {
        Ok((Some((major, _minor)), _, body)) if major == "text" => {
            let body_bytes = body.len();
            let retry_task = task.clone();
            let fetched = FetchedPage {
                task,
                status_code: 200,
                content_type: None,
                fetch_time: CONFIG.get().unwrap().archive_time,
                body: std::sync::Arc::new(body),
            };
            debug!("Fetched page successfully: {}", url);

            debug!(
                url = %url,
                body_bytes,
                queue_capacity = tx.capacity(),
                queue_max_capacity = tx.max_capacity(),
                "Worker sending page to extractor"
            );
            if let Err(e) = tx.send(fetched).await {
                error!("Failed to send page to extractor: {}", e);
                record_failure(&retry_task, true, db.as_ref(), &tx_failed).await;
            }
        }
        Ok((content_type, filename, body)) => {
            debug!(
                url = %url,
                body_bytes = body.len(),
                "Fetched non-HTML content"
            );
            if let Err(err) = save_content(task.clone(), &filename, &body, content_type, db.clone())
            {
                error!(?err, ?filename, "save content");
                record_failure(&task, true, db.as_ref(), &tx_failed).await;
            }
        }
        Err(err) => {
            let retryable = is_retryable_fetch_error(&err);
            if contains_enhance_your_calm(&err) {
                info!("ENHANCE_YOUR_CALM received for {}.", url);
            } else {
                error!("Failed to fetch {}: {:?}", url, err);
            }
            record_failure(&task, retryable, db.as_ref(), &tx_failed).await;
        }
    }
}

fn is_retryable_fetch_error(err: &reqwest::Error) -> bool {
    match err.status() {
        Some(status) => {
            status.is_server_error()
                || status == StatusCode::REQUEST_TIMEOUT
                || status == StatusCode::TOO_MANY_REQUESTS
        }
        None => !err.is_builder(),
    }
}

async fn record_failure<DB: FrontierDbTrait>(
    task: &FetchTask,
    retryable: bool,
    db: &DB,
    tx_failed: &Sender<FetchTask>,
) {
    match db.fail_url(task.url_id, retryable) {
        Ok(true) => {
            if let Err(err) = tx_failed.send(task.clone()).await {
                error!(url = %task.url, ?err, "Failed to report terminal URL failure");
            }
        }
        Ok(false) => {}
        Err(err) => error!(url = %task.url, ?err, "Failed to record URL failure"),
    }
}

fn contains_enhance_your_calm(err: &reqwest::Error) -> bool {
    let mut source = err.source();
    while let Some(inner) = source {
        let text = inner.to_string();
        debug!("inner: {}", text);
        if text.contains("ENHANCE_YOUR_CALM") {
            return true;
        }
        if text.contains("detected excessive load generating behavior") {
            return true;
        }
        source = inner.source();
    }
    false
}

#[instrument(
    name = "save_content",
    level = "debug",
    skip(body, db),
    fields(
        filename = ?filename,
        binary_size = body.len(),
        content_type = ?content_type
    )
)]
fn save_content<DB>(
    task: FetchTask,
    filename: &Path,
    body: &[u8],
    content_type: Option<(String, String)>,
    db: Arc<DB>,
) -> Result<()>
where
    DB: FrontierDbTrait,
{
    debug!(
        binary_size = body.len(),
        ?filename,
        ?content_type,
        "other content_type"
    );

    {
        let filesystem_span = debug_span!("save_content.filesystem");
        let _filesystem_guard = filesystem_span.enter();
        create_dir_all(filename.parent().unwrap())?;
        let mut file = File::create(filename)?;
        file.write_all(body)?;
    }

    info!(?filename, ?content_type, "media file");

    {
        let database_span = debug_span!("save_content.database");
        let _database_guard = database_span.enter();
        db.mark_url(task.url_id, "complete_media")?;
    }

    Ok(())
}

#[instrument(
    name = "http_fetch",
    level = "debug",
    skip(client),
    fields(url = %url)
)]
async fn fetch_page(
    client: &reqwest::Client,
    url: &str,
) -> Result<(Option<(String, String)>, PathBuf, Vec<u8>), reqwest::Error> {
    let resp = client.get(url).send().await?.error_for_status()?;

    let content_type = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|content_type| content_type.to_str().ok())
        .and_then(|content_type| MimeContentTypeHeader::from_header(content_type.to_string()).ok())
        .map(|content_type| content_type.content_type);
    let filename = generate_filename(&resp, content_type.as_ref());
    let bytes = resp.bytes().await?;

    Ok((content_type, filename, bytes.to_vec()))
}

fn generate_filename(response: &Response, content_type: Option<&(String, String)>) -> PathBuf {
    let media_dir = media_directory(Path::new(&CONFIG.get().unwrap().archive_dir), content_type);
    if let Some(name) = response.url().path().split('/').next_back() {
        let filename = media_dir.join(name);
        if !filename.exists() {
            return filename;
        }
    }

    if let Some((_, name)) = response
        .headers()
        .get(CONTENT_DISPOSITION)
        .and_then(|content_disposition| {
            debug!(?content_disposition, "content_disposition");
            content_disposition.to_str().ok()
        })
        .map(parse_content_disposition)
        .map(|content_disposition| content_disposition.params)
        .and_then(|params| {
            params
                .clone()
                .into_iter()
                .find(|(k, _v)| k.eq_ignore_ascii_case("filename"))
        })
    {
        let filename = media_dir.join(name);
        if !filename.exists() {
            return filename;
        }
    }

    if let Some((_, name)) = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|content_type| {
            debug!(?content_type, "content_type");
            content_type.to_str().ok()
        })
        .and_then(|content_type| MimeContentTypeHeader::from_header(content_type.to_string()).ok())
        .map(|content_type| content_type.params)
        .and_then(|params| {
            params
                .clone()
                .into_iter()
                .find(|(k, _v)| k.eq_ignore_ascii_case("name"))
        })
    {
        let filename = media_dir.join(name);
        if !filename.exists() {
            return filename;
        }
    }

    loop {
        let uuid = Uuid::new_v4();
        let filename = media_dir.join(format!("{}.raw.child", uuid));
        if !filename.exists() {
            break filename;
        }
    }
}

fn media_directory(archive_dir: &Path, content_type: Option<&(String, String)>) -> PathBuf {
    let media_dir = archive_dir.join("media");
    match content_type {
        Some((major, minor)) => media_dir.join(format!("{major}-{minor}")),
        None => media_dir,
    }
}

#[cfg(test)]
mod tests {
    use common::types::{FetchTask, Priority};
    use tempfile::tempdir;
    use tokio::sync::mpsc;

    use crate::{
        frontier::db::frontier::MockFrontierDbTrait, settings::test_setup::setup_test_config,
    };

    use super::*;

    #[tokio::test]
    async fn test_fetch_page_invalid_url() {
        let client = reqwest::Client::new();
        let result = fetch_page(&client, "https://invalid.example.com").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_fetch_page_rejects_http_error_status() {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            let _ = stream.read(&mut request).await.unwrap();
            stream
                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
        });

        let result = fetch_page(
            &reqwest::Client::new(),
            &format!("http://{address}/missing"),
        )
        .await;
        server.await.unwrap();
        let error = result.unwrap_err();
        assert_eq!(error.status(), Some(StatusCode::NOT_FOUND));
        assert!(!is_retryable_fetch_error(&error));
    }

    #[tokio::test]
    async fn test_fetch_page_retries_server_error_status() {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            let _ = stream.read(&mut request).await.unwrap();
            stream
                .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
        });

        let result = fetch_page(
            &reqwest::Client::new(),
            &format!("http://{address}/unavailable"),
        )
        .await;
        server.await.unwrap();
        let error = result.unwrap_err();
        assert_eq!(error.status(), Some(StatusCode::SERVICE_UNAVAILABLE));
        assert!(is_retryable_fetch_error(&error));
    }

    #[tokio::test]
    async fn test_worker_loop_single_sends_fetched() {
        setup_test_config();

        // Use a known good URL for testing (httpbin.org is reliable for tests)
        let task = FetchTask {
            article_id: 0,
            url_id: 1,
            url: "https://httpbin.org/html".to_string(),
            depth: 0,
            priority: Priority::default(),
            discovered_from: None,
            use_playwright: false,
        };
        let db = MockFrontierDbTrait::new();
        let (tx, mut rx) = mpsc::channel(1);
        let (tx_failed, mut rx_failed) = mpsc::channel(1);
        let client = reqwest::Client::new();
        worker_loop_single(task, tx, tx_failed, Arc::new(db), &client).await;
        // Should receive a FetchedPage
        let fetched = rx.try_recv().unwrap();
        assert_eq!(fetched.status_code, 200);
        assert!(!fetched.body.is_empty());
        assert!(rx_failed.try_recv().is_err());
    }

    #[tokio::test]
    async fn test_worker_marks_invalid_request_terminal() {
        let task = FetchTask {
            article_id: 1,
            url_id: 19,
            url: "not a valid URL".to_string(),
            depth: 0,
            priority: Priority::default(),
            discovered_from: None,
            use_playwright: false,
        };
        let mut db = MockFrontierDbTrait::new();
        db.expect_fail_url()
            .withf(|url_id, retryable| *url_id == 19 && !retryable)
            .times(1)
            .returning(|_, _| Ok(true));
        let (tx, mut rx) = mpsc::channel(1);
        let (tx_failed, mut rx_failed) = mpsc::channel(1);

        worker_loop_single(task, tx, tx_failed, Arc::new(db), &reqwest::Client::new()).await;

        assert!(rx.try_recv().is_err());
        assert_eq!(rx_failed.try_recv().unwrap().url_id, 19);
    }

    #[test]
    fn test_saving_media_marks_only_its_url_complete_media() {
        let dir = tempdir().unwrap();
        let filename = dir.path().join("media").join("image.png");
        let mut db = MockFrontierDbTrait::new();
        db.expect_mark_url()
            .withf(|url_id, status| *url_id == 19 && status == "complete_media")
            .times(1)
            .returning(|_, _| Ok(()));
        db.expect_mark_article().times(0);
        let task = FetchTask {
            article_id: 7,
            url_id: 19,
            url: "https://example.com/image.png".to_string(),
            depth: 0,
            priority: Priority::default(),
            discovered_from: None,
            use_playwright: false,
        };

        save_content(
            task,
            &filename,
            b"image bytes",
            Some(("image".to_string(), "png".to_string())),
            Arc::new(db),
        )
        .unwrap();

        assert_eq!(std::fs::read(filename).unwrap(), b"image bytes");
    }

    #[test]
    fn test_media_directory_uses_full_content_type() {
        let content_type = ("image".to_string(), "png".to_string());
        let media_dir = media_directory(Path::new("archive"), Some(&content_type));
        assert_eq!(media_dir, PathBuf::from("archive/media/image-png"));
    }

    #[test]
    fn test_media_directory_without_content_type_uses_media_root() {
        let media_dir = media_directory(Path::new("archive"), None);
        assert_eq!(media_dir, PathBuf::from("archive/media"));
    }
}
