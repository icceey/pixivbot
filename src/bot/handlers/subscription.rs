mod author;
mod booru;
mod channel;
mod ehentai;
mod helpers;
mod list;
mod pixiv_tag;
mod ranking;
mod types;

pub use list::{parse_list_callback_data, LIST_CALLBACK_PREFIX};
pub use types::ListPaginationAction;

pub(super) use types::{BatchResult, PAGE_SIZE};

#[cfg(test)]
mod tests {
    use crate::booru::BooruSiteRegistry;
    use crate::bot::notifier::Notifier;
    use crate::bot::BotHandler;
    use crate::cache::FileCacheManager;
    use crate::config::EhentaiConfig;
    use crate::db::entities::eh_download_queue;
    use crate::db::repo::eh_download_queue::STATUS_CANCELED;
    use crate::db::repo::eh_gallery_jobs::EhGalleryVariant;
    use crate::db::repo::tests_helpers;
    use crate::db::types::{
        DeliveryPreference, EhFilter, PixivTagFilter, SubscriptionFilter, TagFilter, TaskType,
    };
    use crate::pixiv::client::PixivClient;
    use crate::pixiv::downloader::Downloader;
    use reqwest::Client;
    use sea_orm::EntityTrait;
    use std::sync::Arc;
    use teloxide::adaptors::throttle::Limits;
    use teloxide::requests::RequesterExt;
    use teloxide::types::{ChatId, Message};
    use teloxide::Bot;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn make_test_handler(
        repo: Arc<crate::db::repo::Repo>,
    ) -> (MockServer, crate::bot::notifier::ThrottledBot, BotHandler) {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/botfake_token/SendMessage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "result": {
                    "message_id": 42,
                    "date": 1700000000,
                    "chat": {"id": -100, "type": "private"}
                }
            })))
            .mount(&server)
            .await;
        let api_url = url::Url::parse(&server.uri()).unwrap();
        let bot = Bot::new("fake_token")
            .set_api_url(api_url)
            .throttle(Limits::default());
        let downloader = Arc::new(Downloader::new(
            Client::new(),
            FileCacheManager::new("data/test_cache", 7),
        ));
        let handler = BotHandler::new(crate::bot::BotHandlerConfig {
            repo,
            pixiv_client: Some(PixivClient::new("fake_refresh_token".to_string()).unwrap()),
            notifier: Notifier::new(bot.clone(), downloader),
            default_sensitive_tags: Vec::new(),
            owner_id: None,
            is_public_mode: false,
            image_size: pixiv_client::ImageSize::Large,
            require_mention_in_group: true,
            cache_dir: "data/test_cache".to_string(),
            log_dir: "data/test_logs".to_string(),
            booru_registry: Arc::new(BooruSiteRegistry::default()),
            eh_client: None,
            eh_config: Arc::new(EhentaiConfig::default()),
            telegraph: None,
            rewrite_config: None,
            collection_wakeup: Arc::default(),
        });
        (server, bot, handler)
    }

    #[tokio::test]
    async fn list_html_hash_ids_and_cross_channel_unsub_enforce_chat_isolation() {
        let repo = Arc::new(tests_helpers::setup_test_db().await.unwrap());
        for chat_id in [-100, -200] {
            repo.upsert_chat(
                chat_id,
                "private".to_string(),
                None,
                true,
                Default::default(),
            )
            .await
            .unwrap();
        }

        let pixiv_tag_task = repo
            .get_or_create_task(TaskType::PixivTag, "原神".to_string(), None)
            .await
            .unwrap();
        let booru_task = repo
            .get_or_create_task(TaskType::BooruTag, "yd:blue sky|f=s".to_string(), None)
            .await
            .unwrap();
        let shared_eh_task = repo
            .get_or_create_task(
                TaskType::Ehentai,
                r"ehq:artist:pipe%7Cname|f=r4.5".to_string(),
                None,
            )
            .await
            .unwrap();
        let other_chat_only_task = repo
            .get_or_create_task(TaskType::Author, "999999".to_string(), Some("Other".into()))
            .await
            .unwrap();

        let pixiv_sub = repo
            .upsert_subscription(
                -100,
                pixiv_tag_task.id,
                TagFilter::default(),
                Some(SubscriptionFilter::PixivTag(PixivTagFilter {
                    min_views: Some(3000),
                    min_bookmarks: None,
                    min_bookmark_rate: Some(0.15),
                    max_pages: Some(10),
                })),
                DeliveryPreference::default(),
            )
            .await
            .unwrap();
        let booru_sub = repo
            .upsert_subscription(
                -100,
                booru_task.id,
                TagFilter::default(),
                None,
                DeliveryPreference::default(),
            )
            .await
            .unwrap();
        let eh_sub_100 = repo
            .upsert_subscription(
                -100,
                shared_eh_task.id,
                TagFilter::default(),
                Some(SubscriptionFilter::Ehentai(EhFilter {
                    min_rating: Some(4.5),
                    ..Default::default()
                })),
                DeliveryPreference {
                    add_telegraph: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let eh_sub_200 = repo
            .upsert_subscription(
                -200,
                shared_eh_task.id,
                TagFilter::default(),
                None,
                DeliveryPreference::default(),
            )
            .await
            .unwrap();
        let foreign_sub = repo
            .upsert_subscription(
                -200,
                other_chat_only_task.id,
                TagFilter::default(),
                None,
                DeliveryPreference::default(),
            )
            .await
            .unwrap();

        let (server, bot, handler) = make_test_handler(Arc::clone(&repo)).await;

        handler
            .handle_list(bot.clone(), ChatId(-100), None, String::new())
            .await
            .unwrap();

        let list_payload = server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter_map(|req| serde_json::from_slice::<serde_json::Value>(&req.body).ok())
            .find(|payload| {
                payload["text"]
                    .as_str()
                    .is_some_and(|text| text.starts_with("📋"))
            })
            .unwrap();
        assert_eq!(list_payload["parse_mode"].as_str(), Some("HTML"));
        let list_text = list_payload["text"].as_str().unwrap();
        assert!(list_text.contains(&format!("<code>#{}</code>", pixiv_sub.id)));
        assert!(list_text.contains(&format!("<code>#{}</code>", booru_sub.id)));
        assert!(list_text.contains(&format!("<code>#{}</code>", eh_sub_100.id)));
        assert!(list_text.contains("评分≥4.5"));
        assert!(list_text.contains("多图 +tg"));
        assert!(list_text.contains("浏览≥3000"));
        assert!(!list_text.contains("ehq:"));

        // Cross-chat `#id` unsubscribe from chat -100 must NOT delete chat -200's subscription.
        handler
            .handle_unsub_author(
                bot.clone(),
                ChatId(-100),
                None,
                format!("#{} #{}", foreign_sub.id, eh_sub_200.id),
            )
            .await
            .unwrap();
        assert!(repo.subscription_exists(foreign_sub.id).await.unwrap());
        assert!(repo.subscription_exists(eh_sub_200.id).await.unwrap());

        // Batch cross-channel `#id` unsubscribe (space and comma separated) deletes all 3 in -100.
        handler
            .handle_unsub_author(
                bot,
                ChatId(-100),
                None,
                format!("#{} #{},#{}", pixiv_sub.id, booru_sub.id, eh_sub_100.id),
            )
            .await
            .unwrap();
        assert!(!repo.subscription_exists(pixiv_sub.id).await.unwrap());
        assert!(!repo.subscription_exists(booru_sub.id).await.unwrap());
        assert!(!repo.subscription_exists(eh_sub_100.id).await.unwrap());
        // Orphaned tasks cleaned up; shared EH task preserved for chat -200.
        assert!(repo
            .get_task_by_type_value(TaskType::PixivTag, "原神")
            .await
            .unwrap()
            .is_none());
        assert!(repo
            .get_task_by_type_value(TaskType::BooruTag, "yd:blue sky|f=s")
            .await
            .unwrap()
            .is_none());
        assert!(repo.subscription_exists(eh_sub_200.id).await.unwrap());
    }

    #[tokio::test]
    async fn unsub_by_id_and_unsubthis_cancel_queued_eh_deliveries() {
        let repo = Arc::new(tests_helpers::setup_test_db().await.unwrap());
        repo.upsert_chat(-100, "private".to_string(), None, true, Default::default())
            .await
            .unwrap();

        let task_a = repo
            .get_or_create_task(TaskType::Ehentai, "eh:artist:cancel_by_id".into(), None)
            .await
            .unwrap();
        let task_b = repo
            .get_or_create_task(TaskType::Ehentai, "eh:artist:cancel_by_reply".into(), None)
            .await
            .unwrap();
        let sub_a = repo
            .upsert_subscription(
                -100,
                task_a.id,
                TagFilter::default(),
                None,
                DeliveryPreference::default(),
            )
            .await
            .unwrap();
        let sub_b = repo
            .upsert_subscription(
                -100,
                task_b.id,
                TagFilter::default(),
                None,
                DeliveryPreference::default(),
            )
            .await
            .unwrap();

        let variant = EhGalleryVariant::archive("1280x");
        let queued_a = repo
            .enqueue_eh_subscription_download(
                -100,
                sub_a.id,
                50_001,
                "aaaaaaaaaa",
                "Gallery A",
                false,
                &variant,
                None,
                true,
                None,
            )
            .await
            .unwrap()
            .unwrap();
        let queued_b = repo
            .enqueue_eh_subscription_download(
                -100,
                sub_b.id,
                50_002,
                "bbbbbbbbbb",
                "Gallery B",
                false,
                &variant,
                None,
                true,
                None,
            )
            .await
            .unwrap()
            .unwrap();

        repo.save_message(-100, 777, sub_b.id, None).await.unwrap();

        let (_server, bot, handler) = make_test_handler(Arc::clone(&repo)).await;

        // 1. Delete via `/unsub #<id>` cancels queued EH delivery and cleans orphan task.
        handler
            .handle_unsub_author(bot.clone(), ChatId(-100), None, format!("#{}", sub_a.id))
            .await
            .unwrap();
        assert!(!repo.subscription_exists(sub_a.id).await.unwrap());
        assert!(repo
            .get_task_by_type_value(TaskType::Ehentai, "eh:artist:cancel_by_id")
            .await
            .unwrap()
            .is_none());
        let row_a = eh_download_queue::Entity::find_by_id(queued_a.id)
            .one(repo.db())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row_a.status, STATUS_CANCELED);

        // 2. Delete via `/unsubthis` (reply) also cancels queued EH delivery and cleans orphan task.
        let reply_msg: Message = serde_json::from_value(serde_json::json!({
            "message_id": 778,
            "date": 1700000001,
            "chat": {"id": -100, "type": "private"},
            "text": "/unsubthis",
            "reply_to_message": {
                "message_id": 777,
                "date": 1700000000,
                "chat": {"id": -100, "type": "private"},
                "text": "pushed gallery"
            }
        }))
        .unwrap();
        handler
            .handle_unsub_this(bot, reply_msg, ChatId(-100))
            .await
            .unwrap();
        assert!(!repo.subscription_exists(sub_b.id).await.unwrap());
        assert!(repo
            .get_task_by_type_value(TaskType::Ehentai, "eh:artist:cancel_by_reply")
            .await
            .unwrap()
            .is_none());
        let row_b = eh_download_queue::Entity::find_by_id(queued_b.id)
            .one(repo.db())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row_b.status, STATUS_CANCELED);
    }
}
