use crate::booru::BooruSiteRegistry;
use crate::bot::{
    notifier::{Notifier, ThrottledBot},
    BotHandler,
};
use crate::cache::FileCacheManager;
use crate::config::{BooruSiteConfig, EhentaiConfig, MultiDelivery};
use crate::db::entities::telegraph_rewrites;
use crate::db::repo::{tests_helpers::setup_test_db, Repo};
use crate::db::types::UserRole;
use crate::pixiv::{client::PixivClient, downloader::Downloader};
use crate::scheduler::{
    CollectionEngine, CollectionEngineConfig, CollectionSource, TelegraphRewriteWorker,
};
use async_trait::async_trait;
use image::ImageEncoder;
use media_publish::{
    ImageUploadInput, ImageUploader, IpfS3PreviewRewriteConfig, PixiUploader, TelegraphClient,
    TelegraphImageUrlPair, TelegraphPublisher,
};
use sea_orm::{ConnectionTrait, DbBackend, EntityTrait, Statement};
use serde_json::{json, Value};
use std::io::{Cursor, Read};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use teloxide::adaptors::throttle::Limits;
use teloxide::prelude::*;
use tokio::sync::mpsc;
use tokio::time::timeout;
use wiremock::matchers::{method, path, path_regex, query_param};
use wiremock::{Mock, MockBuilder, MockServer, Request, ResponseTemplate};

const DELIVERY_TIMEOUT: Duration = Duration::from_secs(15);

fn png(rgb: [u8; 3]) -> Vec<u8> {
    let mut bytes = Vec::new();
    image::codecs::png::PngEncoder::new(&mut bytes)
        .write_image(&rgb, 1, 1, image::ExtendedColorType::Rgb8)
        .unwrap();
    bytes
}

fn multipart_parts(request: &Request) -> Vec<(&str, &[u8])> {
    let boundary = request.headers["content-type"]
        .to_str()
        .unwrap()
        .strip_prefix("multipart/form-data; boundary=")
        .unwrap();
    let delimiter = regex::bytes::Regex::new(&regex::escape(&format!("--{boundary}"))).unwrap();
    delimiter
        .split(&request.body)
        .filter_map(|part| {
            let end = part.windows(4).position(|bytes| bytes == b"\r\n\r\n")?;
            let headers = std::str::from_utf8(&part[..end]).unwrap();
            Some((headers, part[end + 4..].strip_suffix(b"\r\n").unwrap()))
        })
        .collect()
}

fn assert_zip<'a>(
    parts: &[(&str, &[u8])],
    chat_id: ChatId,
    expected: impl ExactSizeIterator<Item = (u64, &'a [u8])>,
) {
    let chat = chat_id.0.to_string();
    assert!(parts.iter().any(|(headers, bytes)| {
        headers.contains("name=\"chat_id\"") && *bytes == chat.as_bytes()
    }));
    let files: Vec<_> = parts
        .iter()
        .filter_map(|(headers, bytes)| headers.contains("; filename=").then_some(*bytes))
        .collect();
    let [zip] = files.as_slice() else {
        panic!("expected one file in Telegram SendDocument");
    };
    let mut archive = zip::ZipArchive::new(Cursor::new(*zip)).unwrap();
    assert_eq!(archive.len(), expected.len());
    for (index, (id, expected)) in expected.enumerate() {
        let mut entry = archive.by_index(index).unwrap();
        assert_eq!(
            entry.name().unwrap().split_once('_').unwrap().1,
            format!("{id}.png")
        );
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes.as_slice(), expected);
    }
}

async fn mock_pool(server: &MockServer, id: u64, posts: &[(u64, &str)], requests: u64) {
    let base = server.uri();
    let ids: Vec<_> = posts.iter().map(|(id, _)| id).collect();
    Mock::given(method("GET"))
        .and(path(format!("/pools/{id}.json")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": id, "name": "Moonrise", "post_count": posts.len(), "post_ids": ids
        })))
        .expect(requests)
        .mount(server)
        .await;
    for batch in posts.chunks(50) {
        let ids = batch
            .iter()
            .map(|(id, _)| id.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let response: Vec<_> = batch
            .iter()
            .rev()
            .map(|(id, image)| {
                json!({
                    "id": id,
                    "file_url": format!("{base}/pool-images/{id}/{image}.png"),
                    "file_ext": "png"
                })
            })
            .collect();
        Mock::given(method("GET"))
            .and(path("/posts.json"))
            .and(query_param("tags", format!("id:{ids} status:any")))
            .and(query_param("limit", batch.len().to_string()))
            .and(query_param("page", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(response))
            .expect(requests)
            .mount(server)
            .await;
    }
}

async fn job_status(repo: &Repo, job_id: i64) -> Option<String> {
    repo.db()
        .query_one(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "SELECT status FROM collection_jobs WHERE id = ?",
            [job_id.into()],
        ))
        .await
        .unwrap()
        .map(|row| row.try_get_by_index(0).unwrap())
}

