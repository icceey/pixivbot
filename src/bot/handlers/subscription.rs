mod author;
mod booru;
mod channel;
mod edit;
mod ehentai;
mod helpers;
mod list;
mod params;
mod pixiv_tag;
mod queue;
mod ranking;
mod types;
mod unsub;

pub use list::{parse_list_callback_data, LIST_CALLBACK_PREFIX};
pub(super) use params::looks_like_option_token;
pub use types::{ListFilter, ListPaginationAction};

pub(super) use types::{BatchResult, PAGE_SIZE};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::booru::BooruSiteRegistry;
    use crate::bot::notifier::Notifier;
    use crate::bot::BotHandler;
    use crate::cache::FileCacheManager;
    use crate::config::{BooruSiteConfig, EhentaiConfig, ImageSize, MultiDelivery, SingleDelivery};
    use crate::db::entities::eh_download_queue;
    use crate::db::repo::eh_download_queue::STATUS_CANCELED;
    use crate::db::repo::eh_gallery_jobs::EhGalleryVariant;
    use crate::db::repo::tests_helpers;
    use crate::db::types::{
        BooruFilter, DeliveryPreference, EhFilter, EhTagState, PixivTagFilter, SubscriptionFilter,
        SubscriptionState, TagFilter, TaskType,
    };
    use crate::pixiv::client::PixivClient;
    use crate::pixiv::downloader::Downloader;
    use crate::pixiv::PixivGallery;
    use crate::scheduler::CollectionSource;
    use booru_client::BooruRating;
    use reqwest::Client;
    use sea_orm::EntityTrait;
    use std::sync::Arc;
    use teloxide::adaptors::throttle::Limits;
    use teloxide::requests::RequesterExt;
    use teloxide::types::{ChatId, Message};
    use teloxide::Bot;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn text_message(chat_id: i64, text: &str) -> Message {
        serde_json::from_value(serde_json::json!({
            "message_id": 700,
            "date": 1700000001,
            "chat": {"id": chat_id, "type": "private"},
            "text": text
        }))
        .unwrap()
    }

    async fn make_test_handler_with(
        repo: Arc<crate::db::repo::Repo>,
        booru_registry: Arc<BooruSiteRegistry>,
        eh_client: Option<Arc<eh_client::EhClient>>,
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
            booru_registry,
            eh_client,
            eh_config: Arc::new(EhentaiConfig::default()),
            telegraph: None,
            rewrite_config: None,
            collection_wakeup: Arc::default(),
        });
        (server, bot, handler)
    }

    async fn make_test_handler(
        repo: Arc<crate::db::repo::Repo>,
    ) -> (MockServer, crate::bot::notifier::ThrottledBot, BotHandler) {
        make_test_handler_with(repo, Arc::new(BooruSiteRegistry::default()), None).await
    }

    async fn last_sent_payload(server: &MockServer) -> serde_json::Value {
        server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter_map(|req| serde_json::from_slice::<serde_json::Value>(&req.body).ok())
            .last()
            .expect("expected at least one SendMessage request")
    }

    #[tokio::test]
    async fn list_filter_pagination_and_unsub_enforce_hash_prefix_and_chat_isolation() {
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
                    min_bookmark_rate_strict: false,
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

        // 1. Full `/list` renders HTML with `#id` across all channels and no raw `ehq:`.
        handler
            .handle_list(bot.clone(), ChatId(-100), None, String::new())
            .await
            .unwrap();
        let list_payload = last_sent_payload(&server).await;
        assert_eq!(list_payload["parse_mode"].as_str(), Some("HTML"));
        let list_text = list_payload["text"].as_str().unwrap();
        assert!(list_text.contains(&format!("<code>#{}</code>", pixiv_sub.id)));
        assert!(list_text.contains(&format!("<code>#{}</code>", booru_sub.id)));
        assert!(list_text.contains(&format!("<code>#{}</code>", eh_sub_100.id)));
        assert!(!list_text.contains("ehq:"));

        // 2. `/list yd` filters to Booru site `yd` only; callback builder round-trips filters
        //    and refuses >64-byte payloads instead of silently dropping the filter.
        handler
            .handle_list(bot.clone(), ChatId(-100), None, "yd".to_string())
            .await
            .unwrap();
        let filtered_payload = last_sent_payload(&server).await;
        let filtered_text = filtered_payload["text"].as_str().unwrap();
        assert!(filtered_text.contains(&format!("<code>#{}</code>", booru_sub.id)));
        assert!(!filtered_text.contains(&format!("<code>#{}</code>", pixiv_sub.id)));
        assert!(!filtered_text.contains(&format!("<code>#{}</code>", eh_sub_100.id)));

        for (page, is_channel, filter) in [
            (2, true, ListFilter::BooruSite("yandere".to_string())),
            (1, false, ListFilter::Ehentai),
        ] {
            let built = list::build_list_callback_data(page, ChatId(-100), is_channel, &filter)
                .expect("callback data should fit 64 bytes");
            assert!(built.len() <= 64);
            assert_eq!(
                parse_list_callback_data(&built),
                Some(ListPaginationAction::Page {
                    page,
                    target_chat_id: Some(ChatId(-100)),
                    is_channel,
                    filter,
                })
            );
        }
        assert!(list::build_list_callback_data(
            1,
            ChatId(-1001234567890),
            true,
            &ListFilter::BooruSite("a".repeat(50)),
        )
        .is_none());

        // 3. Bare digits in `/unsub` are rejected safely without deleting anything.
        handler
            .handle_unsub(
                bot.clone(),
                text_message(-100, "/unsub 123456"),
                ChatId(-100),
                None,
                format!("{}", pixiv_sub.id),
            )
            .await
            .unwrap();
        assert!(repo.subscription_exists(pixiv_sub.id).await.unwrap());
        let bare_reply = last_sent_payload(&server).await;
        assert_eq!(bare_reply["parse_mode"].as_str(), Some("HTML"));
        assert!(bare_reply["text"].as_str().unwrap().contains('#'));

        // 4. Cross-chat `#id` unsubscribe from chat -100 must NOT delete chat -200's subscriptions.
        handler
            .handle_unsub(
                bot.clone(),
                text_message(-100, "/unsub"),
                ChatId(-100),
                None,
                format!("#{} #{}", foreign_sub.id, eh_sub_200.id),
            )
            .await
            .unwrap();
        assert!(repo.subscription_exists(foreign_sub.id).await.unwrap());
        assert!(repo.subscription_exists(eh_sub_200.id).await.unwrap());

        // 5. Batch cross-channel `#id` unsubscribe (space & comma separated) deletes all 3 in -100.
        handler
            .handle_unsub(
                bot,
                text_message(-100, "/unsub"),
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
    async fn unsub_by_id_and_reply_unsub_cancel_queued_eh_deliveries() {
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
            .handle_unsub(
                bot.clone(),
                text_message(-100, "/unsub"),
                ChatId(-100),
                None,
                format!("#{}", sub_a.id),
            )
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

        // 2. Delete via reply `/unsub` (empty args) also cancels queued EH delivery and cleans orphan task.
        let reply_msg: Message = serde_json::from_value(serde_json::json!({
            "message_id": 778,
            "date": 1700000001,
            "chat": {"id": -100, "type": "private"},
            "text": "/unsub",
            "reply_to_message": {
                "message_id": 777,
                "date": 1700000000,
                "chat": {"id": -100, "type": "private"},
                "text": "pushed gallery"
            }
        }))
        .unwrap();
        handler
            .handle_unsub(bot, reply_msg, ChatId(-100), None, String::new())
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

    #[tokio::test]
    async fn edit_patches_clears_rebinds_preserving_progress_and_enforces_constraints() {
        let repo = Arc::new(tests_helpers::setup_test_db().await.unwrap());
        for chat_id in [-100, -200] {
            repo.upsert_chat(chat_id, "private".into(), None, true, Default::default())
                .await
                .unwrap();
        }

        let sites: Vec<BooruSiteConfig> = serde_json::from_value(serde_json::json!([
            {"name": "yd", "engine_type": "moebooru", "base_url": "https://yande.re"},
            {"name": "gel", "engine_type": "gelbooru", "base_url": "https://gelbooru.com"}
        ]))
        .unwrap();
        let registry = BooruSiteRegistry::from_configs(&sites);
        let (server, bot, handler) =
            make_test_handler_with(Arc::clone(&repo), registry, None).await;

        // Setup PixivTag, BooruTag (yd + gel), and Ehentai subscriptions.
        let ptag_task = repo
            .get_or_create_task(TaskType::PixivTag, "原神".into(), None)
            .await
            .unwrap();
        let ptag_sub = repo
            .upsert_subscription(
                -100,
                ptag_task.id,
                TagFilter::from_parts(vec!["白丝".into()], vec!["AI生成".into()]),
                Some(SubscriptionFilter::PixivTag(PixivTagFilter {
                    min_views: Some(3000),
                    min_bookmarks: Some(500),
                    min_bookmark_rate: Some(0.15),
                    min_bookmark_rate_strict: false,
                    max_pages: Some(10),
                })),
                DeliveryPreference {
                    single: Some(vec![SingleDelivery::Photo, SingleDelivery::File]),
                    image_size: Some(ImageSize::Original),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let booru_task = repo
            .get_or_create_task(TaskType::BooruTag, "yd:landscape".into(), None)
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

        let gel_task = repo
            .get_or_create_task(TaskType::BooruTag, "gel:cat".into(), None)
            .await
            .unwrap();
        let gel_sub = repo
            .upsert_subscription(
                -100,
                gel_task.id,
                TagFilter::default(),
                None,
                DeliveryPreference::default(),
            )
            .await
            .unwrap();

        let eh_task = repo
            .get_or_create_task(
                TaskType::Ehentai,
                "eh:female:elf|c=2|f=r4.5p20".into(),
                None,
            )
            .await
            .unwrap();
        let eh_sub = repo
            .upsert_subscription(
                -100,
                eh_task.id,
                TagFilter::default(),
                Some(SubscriptionFilter::Ehentai(EhFilter {
                    min_rating: Some(4.5),
                    min_rating_strict: false,
                    min_pages: Some(20),
                    max_pages: Some(100),
                })),
                DeliveryPreference {
                    add_telegraph: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let eh_progress = Some(SubscriptionState::EhTag(EhTagState {
            pushed_gids: vec![1001, 1002],
            latest_posted_ts: 1_700_000_000,
            pending_galleries: vec![],
            pending_high_water_ts: 0,
        }));
        repo.update_subscription_latest_data(eh_sub.id, eh_progress.clone())
            .await
            .unwrap();

        // A second EH subscription in -100 to test rebind collision.
        let eh_colliding_task = repo
            .get_or_create_task(TaskType::Ehentai, "eh:female:elf".into(), None)
            .await
            .unwrap();
        let _eh_colliding_sub = repo
            .upsert_subscription(
                -100,
                eh_colliding_task.id,
                TagFilter::default(),
                None,
                DeliveryPreference::default(),
            )
            .await
            .unwrap();

        // 1. Cross-chat `/edit` from chat -200 must NOT modify chat -100's subscription.
        handler
            .handle_edit(
                bot.clone(),
                ChatId(-200),
                None,
                format!("#{} v=9999", ptag_sub.id),
            )
            .await
            .unwrap();
        let (unchanged_ptag, _) = repo
            .get_subscription_with_task(-100, ptag_sub.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            unchanged_ptag.pixiv_tag_filter().unwrap().min_views,
            Some(3000)
        );

        // 2. PixivTag incremental update & clear (`b=-`, `p=-`, `tags=-`, `size=-`, strict `r>0.15`), preserving `v`.
        handler
            .handle_edit(
                bot.clone(),
                ChatId(-100),
                None,
                format!("#{} b=- p=- tags=- size=- r>0.15", ptag_sub.id),
            )
            .await
            .unwrap();
        let (updated_ptag, _) = repo
            .get_subscription_with_task(-100, ptag_sub.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            updated_ptag.pixiv_tag_filter(),
            Some(&PixivTagFilter {
                min_views: Some(3000),
                min_bookmarks: None,
                min_bookmark_rate: Some(0.15),
                min_bookmark_rate_strict: true,
                max_pages: None,
            })
        );
        assert!(updated_ptag
            .pixiv_tag_filter()
            .unwrap()
            .format_for_display()
            .contains("收藏率>15%"));
        assert!(updated_ptag.filter_tags.is_empty());
        assert_eq!(updated_ptag.delivery.image_size, None);
        assert_eq!(
            updated_ptag.delivery.single,
            Some(vec![SingleDelivery::Photo, SingleDelivery::File])
        );

        // Clearing `v=-` when `b` is already None must be rejected (PixivTag needs v or b).
        handler
            .handle_edit(
                bot.clone(),
                ChatId(-100),
                None,
                format!("#{} v=-", ptag_sub.id),
            )
            .await
            .unwrap();
        let (still_valid_ptag, _) = repo
            .get_subscription_with_task(-100, ptag_sub.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            still_valid_ptag.pixiv_tag_filter().unwrap().min_views,
            Some(3000)
        );

        // 3. Booru `/edit` rebinds task when filter signature changes (`yd:landscape` -> `yd:landscape|f=sr`)
        //    and cleans up the orphaned old task.
        handler
            .handle_edit(
                bot.clone(),
                ChatId(-100),
                None,
                format!("#{} s=50 r=s single=file", booru_sub.id),
            )
            .await
            .unwrap();
        let (rebound_booru, new_booru_task) = repo
            .get_subscription_with_task(-100, booru_sub.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(new_booru_task.value, "yd:landscape|f=sr");
        assert_eq!(
            rebound_booru.booru_filter(),
            Some(&BooruFilter::new(Some(50), None, vec![BooruRating::Safe]))
        );
        assert_eq!(
            rebound_booru.delivery.single,
            Some(vec![SingleDelivery::File])
        );
        assert!(repo
            .get_task_by_type_value(TaskType::BooruTag, "yd:landscape")
            .await
            .unwrap()
            .is_none());

        // Booru rejects `multi=`, `size=`, and Gelbooru rejects `f=`.
        for bad_args in [
            format!("#{} multi=zip", booru_sub.id),
            format!("#{} size=orig", booru_sub.id),
            format!("#{} f=10", gel_sub.id),
        ] {
            handler
                .handle_edit(bot.clone(), ChatId(-100), None, bad_args)
                .await
                .unwrap();
        }
        let (unchanged_gel, _) = repo
            .get_subscription_with_task(-100, gel_sub.id)
            .await
            .unwrap()
            .unwrap();
        assert!(unchanged_gel.booru_filter().is_none());

        // 4. EH `/edit` rebinds task preserving `id` & `latest_data`, cleans orphan old task,
        //    and `multi=-` clears legacy `add_telegraph = false`.
        handler
            .handle_edit(
                bot.clone(),
                ChatId(-100),
                None,
                format!("#{} r>4.8 p>=- cat=- multi=-", eh_sub.id),
            )
            .await
            .unwrap();
        let (rebound_eh, new_eh_task) = repo
            .get_subscription_with_task(-100, eh_sub.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rebound_eh.id, eh_sub.id);
        assert_eq!(rebound_eh.latest_data, eh_progress);
        assert_eq!(new_eh_task.value, "eh:female:elf|f=rgt4.8P100");
        assert!(!rebound_eh.delivery.add_telegraph);
        assert_eq!(rebound_eh.delivery.multi, None);
        assert!(repo
            .get_task_by_type_value(TaskType::Ehentai, "eh:female:elf|c=2|f=r4.5p20")
            .await
            .unwrap()
            .is_none());

        // 5. Rebinding EH onto an already-subscribed task (`eh:female:elf`) returns friendly error
        //    and leaves the subscription untouched.
        handler
            .handle_edit(bot, ChatId(-100), None, format!("#{} r=- p=-", eh_sub.id))
            .await
            .unwrap();
        let (after_collision, after_collision_task) = repo
            .get_subscription_with_task(-100, eh_sub.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after_collision_task.value, "eh:female:elf|f=rgt4.8P100");
        assert_eq!(after_collision.latest_data, eh_progress);
        let collision_reply = last_sent_payload(&server).await;
        assert_eq!(collision_reply["parse_mode"].as_str(), Some("HTML"));
        assert!(collision_reply["text"].as_str().unwrap().contains("重复"));
    }

    #[tokio::test]
    async fn queue_displays_eh_and_collection_jobs_together_in_html() {
        let repo = Arc::new(tests_helpers::setup_test_db().await.unwrap());
        repo.upsert_chat(-100, "private".into(), None, true, Default::default())
            .await
            .unwrap();

        let variant = EhGalleryVariant::archive("1280x");
        repo.enqueue_eh_download(
            -100,
            88_001,
            "aaaaaaaaaa",
            "Test <Gallery> & More",
            false,
            crate::db::repo::eh_download_queue::SOURCE_DIRECT,
            &variant,
            None,
            true,
            None,
        )
        .await
        .unwrap();

        let source_json =
            serde_json::to_string(&CollectionSource::Pixiv(PixivGallery::Author(123456))).unwrap();
        repo.enqueue_collection_job_with_outputs(
            -100,
            1,
            source_json,
            &[MultiDelivery::Zip, MultiDelivery::Telegraph],
        )
        .await
        .unwrap();

        let eh_client = Arc::new(
            eh_client::EhClient::new(
                "https://e-hentai.org",
                "https://api.e-hentai.org/api.php",
                eh_client::EhCookies::default(),
            )
            .unwrap(),
        );
        let (server, bot, handler) = make_test_handler_with(
            Arc::clone(&repo),
            Arc::new(BooruSiteRegistry::default()),
            Some(eh_client),
        )
        .await;

        handler
            .handle_queue(bot.clone(), ChatId(-100))
            .await
            .unwrap();
        let payload = last_sent_payload(&server).await;
        assert_eq!(payload["parse_mode"].as_str(), Some("HTML"));
        let text = payload["text"].as_str().unwrap();
        assert!(text.contains("E-Hentai 下载队列"));
        assert!(text.contains("GID 88001"));
        assert!(text.contains("Test &lt;Gallery&gt; &amp; More"));
        assert!(text.contains("集合导出队列"));

        // `/esub` rejects legacy `telegraph=on` and typo options instead of storing them as queries,
        // while preserving native `-namespace:tag` syntax.
        for bad in ["female:elf telegraph=on", "female:elf mult=zip"] {
            handler
                .handle_esub(bot.clone(), ChatId(-100), None, bad.to_string())
                .await
                .unwrap();
        }
        assert!(repo
            .list_subscriptions_by_chat(-100)
            .await
            .unwrap()
            .is_empty());

        handler
            .handle_esub(
                bot,
                ChatId(-100),
                None,
                "female:elf -male:yaoi r=4.5".to_string(),
            )
            .await
            .unwrap();
        let subs = repo.list_subscriptions_by_chat(-100).await.unwrap();
        assert_eq!(subs.len(), 1);
        assert_eq!(subs[0].1.value, "eh:female:elf -male:yaoi|f=r4.5");
    }
}
