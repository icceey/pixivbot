use super::caption::CaptionStrategy;
use super::{
    BatchSendResult, ContinuationNumbering, DownloadButtonConfig, Notifier, MAX_PER_GROUP,
};
use teloxide::prelude::*;
use teloxide::types::ChatAction;
use tracing::{error, info, warn};

impl Notifier {
    /// 核心逻辑：下载 -> 分批 -> 发送
    pub(super) async fn process_batch_send(
        &self,
        chat_id: ChatId,
        image_urls: &[String],
        caption_strategy: CaptionStrategy<'_>,
        has_spoiler: bool,
        download_config: &DownloadButtonConfig,
        continuation_numbering: Option<ContinuationNumbering>,
    ) -> BatchSendResult {
        let total = image_urls.len();
        if total == 0 {
            return BatchSendResult::all_failed(0);
        }

        info!("Sending {} image(s) for chat {}", total, chat_id);

        if let Err(e) = self
            .bot
            .send_chat_action(chat_id, ChatAction::UploadPhoto)
            .await
        {
            warn!("Failed to set chat action for chat {}: {:#}", chat_id, e);
        }

        let local_paths = match self.downloader.download_all(image_urls).await {
            Ok(paths) => paths,
            Err(e) => {
                error!("Image download failed for chat {}: {:#}", chat_id, e);
                return BatchSendResult::all_failed(total);
            }
        };

        let continuation_numbering =
            continuation_numbering.unwrap_or_else(|| ContinuationNumbering::for_item_count(total));
        let total_batches = continuation_numbering.total_batches;
        let mut single_photo_keyboard = (total == 1)
            .then(|| download_config.build_keyboard())
            .flatten();

        let mut succeeded = Vec::new();
        let mut failed = Vec::new();
        let mut current_idx = 0;
        let mut first_message_id: Option<i32> = None;

        for (batch_idx, path_chunk) in local_paths.chunks(MAX_PER_GROUP).enumerate() {
            let batch_size = path_chunk.len();
            let batch_end_idx = current_idx + batch_size;

            let batch_caption_strategy = match &caption_strategy {
                CaptionStrategy::Individual(all_captions) => {
                    CaptionStrategy::Individual(&all_captions[current_idx..batch_end_idx])
                }
                CaptionStrategy::Shared(caption) => CaptionStrategy::Shared(*caption),
            };

            let silent = continuation_numbering.display_batch_number(batch_idx) > 1;

            match self
                .send_media_batch(
                    chat_id,
                    path_chunk,
                    &batch_caption_strategy,
                    has_spoiler,
                    single_photo_keyboard.take(),
                    batch_idx,
                    continuation_numbering,
                    silent,
                )
                .await
            {
                Ok(msg_id) => {
                    succeeded.extend(current_idx..batch_end_idx);
                    if first_message_id.is_none() {
                        first_message_id = msg_id;
                    }
                }
                Err(e) => {
                    warn!(
                        "Batch {}/{} failed for chat {}: {:#}",
                        continuation_numbering.display_batch_number(batch_idx),
                        total_batches,
                        chat_id,
                        e
                    );
                    failed.extend(current_idx..batch_end_idx);
                }
            }

            current_idx += batch_size;
        }

        if !failed.is_empty() {
            error!(
                "❌ Sent {}/{} images to chat {}",
                succeeded.len(),
                total,
                chat_id
            );
        } else {
            info!("✅ All {} images sent to chat {}", total, chat_id);
        }

        BatchSendResult {
            succeeded_indices: succeeded,
            failed_indices: failed,
            first_message_id,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::FileCacheManager;
    use crate::db::entities::chats;
    use crate::pixiv::downloader::Downloader;
    use std::sync::Arc;
    use teloxide::adaptors::throttle::Limits;
    use wiremock::matchers::{method, path, path_regex};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn trailing_single_image_chunk_uses_send_photo_with_continuation_caption() {
        let dir = tempfile::tempdir().unwrap();
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path_regex("/img/.*"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"img".to_vec()))
            .expect((MAX_PER_GROUP + 1) as u64)
            .mount(&server)
            .await;
        Mock::given(path("/botfake_token/SendChatAction"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"ok": true, "result": true})),
            )
            .mount(&server)
            .await;

        let group_messages: Vec<_> = (0..MAX_PER_GROUP)
            .map(|i| {
                serde_json::json!({
                    "message_id": 101 + i as i32,
                    "date": 1700000000,
                    "chat": {"id": 42, "type": "private"}
                })
            })
            .collect();
        Mock::given(path("/botfake_token/SendMediaGroup"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"ok": true, "result": group_messages})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(path("/botfake_token/SendPhoto"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "result": {
                    "message_id": 200,
                    "date": 1700000000,
                    "chat": {"id": 42, "type": "private"}
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let notifier = Notifier::new(
            Bot::new("fake_token")
                .set_api_url(url::Url::parse(&server.uri()).unwrap())
                .throttle(Limits::default()),
            Arc::new(Downloader::new(
                reqwest::Client::new(),
                FileCacheManager::new(dir.path().join("cache"), 7),
            )),
        );

        let urls: Vec<String> = (0..=MAX_PER_GROUP)
            .map(|i| format!("{}/img/{}.jpg", server.uri(), i))
            .collect();
        let chat = chats::Model {
            id: 42,
            r#type: "private".to_string(),
            title: None,
            enabled: true,
            blur_sensitive_tags: false,
            excluded_tags: Default::default(),
            sensitive_tags: Default::default(),
            allow_without_mention: false,
            created_at: chrono::Utc::now().naive_utc(),
        };
        let download_config = DownloadButtonConfig::for_pixiv_chat(999, &chat);

        let result = notifier
            .notify_with_images(
                ChatId(42),
                &urls,
                Some("base caption"),
                true,
                &download_config,
                None,
            )
            .await;

        assert!(result.is_complete_success());
        assert_eq!(
            result.succeeded_indices,
            (0..=MAX_PER_GROUP).collect::<Vec<_>>()
        );
        assert_eq!(result.first_message_id, Some(101));
        server.verify().await;

        let requests = server.received_requests().await.unwrap();
        let send_photo_req = requests
            .iter()
            .find(|req| req.url.path() == "/botfake_token/SendPhoto")
            .expect("expected SendPhoto request for trailing single-image chunk");
        let body = String::from_utf8_lossy(&send_photo_req.body);
        assert!(body.contains("name=\"caption\""), "body: {body}");
        assert!(body.contains("\\(continued 2/2\\)"), "body: {body}");
        assert!(body.contains("name=\"parse_mode\""), "body: {body}");
        assert!(body.contains("MarkdownV2"), "body: {body}");
        assert!(
            body.contains("name=\"disable_notification\""),
            "body: {body}"
        );
        assert!(body.contains("name=\"has_spoiler\""), "body: {body}");
        assert!(!body.contains("name=\"reply_markup\""), "body: {body}");
    }
}