async fn wait_for_job_status(repo: &Repo, job_id: i64, expected: Option<&str>) {
    timeout(DELIVERY_TIMEOUT, async {
        while job_status(repo, job_id).await.as_deref() != expected {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("collection job {job_id} did not reach {expected:?}"));
}

fn collection_harness(
    repo: Arc<Repo>,
    bot: ThrottledBot,
    base: &str,
    cache: &Path,
) -> (BotHandler, CollectionEngine) {
    let site: BooruSiteConfig = serde_json::from_value(json!({
        "name": "pool-test", "engine_type": "danbooru", "base_url": base
    }))
    .unwrap();
    let pixiv_client = PixivClient::new("fake".into()).unwrap();
    let downloader = Arc::new(Downloader::new(
        reqwest::Client::new(),
        FileCacheManager::new(cache, 7),
    ));
    let booru_registry = BooruSiteRegistry::from_configs(&[site]);
    let wakeup = Arc::new(tokio::sync::Notify::new());
    let telegraph = TelegraphPublisher::new(
        Arc::new(TelegraphClient::new_with_urls(
            "fake".into(),
            format!("{base}/unused-upload"),
            base.into(),
        )),
        Arc::new(PixiUploader::new_with_url(format!("{base}/image-host"))),
    );
    let handler = BotHandler::new(crate::bot::BotHandlerConfig {
        repo: repo.clone(),
        pixiv_client: Some(pixiv_client.clone()),
        notifier: Notifier::new(bot.clone(), downloader.clone()),
        default_sensitive_tags: vec![],
        owner_id: None,
        is_public_mode: false,
        image_size: pixiv_client::ImageSize::Large,
        require_mention_in_group: true,
        cache_dir: String::new(),
        log_dir: String::new(),
        booru_registry: booru_registry.clone(),
        eh_client: None,
        eh_config: Arc::new(EhentaiConfig::default()),
        telegraph: Some(telegraph.clone()),
        rewrite_config: None,
        collection_wakeup: wakeup.clone(),
    });
    let engine = CollectionEngine::new(CollectionEngineConfig {
        repo,
        bot,
        pixiv_client: Some(pixiv_client),
        downloader,
        booru_registry,
        telegraph: Some(telegraph),
        rewrite_config: None,
        max_retry_count: 1,
        wakeup,
    });
    (handler, engine)
}

fn page_delivery(chat_id: ChatId, page_url: String) -> MockBuilder {
    Mock::given(method("POST"))
        .and(path("/botfake_token/SendMessage"))
        .and(move |request: &Request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            body["chat_id"] == chat_id.0
                && body["text"].as_str().and_then(|text| text.lines().last())
                    == Some(page_url.as_str())
        })
}

#[tokio::test]
async fn collection_worker_delivers_ordered_zip_batches_and_retries_telegraph_upload() {
    let server = MockServer::start().await;
    let base = server.uri();
    let red = png([255, 0, 0]);
    let blue = png([0, 0, 255]);
    let green = png([0, 255, 0]);
    let mut posts: Vec<_> = (102u64..=151)
        .map(|id| (id, if id.is_multiple_of(2) { "blue" } else { "red" }))
        .collect();
    posts.rotate_left(17);
    posts.push((101, "green"));
    mock_pool(&server, 9, &posts, 1).await;
    mock_pool(&server, 10, &[(31, "red"), (22, "blue")], 2).await;
    for (image, bytes) in [("red", &red), ("blue", &blue), ("green", &green)] {
        Mock::given(method("GET"))
            .and(path_regex(format!(r"^/pool-images/\d+/{image}\.png$")))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.clone()))
            .mount(&server)
            .await;
    }

    let chat_id = ChatId(-42);
    let user = |id| json!({"id": id, "is_bot": false, "first_name": "Member"});
    let message = json!({
        "message_id": 1, "date": 1700000000, "from": user(42),
        "chat": {"id": chat_id.0, "type": "group", "title": "Collections"},
        "text": "/download"
    });
    let mut sent_message = json!({
        "message_id": 2, "date": 1700000000, "chat": message["chat"],
        "from": {"id": 99, "is_bot": true, "first_name": "Test bot"}, "text": "Collection"
    });
    let sent =
        ResponseTemplate::new(200).set_body_json(json!({"ok": true, "result": sent_message}));
    let (documents_tx, mut documents_rx) = mpsc::unbounded_channel();
    let document_sent = sent.clone();
    Mock::given(method("POST"))
        .and(path("/botfake_token/SendDocument"))
        .respond_with(move |request: &Request| {
            documents_tx.send(request.clone()).unwrap();
            document_sent.clone()
        })
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/botfake_token/SendMessage"))
        .respond_with(sent.clone())
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/botfake_token/AnswerCallbackQuery"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true, "result": true})))
        .expect(4)
        .mount(&server)
        .await;

    let image_urls = [
        format!("{base}/published/red.png"),
        format!("{base}/published/blue.png"),
    ];
    let page_url = format!("{base}/pool-home");
    let page_notice = page_delivery(chat_id, page_url.clone())
        .respond_with(sent)
        .with_priority(1)
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/image-host"))
        .respond_with(ResponseTemplate::new(503))
        .with_priority(1)
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    let upload_response = ResponseTemplate::new(200).set_body_json(json!({
        "success": true,
        "images": image_urls.each_ref().map(|url| json!({"direct_url": url}))
    }));
    let (retry_uploads_tx, mut retry_uploads_rx) = mpsc::unbounded_channel();
    Mock::given(method("POST"))
        .and(path("/image-host"))
        .respond_with(move |_: &Request| {
            retry_uploads_tx
                .send(chrono::Utc::now().timestamp())
                .unwrap();
            upload_response.clone()
        })
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/createPage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true, "result": {"url": page_url}
        })))
        .expect(1)
        .mount(&server)
        .await;

    let bot = Bot::new("fake_token")
        .set_api_url(base.parse().unwrap())
        .throttle(Limits::default());
    let cache = tempfile::tempdir().unwrap();
    let repo = Arc::new(setup_test_db().await.unwrap());
    repo.upsert_chat(chat_id.0, "group".into(), None, true, Default::default())
        .await
        .unwrap();
    for id in [42, 43] {
        repo.upsert_user(id, None, UserRole::User).await.unwrap();
    }
    let (handler, engine) = collection_harness(repo.clone(), bot.clone(), &base, cache.path());
    let download = serde_json::from_value(message.clone()).unwrap();
    handler
        .handle_download(bot.clone(), download, chat_id, format!("{base}/pools/9"))
        .await
        .unwrap();
    let queued = server.received_requests().await.unwrap();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].url.path(), "/botfake_token/SendMessage");

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(async move { engine.run(shutdown_rx).await });
    let first = timeout(DELIVERY_TIMEOUT, documents_rx.recv())
        .await
        .expect("worker did not send the first ZIP")
        .unwrap();
    let parts = multipart_parts(&first);
    assert_zip(
        &parts,
        chat_id,
        posts[..50].iter().map(|(id, image)| {
            (
                *id,
                if *image == "red" {
                    red.as_slice()
                } else {
                    blue.as_slice()
                },
            )
        }),
    );
    let (_, keyboard) = parts
        .iter()
        .find(|(headers, _)| headers.contains("name=\"reply_markup\""))
        .expect("first batch must offer continuation");
    let markup: Value = serde_json::from_slice(keyboard).unwrap();
    let data = markup["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap()
        .to_owned();
    let segments: Vec<_> = data.split(':').collect();
    let ["col", job_id, generation] = segments.as_slice() else {
        panic!("unexpected continuation data: {data}");
    };
    let job_id: i64 = job_id.parse().unwrap();
    assert!(generation.parse::<i64>().is_ok());
    // Telegram can see the keyboard before the worker commits the cursor.
    wait_for_job_status(&repo, job_id, Some("waiting")).await;
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|req| req.url.path() == "/posts.json")
            .count(),
        1
    );
    assert!(!requests
        .iter()
        .any(|req| req.url.path() == "/pool-images/101/green.png"));

    sent_message["reply_markup"] = markup;
    let click = |id, actor| {
        serde_json::from_value(json!({
            "id": id, "from": user(actor), "message": sent_message,
            "chat_instance": "group", "data": data
        }))
        .unwrap()
    };
    handler
        .handle_collection_more(&bot, &click("other-member", 43))
        .await
        .unwrap();
    assert_eq!(job_status(&repo, job_id).await.as_deref(), Some("waiting"));
    repo.set_chat_enabled(chat_id.0, false).await.unwrap();
    handler
        .handle_collection_more(&bot, &click("chat-disabled", 42))
        .await
        .unwrap();
    assert_eq!(job_status(&repo, job_id).await.as_deref(), Some("waiting"));
    repo.set_chat_enabled(chat_id.0, true).await.unwrap();
    for id in ["author", "duplicate"] {
        handler
            .handle_collection_more(&bot, &click(id, 42))
            .await
            .unwrap();
    }

    // The next queued job shows the worker has drained any work queued by the clicks.
    let mut message = message;
    message["text"] = json!("/telegraph");
    handler
        .handle_telegraph(
            bot.clone(),
            serde_json::from_value(message).unwrap(),
            chat_id,
            format!("{base}/pools/10"),
        )
        .await
        .unwrap();
    let second = timeout(DELIVERY_TIMEOUT, documents_rx.recv())
        .await
        .expect("worker did not send the continuation ZIP")
        .unwrap();
    let parts = multipart_parts(&second);
    assert_zip(&parts, chat_id, std::iter::once((101, green.as_slice())));
    assert!(!parts
        .iter()
        .any(|(headers, _)| headers.contains("name=\"reply_markup\"")));
    assert!(parts
        .iter()
        .any(|(headers, _)| headers.contains("filename=\"Moonrise（第 51 张）.zip\"")));
    let (telegraph_job, scheduled_retry): (i64, i64) = timeout(DELIVERY_TIMEOUT, async {
        loop {
            let retry = repo
                .db()
                .query_one(Statement::from_string(
                    DbBackend::Sqlite,
                    "SELECT id, next_retry_at FROM collection_jobs
                     WHERE telegraph = 1 AND status = 'queued' AND next_retry_at IS NOT NULL",
                ))
                .await
                .unwrap();
            if let Some(row) = retry {
                break (
                    row.try_get_by_index(0).unwrap(),
                    row.try_get_by_index(1).unwrap(),
                );
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("worker did not schedule a retry after the image host error");
    assert!(scheduled_retry > chrono::Utc::now().timestamp());
    assert!(job_status(&repo, job_id).await.is_none());
    let _ = shutdown_tx.send(true);
    timeout(DELIVERY_TIMEOUT, worker)
        .await
        .expect("worker did not stop after shutdown while waiting for retry")
        .unwrap();

    let (_handler, engine) = collection_harness(repo.clone(), bot.clone(), &base, cache.path());
    let retry_at = chrono::Utc::now().timestamp() + 2;
    repo.db()
        .execute(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "UPDATE collection_jobs SET next_retry_at = ? WHERE id = ?",
            [retry_at.into(), telegraph_job.into()],
        ))
        .await
        .unwrap();
    engine.recover().await.unwrap();
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(async move { engine.run(shutdown_rx).await });
    let retried_at = timeout(DELIVERY_TIMEOUT, retry_uploads_rx.recv())
        .await
        .expect("restarted worker did not wake up for the retry")
        .unwrap();
    assert!(retried_at >= retry_at, "worker retried before the deadline");
    timeout(DELIVERY_TIMEOUT, page_notice.wait_until_satisfied())
        .await
        .expect("worker did not send the Telegraph homepage to the original chat");
    wait_for_job_status(&repo, telegraph_job, None).await;
    let _ = shutdown_tx.send(true);
    timeout(DELIVERY_TIMEOUT, worker)
        .await
        .expect("worker did not stop after shutdown while idle")
        .unwrap();
    assert!(
        documents_rx.try_recv().is_err(),
        "continuation sent a duplicate ZIP"
    );

    let requests = server.received_requests().await.unwrap();
    for upload in requests
        .iter()
        .filter(|request| request.url.path() == "/image-host")
    {
        let uploaded_files: Vec<_> = multipart_parts(upload)
            .into_iter()
            .filter_map(|(headers, bytes)| headers.contains("; filename=").then_some(bytes))
            .collect();
        assert_eq!(uploaded_files, [red.as_slice(), blue.as_slice()]);
    }
    let page = requests
        .iter()
        .find(|request| request.url.path() == "/createPage")
        .unwrap();
    assert!(url::form_urlencoded::parse(&page.body)
        .any(|(key, value)| key == "title" && value == "Moonrise（第 1–2 张）"));
    let (_, content) = url::form_urlencoded::parse(&page.body)
        .find(|(key, _)| key == "content")
        .expect("Telegraph page must include content");
    let nodes: Value = serde_json::from_str(&content).unwrap();
    assert_eq!(
        nodes,
        json!(image_urls
            .each_ref()
            .map(|url| json!({"tag": "img", "attrs": {"src": url}})))
    );
}

#[tokio::test]
async fn collection_worker_does_not_retry_publication_errors() {
    for fail_create_page in [true, false] {
        let server = MockServer::start().await;
        let base = server.uri();
        let chat_id = ChatId(-42);
        let page_url = format!("{base}/pool-home");
        mock_pool(&server, 10, &[(31, "red")], 1).await;
        Mock::given(method("GET"))
            .and(path("/pool-images/31/red.png"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(png([255, 0, 0])))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/image-host"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "success": true, "direct_url": format!("{base}/published/red.png")
            })))
            .expect(1)
            .mount(&server)
            .await;
        let page_response = if fail_create_page {
            ResponseTemplate::new(500)
        } else {
            ResponseTemplate::new(200).set_body_json(json!({
                "ok": true, "result": {"url": page_url}
            }))
        };
        Mock::given(method("POST"))
            .and(path("/createPage"))
            .respond_with(page_response)
            .expect(1)
            .mount(&server)
            .await;
        page_delivery(chat_id, page_url)
            .respond_with(ResponseTemplate::new(500).set_body_json(json!({
                "ok": false, "error_code": 500, "description": "Internal Server Error"
            })))
            .with_priority(1)
            .expect(u64::from(!fail_create_page))
            .mount(&server)
            .await;
        let failure_notice = Mock::given(method("POST"))
            .and(path("/botfake_token/SendMessage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true,
                "result": {
                    "message_id": 2, "date": 1700000000, "text": "Collection failed",
                    "chat": {"id": chat_id.0, "type": "group", "title": "Collections"}
                }
            })))
            .expect(1)
            .mount_as_scoped(&server)
            .await;

        let repo = Arc::new(setup_test_db().await.unwrap());
        repo.upsert_chat(chat_id.0, "group".into(), None, true, Default::default())
            .await
            .unwrap();
        let source = serde_json::to_string(&CollectionSource::Pool {
            site: "pool-test".into(),
            id: 10,
        })
        .unwrap();
        let job_id = repo
            .enqueue_collection_job_with_outputs(chat_id.0, 42, source, &[MultiDelivery::Telegraph])
            .await
            .unwrap();
        let bot = Bot::new("fake_token")
            .set_api_url(base.parse().unwrap())
            .throttle(Limits::default());
        let cache = tempfile::tempdir().unwrap();
        let (_handler, engine) = collection_harness(repo.clone(), bot.clone(), &base, cache.path());
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let worker = tokio::spawn(async move { engine.run(shutdown_rx).await });
        timeout(DELIVERY_TIMEOUT, failure_notice.wait_until_satisfied())
            .await
            .unwrap_or_else(|_| {
                panic!("worker did not report terminal failure (createPage failed: {fail_create_page})")
            });
        assert!(job_status(&repo, job_id).await.is_none());
        let _ = shutdown_tx.send(true);
        timeout(DELIVERY_TIMEOUT, worker)
            .await
            .expect("worker did not stop after shutdown")
            .unwrap();
    }
}

struct PreviewGatewayMockUploader {
    preview_gateway: String,
    public_gateway: String,
}

#[async_trait]
impl ImageUploader for PreviewGatewayMockUploader {
    async fn upload_images(
        &self,
        images: &[ImageUploadInput<'_>],
    ) -> media_publish::Result<Vec<String>> {
        Ok(self
            .upload_images_with_url_pairs(images)
            .await?
            .into_iter()
            .map(|p| p.preview_url)
            .collect())
    }

    async fn upload_images_with_url_pairs(
        &self,
        images: &[ImageUploadInput<'_>],
    ) -> media_publish::Result<Vec<TelegraphImageUrlPair>> {
        Ok(images
            .iter()
            .map(|input| {
                let cid = format!("Qm_{}", input.filename);
                TelegraphImageUrlPair {
                    preview_url: format!("{}/{cid}", self.preview_gateway),
                    public_url: format!("{}/{cid}", self.public_gateway),
                    cid: Some(cid),
                }
            })
            .collect())
    }
}

fn collection_engine_with_custom_telegraph(
    repo: Arc<Repo>,
    bot: ThrottledBot,
    base: &str,
    cache: &Path,
    uploader: Arc<dyn ImageUploader>,
    rewrite_config: Option<IpfS3PreviewRewriteConfig>,
) -> CollectionEngine {
    let site: BooruSiteConfig = serde_json::from_value(json!({
        "name": "pool-test", "engine_type": "danbooru", "base_url": base
    }))
    .unwrap();
    let pixiv_client = PixivClient::new("fake".into()).unwrap();
    let downloader = Arc::new(Downloader::new(
        reqwest::Client::new(),
        FileCacheManager::new(cache, 7),
    ));
    let booru_registry = BooruSiteRegistry::from_configs(&[site]);
    let wakeup = Arc::new(tokio::sync::Notify::new());
    CollectionEngine::new(CollectionEngineConfig {
        repo,
        bot,
        pixiv_client: Some(pixiv_client),
        downloader,
        booru_registry,
        telegraph: Some(TelegraphPublisher::new(
            Arc::new(TelegraphClient::new_with_urls(
                "fake".into(),
                format!("{base}/unused-upload"),
                base.into(),
            )),
            uploader,
        )),
        rewrite_config,
        max_retry_count: 0,
        wakeup,
    })
}

#[tokio::test]
async fn collection_zip_and_telegraph_enqueues_rewrite_only_after_telegram_send() {
    let server = MockServer::start().await;
    let base = server.uri();
    let red = png([255, 0, 0]);
    let blue = png([0, 0, 255]);
    mock_pool(&server, 21, &[(31, "red"), (22, "blue")], 1).await;
    mock_pool(&server, 22, &[(31, "red")], 1).await;
    for (image, bytes) in [("red", &red), ("blue", &blue)] {
        Mock::given(method("GET"))
            .and(path_regex(format!(r"^/pool-images/\d+/{image}\.png$")))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.clone()))
            .mount(&server)
            .await;
    }

    let chat_id = ChatId(42);
    let sent_message = json!({
        "message_id": 2, "date": 1700000000,
        "chat": {"id": chat_id.0, "type": "private", "first_name": "Member"},
        "from": {"id": 99, "is_bot": true, "first_name": "Test bot"},
        "text": "ok"
    });
    let sent =
        ResponseTemplate::new(200).set_body_json(json!({"ok": true, "result": sent_message}));
    let (docs_tx, mut docs_rx) = mpsc::unbounded_channel();
    let doc_resp = sent.clone();
    Mock::given(method("POST"))
        .and(path("/botfake_token/SendDocument"))
        .respond_with(move |req: &Request| {
            docs_tx.send(req.clone()).unwrap();
            doc_resp.clone()
        })
        .expect(1)
        .mount(&server)
        .await;

    let ok_page_url = format!("{base}/Moonrise-OK");
    let fail_page_url = format!("{base}/Moonrise-Fail");
    let page_ok_mock = page_delivery(chat_id, ok_page_url.clone())
        .respond_with(sent.clone())
        .with_priority(1)
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    page_delivery(chat_id, fail_page_url.clone())
        .respond_with(ResponseTemplate::new(500).set_body_json(json!({
            "ok": false, "error_code": 500, "description": "Internal Server Error"
        })))
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;
    // Failure notification for pool 22 when Telegram send fails.
    let fail_notice = Mock::given(method("POST"))
        .and(path("/botfake_token/SendMessage"))
        .respond_with(sent)
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    // Pool 21 has 2 images -> returns ok_page_url; pool 22 has 1 image -> returns fail_page_url.
    Mock::given(method("POST"))
        .and(path("/createPage"))
        .and(|req: &Request| {
            url::form_urlencoded::parse(&req.body)
                .any(|(k, v)| k == "title" && v.contains("第 1–2 张"))
        })
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true, "result": {"url": ok_page_url}
        })))
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/createPage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true, "result": {"url": fail_page_url}
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/editPage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true, "result": {"url": ok_page_url}
        })))
        .expect(1)
        .mount(&server)
        .await;

    let repo = Arc::new(setup_test_db().await.unwrap());
    repo.upsert_chat(chat_id.0, "private".into(), None, true, Default::default())
        .await
        .unwrap();

    let source_ok = serde_json::to_string(&CollectionSource::Pool {
        site: "pool-test".into(),
        id: 21,
    })
    .unwrap();
    let job_ok = repo
        .enqueue_collection_job_with_outputs(
            chat_id.0,
            42,
            source_ok,
            &[MultiDelivery::Zip, MultiDelivery::Telegraph],
        )
        .await
        .unwrap();
    let active = repo
        .list_active_collection_jobs_by_chat(chat_id.0)
        .await
        .unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].id, job_ok);
    assert_eq!(active[0].status, "queued");
    assert_eq!(
        active[0].effective_outputs(),
        vec![MultiDelivery::Zip, MultiDelivery::Telegraph]
    );

    let source_fail = serde_json::to_string(&CollectionSource::Pool {
        site: "pool-test".into(),
        id: 22,
    })
    .unwrap();
    let job_fail = repo
        .enqueue_collection_job_with_outputs(
            chat_id.0,
            42,
            source_fail,
            &[MultiDelivery::Telegraph],
        )
        .await
        .unwrap();

    let bot = Bot::new("fake_token")
        .set_api_url(base.parse().unwrap())
        .throttle(Limits::default());
    let cache = tempfile::tempdir().unwrap();
    let rewrite_config = IpfS3PreviewRewriteConfig {
        preview_gateway_url: "https://preview.example/ipfs".into(),
        public_gateway_url: "https://ipfs.io/ipfs".into(),
        delay_sec: 0,
    };
    let uploader = Arc::new(PreviewGatewayMockUploader {
        preview_gateway: rewrite_config.preview_gateway_url.clone(),
        public_gateway: rewrite_config.public_gateway_url.clone(),
    });
    let engine = collection_engine_with_custom_telegraph(
        Arc::clone(&repo),
        bot,
        &base,
        cache.path(),
        uploader,
        Some(rewrite_config),
    );
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(async move { engine.run(shutdown_rx).await });

    let zip_req = timeout(DELIVERY_TIMEOUT, docs_rx.recv())
        .await
        .expect("worker did not send ZIP for [Zip, Telegraph]")
        .unwrap();
    assert_zip(
        &multipart_parts(&zip_req),
        chat_id,
        [(31, red.as_slice()), (22, blue.as_slice())].into_iter(),
    );
    timeout(DELIVERY_TIMEOUT, page_ok_mock.wait_until_satisfied())
        .await
        .expect("worker did not send Telegraph link for [Zip, Telegraph]");
    timeout(DELIVERY_TIMEOUT, fail_notice.wait_until_satisfied())
        .await
        .expect("worker did not report failed Telegram send for job_fail");
    wait_for_job_status(&repo, job_ok, None).await;
    wait_for_job_status(&repo, job_fail, None).await;
    let _ = shutdown_tx.send(true);
    timeout(DELIVERY_TIMEOUT, worker).await.unwrap().unwrap();

    // Only the successfully sent Telegraph page (job_ok) may have a queued rewrite row;
    // the failed SendMessage (job_fail) must NOT enqueue a rewrite row.
    let rewrites = telegraph_rewrites::Entity::find()
        .all(repo.db())
        .await
        .unwrap();
    assert_eq!(rewrites.len(), 1);
    assert!(rewrites[0].rewritten_at.is_none());

    // Run TelegraphRewriteWorker and verify editPage swaps preview -> public gateway URLs.
    let rewrite_worker = TelegraphRewriteWorker::new(
        Arc::clone(&repo),
        Arc::new(TelegraphClient::new_with_urls(
            "fake".into(),
            format!("{base}/unused-upload"),
            base.clone(),
        )),
        30,
        3,
    );
    assert!(rewrite_worker.tick().await.unwrap());
    assert!(!rewrite_worker.tick().await.unwrap());

    let requests = server.received_requests().await.unwrap();
    let edit_req = requests
        .iter()
        .find(|r| r.url.path() == "/editPage")
        .expect("expected editPage call");
    let mut edited_path = String::new();
    let mut edited_content = Value::Null;
    for (k, v) in url::form_urlencoded::parse(&edit_req.body) {
        if k == "path" {
            edited_path = v.into_owned();
        } else if k == "content" {
            edited_content = serde_json::from_str(&v).unwrap();
        }
    }
    assert_eq!(edited_path, "Moonrise-OK");
    assert_eq!(
        edited_content,
        json!([
            {"tag": "img", "attrs": {"src": "https://ipfs.io/ipfs/Qm_1_31.png"}},
            {"tag": "img", "attrs": {"src": "https://ipfs.io/ipfs/Qm_2_22.png"}}
        ])
    );

    let done_row = telegraph_rewrites::Entity::find_by_id(rewrites[0].id)
        .one(repo.db())
        .await
        .unwrap()
        .unwrap();
    assert!(done_row.rewritten_at.is_some());
}

#[tokio::test]
async fn collection_multi_output_delivers_file_and_album_with_navigation_keyboard() {
    let server = MockServer::start().await;
    let base = server.uri();
    let red = png([255, 0, 0]);
    let blue = png([0, 0, 255]);
    // Pool 30: 2 images delivered as individual files.
    mock_pool(&server, 30, &[(11, "red"), (12, "blue")], 1).await;
    // Pool 31: 51 images delivered as Album -> batch 1 sends 5 media groups of 10 + follow-up
    // keyboard message; batch 2 sends 1 photo via sendPhoto.
    let album_posts: Vec<_> = (201u64..=251)
        .map(|id| (id, if id.is_multiple_of(2) { "blue" } else { "red" }))
        .collect();
    mock_pool(&server, 31, &album_posts, 1).await;
    for (image, bytes) in [("red", &red), ("blue", &blue)] {
        Mock::given(method("GET"))
            .and(path_regex(format!(r"^/pool-images/\d+/{image}\.png$")))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.clone()))
            .mount(&server)
            .await;
    }

    let chat_id = ChatId(42);
    let sent_message = json!({
        "message_id": 2, "date": 1700000000,
        "chat": {"id": chat_id.0, "type": "private", "first_name": "Member"},
        "from": {"id": 99, "is_bot": true, "first_name": "Test bot"},
        "text": "ok"
    });
    let sent =
        ResponseTemplate::new(200).set_body_json(json!({"ok": true, "result": sent_message}));
    let sent_group =
        ResponseTemplate::new(200).set_body_json(json!({"ok": true, "result": [sent_message]}));

    let (docs_tx, mut docs_rx) = mpsc::unbounded_channel();
    let doc_resp = sent.clone();
    Mock::given(method("POST"))
        .and(path("/botfake_token/SendDocument"))
        .respond_with(move |req: &Request| {
            docs_tx.send(req.clone()).unwrap();
            doc_resp.clone()
        })
        .expect(2)
        .mount(&server)
        .await;

    let (groups_tx, mut groups_rx) = mpsc::unbounded_channel();
    let group_resp = sent_group.clone();
    Mock::given(method("POST"))
        .and(path("/botfake_token/SendMediaGroup"))
        .respond_with(move |req: &Request| {
            groups_tx.send(req.clone()).unwrap();
            group_resp.clone()
        })
        .expect(5)
        .mount(&server)
        .await;

    let (nav_tx, mut nav_rx) = mpsc::unbounded_channel();
    let nav_resp = sent.clone();
    Mock::given(method("POST"))
        .and(path("/botfake_token/SendMessage"))
        .respond_with(move |req: &Request| {
            nav_tx.send(req.clone()).unwrap();
            nav_resp.clone()
        })
        .expect(1)
        .mount(&server)
        .await;

    let (photo_tx, mut photo_rx) = mpsc::unbounded_channel();
    let photo_resp = sent;
    Mock::given(method("POST"))
        .and(path("/botfake_token/SendPhoto"))
        .respond_with(move |req: &Request| {
            photo_tx.send(req.clone()).unwrap();
            photo_resp.clone()
        })
        .expect(1)
        .mount(&server)
        .await;

    let repo = Arc::new(setup_test_db().await.unwrap());
    repo.upsert_chat(chat_id.0, "private".into(), None, true, Default::default())
        .await
        .unwrap();

    let file_job = repo
        .enqueue_collection_job_with_outputs(
            chat_id.0,
            42,
            serde_json::to_string(&CollectionSource::Pool {
                site: "pool-test".into(),
                id: 30,
            })
            .unwrap(),
            &[MultiDelivery::File],
        )
        .await
        .unwrap();
    let album_job = repo
        .enqueue_collection_job_with_outputs(
            chat_id.0,
            42,
            serde_json::to_string(&CollectionSource::Pool {
                site: "pool-test".into(),
                id: 31,
            })
            .unwrap(),
            &[MultiDelivery::Album],
        )
        .await
        .unwrap();

    let bot = Bot::new("fake_token")
        .set_api_url(base.parse().unwrap())
        .throttle(Limits::default());
    let cache = tempfile::tempdir().unwrap();
    let (_handler, engine) = collection_harness(Arc::clone(&repo), bot, &base, cache.path());
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(async move { engine.run(shutdown_rx).await });

    // File output: 2 individual documents with original numbered filenames and raw PNG bytes.
    let mut sent_docs = Vec::new();
    for _ in 0..2 {
        sent_docs.push(
            timeout(DELIVERY_TIMEOUT, docs_rx.recv())
                .await
                .expect("expected SendDocument for File surface")
                .unwrap(),
        );
    }
    let first_parts = multipart_parts(&sent_docs[0]);
    assert!(first_parts
        .iter()
        .any(|(h, b)| h.contains("filename=\"1_11.png\"") && *b == red.as_slice()));
    assert!(first_parts
        .iter()
        .any(|(h, _)| h.contains("name=\"caption\"")));
    let second_parts = multipart_parts(&sent_docs[1]);
    assert!(second_parts
        .iter()
        .any(|(h, b)| h.contains("filename=\"2_12.png\"") && *b == blue.as_slice()));
    assert!(!second_parts
        .iter()
        .any(|(h, _)| h.contains("name=\"caption\"")));
    wait_for_job_status(&repo, file_job, None).await;

    // Album output batch 1: 5 media groups (10 photos each) + 1 follow-up message with keyboard.
    for chunk_idx in 0..5 {
        let group_req = timeout(DELIVERY_TIMEOUT, groups_rx.recv())
            .await
            .expect("expected SendMediaGroup for Album surface")
            .unwrap();
        let parts = multipart_parts(&group_req);
        let (_, media_bytes) = parts
            .iter()
            .find(|(h, _)| h.contains("name=\"media\""))
            .expect("SendMediaGroup must include media JSON");
        let media: Value = serde_json::from_slice(media_bytes).unwrap();
        let items = media.as_array().unwrap();
        assert_eq!(items.len(), 10);
        if chunk_idx == 0 {
            assert!(items[0]["caption"].as_str().unwrap().contains("Moonrise"));
        } else {
            assert!(items[0].get("caption").is_none());
        }
    }
    let nav_req = timeout(DELIVERY_TIMEOUT, nav_rx.recv())
        .await
        .expect("expected follow-up navigation message with keyboard after Album")
        .unwrap();
    let nav_body: Value = serde_json::from_slice(&nav_req.body).unwrap();
    let callback_data = nav_body["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap();
    assert_eq!(callback_data, format!("col:{album_job}:1"));
    wait_for_job_status(&repo, album_job, Some("waiting")).await;

    // Resume album batch 2 (1 remaining image) -> delivered via SendPhoto with no follow-up message.
    assert_eq!(
        repo.resume_collection_job(album_job, chat_id.0, 42, 1)
            .await
            .unwrap(),
        crate::db::repo::collection_jobs::ResumeResult::Queued
    );
    // Restart the worker to pick up the resumed batch and exercise persisted `outputs`.
    let _ = shutdown_tx.send(true);
    timeout(DELIVERY_TIMEOUT, worker).await.unwrap().unwrap();

    let bot2 = Bot::new("fake_token")
        .set_api_url(base.parse().unwrap())
        .throttle(Limits::default());
    let (_handler2, engine2) = collection_harness(Arc::clone(&repo), bot2, &base, cache.path());
    let (shutdown_tx2, shutdown_rx2) = tokio::sync::watch::channel(false);
    let worker2 = tokio::spawn(async move { engine2.run(shutdown_rx2).await });

    let photo_req = timeout(DELIVERY_TIMEOUT, photo_rx.recv())
        .await
        .expect("expected SendPhoto for single-image Album batch")
        .unwrap();
    let photo_parts = multipart_parts(&photo_req);
    assert!(photo_parts
        .iter()
        .any(|(h, b)| h.contains("; filename=") && *b == red.as_slice()));
    assert!(!photo_parts
        .iter()
        .any(|(h, _)| h.contains("name=\"reply_markup\"")));
    wait_for_job_status(&repo, album_job, None).await;
    let _ = shutdown_tx2.send(true);
    timeout(DELIVERY_TIMEOUT, worker2).await.unwrap().unwrap();
}

fn pixiv_illust_fixture(
    id: u64,
    title: &str,
    artist: &str,
    urls: &[String],
) -> pixiv_client::Illust {
    let page_count = urls.len() as u32;
    let single_url = if urls.len() == 1 {
        Some(urls[0].clone())
    } else {
        None
    };
    let meta_pages: Vec<Value> = if urls.len() > 1 {
        urls.iter()
            .map(|url| {
                json!({
                    "image_urls": {
                        "square_medium": url,
                        "medium": url,
                        "large": url,
                        "original": url
                    }
                })
            })
            .collect()
    } else {
        Vec::new()
    };
    let first = urls
        .first()
        .cloned()
        .unwrap_or_else(|| "https://example.invalid/empty.png".into());
    serde_json::from_value(json!({
        "id": id,
        "title": title,
        "type": "illust",
        "image_urls": {
            "square_medium": first,
            "medium": first,
            "large": first,
            "original": single_url
        },
        "caption": "",
        "restrict": 0,
        "user": {"id": 77, "name": artist, "account": "artist"},
        "tags": [],
        "create_date": "2026-01-01T00:00:00+09:00",
        "page_count": page_count,
        "width": 100,
        "height": 100,
        "sanity_level": 2,
        "x_restrict": 0,
        "meta_single_page": {"original_image_url": single_url},
        "meta_pages": meta_pages,
        "total_view": 100,
        "total_bookmarks": 50,
        "is_bookmarked": false,
        "visible": true
    }))
    .unwrap()
}

fn pixiv_ugoira_fixture(id: u64) -> pixiv_client::Illust {
    let mut illust = pixiv_illust_fixture(
        id,
        "Motion",
        "Animator",
        &["https://example.invalid/frame.png".into()],
    );
    illust.illust_type = "ugoira".into();
    illust
}

fn test_chat_message(chat_id: ChatId, text: &str) -> Message {
    serde_json::from_value(json!({
        "message_id": 10,
        "date": 1700000000,
        "from": {"id": 42, "is_bot": false, "first_name": "Member"},
        "chat": {"id": chat_id.0, "type": "private", "first_name": "Member"},
        "text": text
    }))
    .unwrap()
}

#[tokio::test]
async fn download_out_and_telegraph_persist_exact_collection_and_eh_delivery_modes() {
    use crate::config::SingleDelivery;
    use crate::db::entities::eh_download_queue;
    use crate::db::types::EhDeliveryModes;
    use eh_client::{EhClient, EhCookies};

    let server = MockServer::start().await;
    let base = server.uri();
    let chat_id = ChatId(42);
    let sent = ResponseTemplate::new(200).set_body_json(json!({
        "ok": true,
        "result": {
            "message_id": 99,
            "date": 1700000000,
            "chat": {"id": chat_id.0, "type": "private", "first_name": "Member"},
            "from": {"id": 1, "is_bot": true, "first_name": "Bot"},
            "text": "ok"
        }
    }));
    Mock::given(method("POST"))
        .and(path("/botfake_token/SendMessage"))
        .respond_with(sent)
        .mount(&server)
        .await;

    // Mock EH gdata API: gid 1001/1006 have 1 page; gid 1002/1003/1004/1005 have 12 pages.
    Mock::given(method("POST"))
        .and(path("/api.php"))
        .respond_with(|req: &Request| {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            let gid = body["gidlist"][0][0].as_u64().unwrap();
            let token = body["gidlist"][0][1].as_str().unwrap();
            let filecount = if matches!(gid, 1001 | 1006) {
                "1"
            } else {
                "12"
            };
            ResponseTemplate::new(200).set_body_json(json!({
                "gmetadata": [{
                    "gid": gid,
                    "token": token,
                    "title": format!("Gallery {gid}"),
                    "title_jpn": null,
                    "category": "Doujinshi",
                    "thumb": "https://ehgt.org/t/1.jpg",
                    "uploader": "tester",
                    "posted": "1700000000",
                    "filecount": filecount,
                    "filesize": 2048,
                    "expunged": false,
                    "rating": "4.5",
                    "tags": []
                }]
            }))
        })
        .mount(&server)
        .await;

    let repo = Arc::new(setup_test_db().await.unwrap());
    repo.upsert_chat(chat_id.0, "private".into(), None, true, Default::default())
        .await
        .unwrap();

    let bot = Bot::new("fake_token")
        .set_api_url(base.parse().unwrap())
        .throttle(Limits::default());
    let cache = tempfile::tempdir().unwrap();
    let site: BooruSiteConfig = serde_json::from_value(json!({
        "name": "pool-test", "engine_type": "danbooru", "base_url": base
    }))
    .unwrap();
    let downloader = Arc::new(Downloader::new(
        reqwest::Client::new(),
        FileCacheManager::new(cache.path(), 7),
    ));
    let eh_client =
        Arc::new(EhClient::new(&base, &format!("{base}/api.php"), EhCookies::default()).unwrap());
    // Deliberately set EH default_multi to Telegraph-only (default_sends_archive() == false)
    // to prove `/download` works independently of `[ehentai].default_multi`.
    let eh_config = Arc::new(EhentaiConfig {
        default_multi: vec![MultiDelivery::Telegraph],
        ..Default::default()
    });
    let telegraph = TelegraphPublisher::new(
        Arc::new(TelegraphClient::new_with_urls(
            "fake".into(),
            format!("{base}/unused-upload"),
            base.clone(),
        )),
        Arc::new(PixiUploader::new_with_url(format!("{base}/image-host"))),
    );
    let handler = BotHandler::new(crate::bot::BotHandlerConfig {
        repo: Arc::clone(&repo),
        pixiv_client: Some(PixivClient::new("fake".into()).unwrap()),
        notifier: Notifier::new(bot.clone(), downloader),
        default_sensitive_tags: vec![],
        owner_id: None,
        is_public_mode: false,
        image_size: pixiv_client::ImageSize::Large,
        require_mention_in_group: true,
        cache_dir: String::new(),
        log_dir: String::new(),
        booru_registry: BooruSiteRegistry::from_configs(&[site]),
        eh_client: Some(eh_client),
        eh_config,
        telegraph: Some(telegraph),
        rewrite_config: None,
        collection_wakeup: Arc::default(),
    });

    // 1. Collections: `out=zip,tg` and `out=file` persist exact outputs; `out=photo` rejected.
    handler
        .handle_download(
            bot.clone(),
            test_chat_message(chat_id, "/download"),
            chat_id,
            format!("{base}/pools/9 out=zip,tg,zip"),
        )
        .await
        .unwrap();
    handler
        .handle_download(
            bot.clone(),
            test_chat_message(chat_id, "/download"),
            chat_id,
            format!("out=FILE {base}/pools/10"),
        )
        .await
        .unwrap();
    handler
        .handle_download(
            bot.clone(),
            test_chat_message(chat_id, "/download"),
            chat_id,
            format!("{base}/pools/11 out=photo"),
        )
        .await
        .unwrap();
    let jobs = repo
        .list_active_collection_jobs_by_chat(chat_id.0)
        .await
        .unwrap();
    assert_eq!(jobs.len(), 2);
    assert_eq!(
        jobs[0].effective_outputs(),
        vec![MultiDelivery::Zip, MultiDelivery::Telegraph]
    );
    assert_eq!(jobs[1].effective_outputs(), vec![MultiDelivery::File]);

    // 2. E-Hentai default `/download` ignores `[ehentai].default_multi = ["telegraph"]`:
    //    1-page gallery -> single=[File]; multi-page gallery -> multi=[Zip].
    handler
        .handle_download(
            bot.clone(),
            test_chat_message(chat_id, "/download"),
            chat_id,
            "https://e-hentai.org/g/1001/aaaaaaaaaa/".into(),
        )
        .await
        .unwrap();
    handler
        .handle_download(
            bot.clone(),
            test_chat_message(chat_id, "/download"),
            chat_id,
            "https://e-hentai.org/g/1002/bbbbbbbbbb/".into(),
        )
        .await
        .unwrap();
    // 3. E-Hentai explicit `out=zip,tg` on multi-page gallery, and `/telegraph` Telegraph-only.
    handler
        .handle_download(
            bot.clone(),
            test_chat_message(chat_id, "/download"),
            chat_id,
            "https://e-hentai.org/g/1003/cccccccccc/ out=zip,tg".into(),
        )
        .await
        .unwrap();
    handler
        .handle_telegraph(
            bot.clone(),
            test_chat_message(chat_id, "/telegraph"),
            chat_id,
            "https://e-hentai.org/g/1004/dddddddddd/".into(),
        )
        .await
        .unwrap();
    handler
        .handle_download(
            bot.clone(),
            test_chat_message(chat_id, "/download"),
            chat_id,
            "https://e-hentai.org/g/1006/ffffffffff/ out=photo,file".into(),
        )
        .await
        .unwrap();
    // 4. Invalid `out=` combos against gallery filecount must not enqueue.
    handler
        .handle_download(
            bot.clone(),
            test_chat_message(chat_id, "/download"),
            chat_id,
            "https://e-hentai.org/g/1001/aaaaaaaaaa/ out=album".into(),
        )
        .await
        .unwrap();
    handler
        .handle_download(
            bot.clone(),
            test_chat_message(chat_id, "/download"),
            chat_id,
            "https://e-hentai.org/g/1005/eeeeeeeeee/ out=photo".into(),
        )
        .await
        .unwrap();

    let mut eh_rows = eh_download_queue::Entity::find()
        .all(repo.db())
        .await
        .unwrap();
    eh_rows.sort_by_key(|row| row.gid);
    assert_eq!(
        eh_rows.iter().map(|r| r.gid).collect::<Vec<_>>(),
        vec![1001, 1002, 1003, 1004, 1006]
    );
    assert_eq!(
        eh_rows[0].parsed_delivery_modes(),
        Some(EhDeliveryModes {
            single: vec![SingleDelivery::File],
            multi: vec![],
        })
    );
    assert!(!eh_rows[0].telegraph);
    assert_eq!(
        eh_rows[1].parsed_delivery_modes(),
        Some(EhDeliveryModes {
            single: vec![],
            multi: vec![MultiDelivery::Zip],
        })
    );
    assert!(eh_rows[1].needs_archive(false));
    assert!(!eh_rows[1].telegraph);
    assert_eq!(
        eh_rows[2].parsed_delivery_modes(),
        Some(EhDeliveryModes {
            single: vec![],
            multi: vec![MultiDelivery::Zip, MultiDelivery::Telegraph],
        })
    );
    assert!(eh_rows[2].needs_archive(false));
    assert!(eh_rows[2].telegraph);
    assert_eq!(
        eh_rows[3].parsed_delivery_modes(),
        Some(EhDeliveryModes {
            single: vec![],
            multi: vec![MultiDelivery::Telegraph],
        })
    );
    assert!(!eh_rows[3].needs_archive(true));
    assert!(eh_rows[3].telegraph);
    assert_eq!(
        eh_rows[4].parsed_delivery_modes(),
        Some(EhDeliveryModes {
            single: vec![SingleDelivery::Photo, SingleDelivery::File],
            multi: vec![],
        })
    );
    assert!(!eh_rows[4].telegraph);
}

#[tokio::test]
async fn pixiv_direct_download_and_telegraph_handle_outputs_rewrites_and_ugoira() {
    use super::super::export::DownloadOutputs;

    let server = MockServer::start().await;
    let base = server.uri();
    let red = png([255, 0, 0]);
    let blue = png([0, 0, 255]);
    Mock::given(method("GET"))
        .and(path("/pixiv/p0.png"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(red.clone()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/pixiv/p1.png"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(blue.clone()))
        .mount(&server)
        .await;

    let chat_id = ChatId(42);
    let sent_msg = json!({
        "message_id": 7,
        "date": 1700000000,
        "chat": {"id": chat_id.0, "type": "private", "first_name": "Member"},
        "from": {"id": 99, "is_bot": true, "first_name": "Bot"},
        "text": "ok"
    });
    let sent = ResponseTemplate::new(200).set_body_json(json!({"ok": true, "result": sent_msg}));

    let (docs_tx, mut docs_rx) = mpsc::unbounded_channel();
    let doc_resp = sent.clone();
    Mock::given(method("POST"))
        .and(path("/botfake_token/SendDocument"))
        .respond_with(move |req: &Request| {
            docs_tx.send(req.clone()).unwrap();
            doc_resp.clone()
        })
        .mount(&server)
        .await;

    let (photos_tx, mut photos_rx) = mpsc::unbounded_channel();
    let photo_resp = sent.clone();
    Mock::given(method("POST"))
        .and(path("/botfake_token/SendPhoto"))
        .respond_with(move |req: &Request| {
            photos_tx.send(req.clone()).unwrap();
            photo_resp.clone()
        })
        .mount(&server)
        .await;

    let (msgs_tx, mut msgs_rx) = mpsc::unbounded_channel();
    let msg_resp = sent;
    Mock::given(method("POST"))
        .and(path("/botfake_token/SendMessage"))
        .respond_with(move |req: &Request| {
            msgs_tx.send(req.clone()).unwrap();
            msg_resp.clone()
        })
        .mount(&server)
        .await;

    let page_url = format!("{base}/Starlight-Work");
    Mock::given(method("POST"))
        .and(path("/createPage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": {"url": page_url}
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/editPage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": {"url": page_url}
        })))
        .expect(2)
        .mount(&server)
        .await;

    let repo = Arc::new(setup_test_db().await.unwrap());
    repo.upsert_chat(chat_id.0, "private".into(), None, true, Default::default())
        .await
        .unwrap();
    let bot = Bot::new("fake_token")
        .set_api_url(base.parse().unwrap())
        .throttle(Limits::default());
    let cache = tempfile::tempdir().unwrap();
    let pixiv_client = PixivClient::new("fake".into()).unwrap();
    let downloader = Arc::new(Downloader::new(
        reqwest::Client::new(),
        FileCacheManager::new(cache.path(), 7),
    ));
    let rewrite_config = IpfS3PreviewRewriteConfig {
        preview_gateway_url: "https://preview.example/ipfs".into(),
        public_gateway_url: "https://ipfs.io/ipfs".into(),
        delay_sec: 0,
    };
    let uploader = Arc::new(PreviewGatewayMockUploader {
        preview_gateway: rewrite_config.preview_gateway_url.clone(),
        public_gateway: rewrite_config.public_gateway_url.clone(),
    });
    let telegraph = TelegraphPublisher::new(
        Arc::new(TelegraphClient::new_with_urls(
            "fake".into(),
            format!("{base}/unused-upload"),
            base.clone(),
        )),
        uploader,
    );
    let handler = BotHandler::new(crate::bot::BotHandlerConfig {
        repo: Arc::clone(&repo),
        pixiv_client: Some(pixiv_client.clone()),
        notifier: Notifier::new(bot.clone(), downloader),
        default_sensitive_tags: vec![],
        owner_id: None,
        is_public_mode: false,
        image_size: pixiv_client::ImageSize::Large,
        require_mention_in_group: true,
        cache_dir: String::new(),
        log_dir: String::new(),
        booru_registry: Arc::default(),
        eh_client: None,
        eh_config: Arc::new(EhentaiConfig::default()),
        telegraph: Some(telegraph),
        rewrite_config: Some(rewrite_config),
        collection_wakeup: Arc::default(),
    });

    let multi_illust = pixiv_illust_fixture(
        9001,
        "Starlight",
        "Alice",
        &[
            format!("{base}/pixiv/p0.png"),
            format!("{base}/pixiv/p1.png"),
        ],
    );

    // 1. Default multi-page download -> single ZIP containing both pages.
    handler
        .process_illust_downloads(
            bot.clone(),
            chat_id,
            &pixiv_client,
            vec![multi_illust.clone()],
            vec![],
            None,
        )
        .await
        .unwrap();
    let zip_req = docs_rx.try_recv().expect("expected default ZIP document");
    let zip_parts = multipart_parts(&zip_req);
    let zip_bytes = zip_parts
        .iter()
        .find_map(|(h, b)| h.contains(".zip\"").then_some(*b))
        .expect("default multi-page download must send a .zip");
    let archive = zip::ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
    assert_eq!(archive.len(), 2);
    assert!(docs_rx.try_recv().is_err());

    // 2. Explicit `out=file` -> 2 separate SendDocument calls with raw PNG bytes.
    let out_file = DownloadOutputs::parse_value("file").unwrap();
    handler
        .process_illust_downloads(
            bot.clone(),
            chat_id,
            &pixiv_client,
            vec![multi_illust.clone()],
            vec![],
            Some(&out_file),
        )
        .await
        .unwrap();
    let first_doc = docs_rx.try_recv().expect("expected first page document");
    let second_doc = docs_rx.try_recv().expect("expected second page document");
    assert!(multipart_parts(&first_doc)
        .iter()
        .any(|(h, b)| h.contains("Starlight_9001_p0.png") && *b == red.as_slice()));
    assert!(multipart_parts(&second_doc)
        .iter()
        .any(|(h, b)| h.contains("Starlight_9001_p1.png") && *b == blue.as_slice()));
    assert!(docs_rx.try_recv().is_err());

    // 3. `out=zip,tg` -> ZIP + Telegraph link + queued preview rewrite.
    let out_zip_tg = DownloadOutputs::parse_value("zip,tg").unwrap();
    handler
        .process_illust_downloads(
            bot.clone(),
            chat_id,
            &pixiv_client,
            vec![multi_illust.clone()],
            vec![],
            Some(&out_zip_tg),
        )
        .await
        .unwrap();
    let combo_zip = docs_rx.try_recv().expect("expected ZIP for out=zip,tg");
    assert!(multipart_parts(&combo_zip)
        .iter()
        .any(|(h, _)| h.contains(".zip\"")));
    let combo_tg = msgs_rx
        .try_recv()
        .expect("expected Telegraph message for out=zip,tg");
    let combo_body: Value = serde_json::from_slice(&combo_tg.body).unwrap();
    assert!(combo_body["text"].as_str().unwrap().contains(&page_url));

    // 4. `/telegraph` (`telegraph_only`) on multi-page Pixiv artwork -> Telegraph link + rewrite.
    let tg_only = DownloadOutputs::telegraph_only();
    handler
        .process_illust_downloads(
            bot.clone(),
            chat_id,
            &pixiv_client,
            vec![multi_illust.clone()],
            vec![],
            Some(&tg_only),
        )
        .await
        .unwrap();
    assert!(docs_rx.try_recv().is_err());
    let tg_msg = msgs_rx
        .try_recv()
        .expect("expected Telegraph link for /telegraph");
    let tg_body: Value = serde_json::from_slice(&tg_msg.body).unwrap();
    let tg_text = tg_body["text"].as_str().unwrap();
    assert!(tg_text.contains("Starlight - Alice"));
    assert!(tg_text.contains(&page_url));

    // Both Telegraph sends must have enqueued rewrite rows; worker rewrites preview -> public URLs.
    let rewrites = telegraph_rewrites::Entity::find()
        .all(repo.db())
        .await
        .unwrap();
    assert_eq!(rewrites.len(), 2);
    let rewrite_worker = TelegraphRewriteWorker::new(
        Arc::clone(&repo),
        Arc::new(TelegraphClient::new_with_urls(
            "fake".into(),
            format!("{base}/unused-upload"),
            base.clone(),
        )),
        30,
        3,
    );
    assert!(rewrite_worker.tick().await.unwrap());
    assert!(rewrite_worker.tick().await.unwrap());
    assert!(!rewrite_worker.tick().await.unwrap());

    // 5. Single-page `out=photo,file` sends both Photo and Document; ugoira `out=tg` rejected.
    let single_illust =
        pixiv_illust_fixture(9002, "Solo", "Bob", &[format!("{base}/pixiv/p0.png")]);
    let out_photo_file = DownloadOutputs::parse_value("photo,file").unwrap();
    handler
        .process_illust_downloads(
            bot.clone(),
            chat_id,
            &pixiv_client,
            vec![single_illust],
            vec![],
            Some(&out_photo_file),
        )
        .await
        .unwrap();
    assert!(photos_rx.try_recv().is_ok());
    assert!(docs_rx.try_recv().is_ok());

    handler
        .process_illust_downloads(
            bot.clone(),
            chat_id,
            &pixiv_client,
            vec![pixiv_ugoira_fixture(9003)],
            vec![],
            Some(&tg_only),
        )
        .await
        .unwrap();
    let ugoira_msg = msgs_rx
        .try_recv()
        .expect("expected static-only rejection for ugoira /telegraph");
    let ugoira_body: Value = serde_json::from_slice(&ugoira_msg.body).unwrap();
    assert!(ugoira_body["text"].as_str().unwrap().contains("静态图片"));

    // 6. Invalid `out=photo` on multi-page rejects upfront without sending any document or photo.
    let out_photo = DownloadOutputs::parse_value("photo").unwrap();
    handler
        .process_illust_downloads(
            bot,
            chat_id,
            &pixiv_client,
            vec![multi_illust],
            vec![],
            Some(&out_photo),
        )
        .await
        .unwrap();
    let invalid_msg = msgs_rx
        .try_recv()
        .expect("expected rejection for out=photo on multi-page");
    let invalid_body: Value = serde_json::from_slice(&invalid_msg.body).unwrap();
    assert!(invalid_body["text"].as_str().unwrap().contains("out=album"));
    assert!(docs_rx.try_recv().is_err());
    assert!(photos_rx.try_recv().is_err());
}

#[tokio::test]
async fn telegraph_routes_pixiv_artwork_url_id_and_reply_and_skips_rewrite_on_send_failure() {
    use super::super::export::DownloadOutputs;

    let server = MockServer::start().await;
    let base = server.uri();
    let red = png([255, 0, 0]);
    Mock::given(method("GET"))
        .and(path("/pixiv/fail-send.png"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(red))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/createPage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": {"url": format!("{base}/Should-Not-Rewrite")}
        })))
        .expect(1)
        .mount(&server)
        .await;

    let chat_id = ChatId(42);
    // Telegram rejects the Telegraph link send (500), then accepts the fallback error notice.
    Mock::given(method("POST"))
        .and(path("/botfake_token/SendMessage"))
        .and(|req: &Request| {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            body["text"]
                .as_str()
                .is_some_and(|t| t.contains("Should-Not-Rewrite"))
        })
        .respond_with(ResponseTemplate::new(500).set_body_json(json!({
            "ok": false, "error_code": 500, "description": "Internal Server Error"
        })))
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;
    let (notices_tx, mut notices_rx) = mpsc::unbounded_channel();
    Mock::given(method("POST"))
        .and(path("/botfake_token/SendMessage"))
        .respond_with(move |req: &Request| {
            notices_tx.send(req.clone()).unwrap();
            ResponseTemplate::new(200).set_body_json(json!({
                "ok": true,
                "result": {
                    "message_id": 12,
                    "date": 1700000000,
                    "chat": {"id": chat_id.0, "type": "private", "first_name": "Member"},
                    "from": {"id": 99, "is_bot": true, "first_name": "Bot"},
                    "text": "ok"
                }
            }))
        })
        .mount(&server)
        .await;

    let repo = Arc::new(setup_test_db().await.unwrap());
    repo.upsert_chat(chat_id.0, "private".into(), None, true, Default::default())
        .await
        .unwrap();
    let bot = Bot::new("fake_token")
        .set_api_url(base.parse().unwrap())
        .throttle(Limits::default());
    let cache = tempfile::tempdir().unwrap();
    let downloader = Arc::new(Downloader::new(
        reqwest::Client::new(),
        FileCacheManager::new(cache.path(), 7),
    ));
    let rewrite_config = IpfS3PreviewRewriteConfig {
        preview_gateway_url: "https://preview.example/ipfs".into(),
        public_gateway_url: "https://ipfs.io/ipfs".into(),
        delay_sec: 0,
    };
    let telegraph = TelegraphPublisher::new(
        Arc::new(TelegraphClient::new_with_urls(
            "fake".into(),
            format!("{base}/unused-upload"),
            base.clone(),
        )),
        Arc::new(PreviewGatewayMockUploader {
            preview_gateway: rewrite_config.preview_gateway_url.clone(),
            public_gateway: rewrite_config.public_gateway_url.clone(),
        }),
    );

    // 1. With `pixiv_client: None`, verify `/telegraph` routes Pixiv URL, bare ID, and bot-artwork
    //    reply directly into the Pixiv artwork branch (answering "Pixiv 功能未启用", not usage help).
    let no_pixiv_handler = BotHandler::new(crate::bot::BotHandlerConfig {
        repo: Arc::clone(&repo),
        pixiv_client: None,
        notifier: Notifier::new(bot.clone(), Arc::clone(&downloader)),
        default_sensitive_tags: vec![],
        owner_id: None,
        is_public_mode: false,
        image_size: pixiv_client::ImageSize::Large,
        require_mention_in_group: true,
        cache_dir: String::new(),
        log_dir: String::new(),
        booru_registry: Arc::default(),
        eh_client: None,
        eh_config: Arc::new(EhentaiConfig::default()),
        telegraph: Some(telegraph.clone()),
        rewrite_config: Some(rewrite_config.clone()),
        collection_wakeup: Arc::default(),
    });
    let reply_to_artwork: Message = serde_json::from_value(json!({
        "message_id": 11,
        "date": 1700000001,
        "from": {"id": 42, "is_bot": false, "first_name": "Member"},
        "chat": {"id": chat_id.0, "type": "private", "first_name": "Member"},
        "text": "/telegraph",
        "reply_to_message": {
            "message_id": 10,
            "date": 1700000000,
            "from": {"id": 99, "is_bot": true, "first_name": "Bot"},
            "chat": {"id": chat_id.0, "type": "private", "first_name": "Member"},
            "text": "https://www.pixiv.net/artworks/123456\nBy Artist",
            "entities": [{
                "offset": 42,
                "length": 6,
                "type": "text_link",
                "url": "https://www.pixiv.net/users/789"
            }]
        }
    }))
    .unwrap();
    for (msg, args) in [
        (
            test_chat_message(chat_id, "/telegraph"),
            "https://www.pixiv.net/artworks/123456".to_string(),
        ),
        (
            test_chat_message(chat_id, "/telegraph"),
            "123456".to_string(),
        ),
        (reply_to_artwork, String::new()),
    ] {
        no_pixiv_handler
            .handle_telegraph(bot.clone(), msg, chat_id, args)
            .await
            .unwrap();
        let notice = notices_rx
            .try_recv()
            .expect("expected Pixiv disabled notice");
        let body: Value = serde_json::from_slice(&notice.body).unwrap();
        assert_eq!(body["text"].as_str(), Some("Pixiv 功能未启用"));
    }

    // 1b. Non-collection `/download` & `/telegraph` reject unknown option tokens (with v1.0 hint
    //     for `telegraph=`) without rejecting URL query strings or reply text containing `k=v`.
    no_pixiv_handler
        .handle_download(
            bot.clone(),
            test_chat_message(chat_id, "/download"),
            chat_id,
            "https://e-hentai.org/g/12345/abcdef1234/ telegraph=on".to_string(),
        )
        .await
        .unwrap();
    let tg_hint: Value = serde_json::from_slice(&notices_rx.try_recv().unwrap().body).unwrap();
    assert!(tg_hint["text"].as_str().unwrap().contains("out=tg"));

    no_pixiv_handler
        .handle_download(
            bot.clone(),
            test_chat_message(chat_id, "/download"),
            chat_id,
            "123456 ot=file".to_string(),
        )
        .await
        .unwrap();
    let bad_opt: Value = serde_json::from_slice(&notices_rx.try_recv().unwrap().body).unwrap();
    assert!(bad_opt["text"].as_str().unwrap().contains("ot=file"));

    no_pixiv_handler
        .handle_telegraph(
            bot.clone(),
            test_chat_message(chat_id, "/telegraph"),
            chat_id,
            "123456 limit=10".to_string(),
        )
        .await
        .unwrap();
    let bad_limit: Value = serde_json::from_slice(&notices_rx.try_recv().unwrap().body).unwrap();
    assert!(bad_limit["text"].as_str().unwrap().contains("limit=N"));

    let reply_with_kv: Message = serde_json::from_value(json!({
        "message_id": 12,
        "date": 1700000001,
        "from": {"id": 42, "is_bot": false, "first_name": "Member"},
        "chat": {"id": chat_id.0, "type": "private", "first_name": "Member"},
        "text": "/download",
        "reply_to_message": {
            "message_id": 10,
            "date": 1700000000,
            "from": {"id": 42, "is_bot": false, "first_name": "Member"},
            "chat": {"id": chat_id.0, "type": "private", "first_name": "Member"},
            "text": "note foo=bar https://www.pixiv.net/artworks/123456?ref=1"
        }
    }))
    .unwrap();
    for (msg, args) in [
        (
            test_chat_message(chat_id, "/download"),
            "https://www.pixiv.net/artworks/123456?foo=bar".to_string(),
        ),
        (reply_with_kv, String::new()),
    ] {
        no_pixiv_handler
            .handle_download(bot.clone(), msg, chat_id, args)
            .await
            .unwrap();
        let notice: Value = serde_json::from_slice(&notices_rx.try_recv().unwrap().body).unwrap();
        assert_eq!(notice["text"].as_str(), Some("Pixiv 功能未启用"));
    }

    // 2. When Telegram SendMessage fails for a Pixiv Telegraph page, no rewrite row is enqueued.
    let pixiv_client = PixivClient::new("fake".into()).unwrap();
    let handler = BotHandler::new(crate::bot::BotHandlerConfig {
        repo: Arc::clone(&repo),
        pixiv_client: Some(pixiv_client.clone()),
        notifier: Notifier::new(bot.clone(), downloader),
        default_sensitive_tags: vec![],
        owner_id: None,
        is_public_mode: false,
        image_size: pixiv_client::ImageSize::Large,
        require_mention_in_group: true,
        cache_dir: String::new(),
        log_dir: String::new(),
        booru_registry: Arc::default(),
        eh_client: None,
        eh_config: Arc::new(EhentaiConfig::default()),
        telegraph: Some(telegraph),
        rewrite_config: Some(rewrite_config),
        collection_wakeup: Arc::default(),
    });
    let illust = pixiv_illust_fixture(
        9004,
        "NoRewrite",
        "Carol",
        &[format!("{base}/pixiv/fail-send.png")],
    );
    handler
        .process_illust_downloads(
            bot,
            chat_id,
            &pixiv_client,
            vec![illust],
            vec![],
            Some(&DownloadOutputs::telegraph_only()),
        )
        .await
        .unwrap();
    assert!(telegraph_rewrites::Entity::find()
        .all(repo.db())
        .await
        .unwrap()
        .is_empty());
}
