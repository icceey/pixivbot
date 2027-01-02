use super::*;
use crate::cache::FileCacheManager;
use crate::config::{ImageSize, MultiDelivery, PixivConfig, SingleDelivery};
use crate::db::entities::telegraph_rewrites;
use crate::db::types::{
    AuthorState, DeliveryPreference, PendingIllust, PixivTagFilter, SubscriptionFilter,
    SubscriptionState, TagFilter,
};
use crate::pixiv::downloader::Downloader;
use media_publish::{
    ImageUploadInput, ImageUploader, IpfS3PreviewRewriteConfig, TelegraphClient,
    TelegraphImageUrlPair, TelegraphPublisher, TelegraphRewriteData,
};
use migration::MigratorTrait;
use sea_orm::{ConnectionTrait, Database, EntityTrait};
use std::future::Future;
use std::io::Read;
use teloxide::adaptors::throttle::Limits;
use teloxide::requests::RequesterExt;
use teloxide::Bot;
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn illustration(id: u64, host: &str, pages: usize) -> Illust {
    let image = |page| {
        serde_json::json!({
            "square_medium": format!("{host}/image/{page}.jpg"),
            "medium": format!("{host}/image/{page}.jpg"),
            "large": format!("{host}/image/{page}.jpg")
        })
    };
    serde_json::from_value(serde_json::json!({
        "id": id, "title": "fixture", "type": "illust", "image_urls": image(0),
        "caption": "", "restrict": 0, "user": {"id": 1, "name": "artist", "account": "fixture"},
        "tags": [{"name": "test"}], "create_date": Utc::now().to_rfc3339(),
        "page_count": pages, "width": 100, "height": 100, "sanity_level": 2, "x_restrict": 0,
        "meta_single_page": {}, "meta_pages": (0..pages).map(|i| serde_json::json!({"image_urls": image(i)})).collect::<Vec<_>>(),
        "total_view": 2000, "total_bookmarks": 300, "is_bookmarked": false, "visible": true
    })).unwrap()
}

async fn open_repo(url: &str) -> Repo {
    let db = Database::connect(url).await.unwrap();
    db.execute_unprepared("PRAGMA foreign_keys=ON")
        .await
        .unwrap();
    migration::Migrator::up(&db, None).await.unwrap();
    Repo::new(db)
}

async fn subscribe(repo: &Repo) -> (tasks::Model, subscriptions::Model, chats::Model) {
    let chat = repo
        .upsert_chat(42, "private".to_string(), None, true, Default::default())
        .await
        .unwrap();
    let task = repo
        .get_or_create_task(TaskType::PixivTag, "test".to_string(), None)
        .await
        .unwrap();
    let sub = repo
        .upsert_subscription(
            42,
            task.id,
            TagFilter::default(),
            Some(SubscriptionFilter::PixivTag(PixivTagFilter {
                min_views: None,
                min_bookmarks: Some(300),
                min_bookmark_rate: None,
                min_bookmark_rate_strict: false,
                max_pages: None,
            })),
            DeliveryPreference::default(),
        )
        .await
        .unwrap();
    (task, sub, chat)
}

#[tokio::test]
async fn page_checkpoint_and_candidates_commit_together_and_resume_after_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!(
        "sqlite://{}/state.db?mode=rwc",
        dir.path().to_string_lossy().replace('\\', "/")
    );
    let repo = open_repo(&url).await;
    let (task, _, _) = subscribe(&repo).await;
    let today = NaiveDate::from_ymd_opt(2026, 10, 24).unwrap();
    let oldest = today - Days::new(7);
    let boundary = (oldest + Days::new(1))
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_local_timezone(SEARCH_TIMEZONE)
        .unwrap()
        .timestamp();
    let scan = repo.pixiv_tag_scan(task.id, oldest, 7).await.unwrap();
    let illusts = vec![
        (illustration(1, "https://example.test", 1), boundary - 60),
        (illustration(2, "https://example.test", 1), boundary - 1),
    ];
    // Finishing a day before `end_date` advances to the next JST day at offset 0.
    let checkpoint = advance_scan(&scan, &illusts, None, today).unwrap();
    assert_eq!(
        (checkpoint.cursor_date, checkpoint.cursor_offset),
        (oldest + Days::new(1), 0)
    );
    repo.db()
        .execute_unprepared(
            "CREATE TRIGGER fail_page BEFORE INSERT ON pixiv_tag_candidates
        WHEN NEW.illust_id=2 BEGIN SELECT RAISE(ABORT, 'injected write failure'); END;",
        )
        .await
        .unwrap();
    assert!(repo
        .save_pixiv_tag_page(task.id, &illusts, &checkpoint)
        .await
        .is_err());
    assert!(repo.pixiv_tag_candidates(task.id).await.unwrap().is_empty());
    let rolled_back = repo.pixiv_tag_scan(task.id, oldest, 7).await.unwrap();
    assert_eq!(
        (rolled_back.cursor_offset, rolled_back.cursor_time),
        (0, None)
    );
    repo.db()
        .execute_unprepared("DROP TRIGGER fail_page")
        .await
        .unwrap();
    repo.save_pixiv_tag_page(task.id, &illusts, &checkpoint)
        .await
        .unwrap();
    repo.db().clone().close().await.unwrap();
    let repo = open_repo(&url).await;
    let resumed = repo.pixiv_tag_scan(task.id, oldest, 7).await.unwrap();
    assert_eq!(
        (
            resumed.cursor_date,
            resumed.cursor_offset,
            resumed.cursor_time
        ),
        (checkpoint.cursor_date, 0, Some(boundary))
    );
    assert_eq!(repo.pixiv_tag_candidates(task.id).await.unwrap().len(), 2);
    repo.db().clone().close().await.unwrap();
}

#[tokio::test]
async fn filtered_deliveries_can_qualify_again_after_candidate_refresh() {
    let repo = Arc::new(open_repo("sqlite::memory:").await);
    let (task, sub, chat) = subscribe(&repo).await;
    let cache = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let engine = PixivTagEngine::new(
        repo.clone(),
        PixivClient::new("unused".to_string()).unwrap(),
        Notifier::new(
            Bot::new("fake_token")
                .set_api_url(url::Url::parse(&server.uri()).unwrap())
                .throttle(Limits::default()),
            Arc::new(Downloader::new(
                reqwest::Client::new(),
                FileCacheManager::new(cache.path(), 7),
            )),
        ),
        30,
        3,
        &PixivConfig::default(),
        None,
        None,
    );
    let mut illust = illustration(10, &server.uri(), 1);
    let now = Utc::now();
    let published_at = DateTime::parse_from_rfc3339(&illust.create_date)
        .unwrap()
        .timestamp();
    let oldest = now.with_timezone(&SEARCH_TIMEZONE).date_naive() - Days::new(7);
    let mut scan = repo.pixiv_tag_scan(task.id, oldest, 7).await.unwrap();
    scan.complete = true;
    repo.save_pixiv_tag_page(task.id, &[(illust.clone(), published_at)], &scan)
        .await
        .unwrap();
    engine.execute_task(&task, &mut scan, now).await.unwrap();
    let delivery = repo
        .pixiv_tag_deliveries_due(sub.id, now.timestamp())
        .await
        .unwrap()
        .pop()
        .unwrap();
    let updated_sub = repo
        .upsert_subscription(
            chat.id,
            task.id,
            TagFilter::default(),
            Some(SubscriptionFilter::PixivTag(PixivTagFilter {
                min_views: Some(3000),
                min_bookmarks: None,
                min_bookmark_rate: Some(0.15),
                min_bookmark_rate_strict: false,
                max_pages: None,
            })),
            DeliveryPreference::default(),
        )
        .await
        .unwrap();
    engine
        .send_delivery(&updated_sub, &chat, delivery)
        .await
        .unwrap();
    assert!(repo
        .pixiv_tag_deliveries_due(sub.id, now.timestamp())
        .await
        .unwrap()
        .is_empty());

    illust.total_view = 4000;
    illust.total_bookmarks = 700;
    repo.save_pixiv_tag_page(task.id, &[(illust, published_at)], &scan)
        .await
        .unwrap();
    engine.execute_task(&task, &mut scan, now).await.unwrap();
    let deliveries = repo
        .pixiv_tag_deliveries_due(sub.id, now.timestamp())
        .await
        .unwrap();
    assert_eq!(deliveries.len(), 1);
}

#[tokio::test]
async fn scan_timing_catches_up_with_the_advancing_window() {
    let repo = Arc::new(open_repo("sqlite::memory:").await);
    let (task, _, _) = subscribe(&repo).await;
    let cache = tempfile::tempdir().unwrap();
    let notifier = Notifier::new(
        Bot::new("fake_token").throttle(Limits::default()),
        Arc::new(Downloader::new(
            reqwest::Client::new(),
            FileCacheManager::new(cache.path(), 7),
        )),
    );
    let engine = PixivTagEngine::new(
        repo.clone(),
        PixivClient::new("unused".to_string()).unwrap(),
        notifier,
        30,
        3,
        &PixivConfig {
            tag_window_days: 1,
            tag_scan_target_hours: 24,
            ..Default::default()
        },
        None,
        None,
    );
    let mut now = DateTime::parse_from_rfc3339("2026-10-24T12:00:00+09:00")
        .unwrap()
        .with_timezone(&Utc);
    let oldest = NaiveDate::from_ymd_opt(2026, 10, 23).unwrap();
    let today = now.with_timezone(&SEARCH_TIMEZONE).date_naive();
    let midnight = oldest
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_local_timezone(SEARCH_TIMEZONE)
        .unwrap()
        .timestamp();
    let initial = repo.pixiv_tag_scan(task.id, oldest, 1).await.unwrap();
    let mut scan = initial.clone();
    let illust = illustration(1, "https://example.test", 1);
    for offset in 1..=3 {
        scan = advance_scan(
            &scan,
            &[(illust.clone(), midnight + offset * 1200)],
            Some(offset as u32),
            today,
        )
        .unwrap();
    }
    // Three pages before the rolling window must not cause an hours-long pause.
    assert_eq!(
        engine.scan_interval(&initial, &scan, now),
        chrono::Duration::minutes(5)
    );
    let previous = scan.clone();
    scan = advance_scan(
        &scan,
        &[(illust.clone(), midnight + 15 * 3600 + 1800)],
        Some(4),
        today,
    )
    .unwrap();
    // Only the 3.5 hours after the window starts count, not the earlier results.
    assert_eq!(
        engine.scan_interval(&previous, &scan, now),
        chrono::Duration::minutes(105)
    );
    now += engine.scan_interval(&previous, &scan, now);
    // Each batch covers one publication hour within the active day; new works arrive during every wait.
    for _ in 0..48 {
        let previous = scan.clone();
        let next_day = scan.cursor_date + Days::new(1);
        let day_end = jst_day_start_timestamp(next_day).unwrap();
        let end_limit = (day_end - 1).min(now.timestamp());
        let end = (scan.cursor_time.unwrap() + 3600).min(end_limit);
        let has_more_in_day = end < end_limit;
        scan = advance_scan(
            &scan,
            &[(illust.clone(), end)],
            has_more_in_day.then_some(scan.cursor_offset as u32 + 1),
            now.with_timezone(&SEARCH_TIMEZONE).date_naive(),
        )
        .unwrap();
        if scan.complete {
            break;
        }
        now += engine.scan_interval(&previous, &scan, now);
    }
    assert!(scan.complete);
}

#[test]
fn out_of_order_and_out_of_day_observations_advance_without_stalling_or_skewing_cursor() {
    let day1 = NaiveDate::from_ymd_opt(2026, 12, 7).unwrap();
    let day2 = NaiveDate::from_ymd_opt(2026, 12, 8).unwrap();
    let day3 = NaiveDate::from_ymd_opt(2026, 12, 9).unwrap();
    let day1_start = jst_day_start_timestamp(day1).unwrap();
    let day2_start = jst_day_start_timestamp(day2).unwrap();
    let day3_start = jst_day_start_timestamp(day3).unwrap();
    let illust = illustration(1, "https://example.test", 1);

    let initial = TagScan {
        cursor_date: day1,
        cursor_offset: 0,
        cursor_time: None,
        complete: false,
    };

    // Local timestamp inversion plus out-of-day outliers must not stall or skew cursor_time.
    let page1 = advance_scan(
        &initial,
        &[
            (illust.clone(), day1_start - 3600),
            (illust.clone(), day1_start + 7200),
            (illust.clone(), day1_start + 7140),
            (illust.clone(), day3_start + 3600),
        ],
        Some(30),
        day3,
    )
    .unwrap();
    assert_eq!(page1.cursor_date, day1);
    assert_eq!(page1.cursor_offset, 30);
    assert_eq!(page1.cursor_time, Some(day1_start + 7200));
    assert!(!page1.complete);

    // Earlier timestamps on a later page must not move cursor_time backward.
    let page2 = advance_scan(
        &page1,
        &[(illust.clone(), day1_start + 7000)],
        Some(60),
        day3,
    )
    .unwrap();
    assert_eq!(page2.cursor_date, day1);
    assert_eq!(page2.cursor_offset, 60);
    assert_eq!(page2.cursor_time, Some(day1_start + 7200));
    assert!(!page2.complete);

    // Exhausting day1 advances to day2 at offset 0 with cursor_time at day2 midnight.
    let day1_done =
        advance_scan(&page2, &[(illust.clone(), day1_start + 7500)], None, day3).unwrap();
    assert_eq!(day1_done.cursor_date, day2);
    assert_eq!(day1_done.cursor_offset, 0);
    assert_eq!(day1_done.cursor_time, Some(day2_start));
    assert!(!day1_done.complete);

    // An empty intermediate day still advances cleanly to the next day.
    let empty_day2 = advance_scan(&day1_done, &[], None, day3).unwrap();
    assert_eq!(empty_day2.cursor_date, day3);
    assert_eq!(empty_day2.cursor_offset, 0);
    assert_eq!(empty_day2.cursor_time, Some(day3_start));
    assert!(!empty_day2.complete);

    // Finishing the final day completes the sweep.
    let done = advance_scan(&empty_day2, &[(illust, day3_start + 600)], None, day3).unwrap();
    assert!(done.complete);
    assert_eq!(done.cursor_time, Some(day3_start + 600));
}

#[tokio::test]
async fn failed_download_and_interrupted_send_resume_after_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!(
        "sqlite://{}/delivery.db?mode=rwc",
        dir.path().to_string_lossy().replace('\\', "/")
    );
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path_regex("/image/.*"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"mock image".to_vec()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/image/4.jpg"))
        .respond_with(ResponseTemplate::new(503))
        .with_priority(1)
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/botfake_token/SendChatAction"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"ok": true, "result": true})),
        )
        .mount(&server)
        .await;
    let message = |id| serde_json::json!({"message_id": id, "date": 1700000000, "chat": {"id": 42, "type": "private"}});
    Mock::given(path("/botfake_token/SendMediaGroup"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true, "result": (100..110).map(message).collect::<Vec<_>>()
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/botfake_token/SendPhoto"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"ok": true, "result": message(110)})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let second_batch_arrived = Arc::new(tokio::sync::Notify::new());
    let arrived = second_batch_arrived.clone();
    Mock::given(path("/botfake_token/SendPhoto"))
        .respond_with(move |_: &wiremock::Request| {
            arrived.notify_one();
            ResponseTemplate::new(400)
                .set_body_json(serde_json::json!({"ok": false, "error_code": 400, "description": "interrupted batch"}))
                .set_delay(std::time::Duration::from_secs(3600))
        }).with_priority(1).up_to_n_times(1).expect(1).mount(&server).await;
    let notifier = Notifier::new(
        Bot::new("fake_token")
            .set_api_url(url::Url::parse(&server.uri()).unwrap())
            .throttle(Limits::default()),
        Arc::new(Downloader::new(
            reqwest::Client::new(),
            FileCacheManager::new(dir.path().join("cache"), 7),
        )),
    );
    let pixiv = PixivClient::new("unused".to_string()).unwrap();
    let config = PixivConfig::default();
    let repo = Arc::new(open_repo(&url).await);
    let (task, sub, chat) = subscribe(&repo).await;
    let next_search = Local::now() + chrono::Duration::hours(12);
    repo.update_task_after_poll(task.id, next_search)
        .await
        .unwrap();
    let engine = PixivTagEngine::new(
        repo.clone(),
        pixiv.clone(),
        notifier.clone(),
        30,
        3,
        &config,
        None,
        None,
    );
    let now = Utc::now().timestamp();
    let illust = illustration(10, &server.uri(), 11);
    repo.enqueue_pixiv_tag_delivery(sub.id, &illust, now)
        .await
        .unwrap();
    engine.tick(None).await.unwrap();
    // A failed middle download must not shift the acknowledged page indices.
    assert!(!server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .any(|request| {
            matches!(
                request.url.path(),
                "/botfake_token/SendMediaGroup" | "/botfake_token/SendPhoto"
            )
        }));
    assert!(repo
        .pixiv_tag_deliveries_due(sub.id, now)
        .await
        .unwrap()
        .is_empty());
    let retry = repo
        .pixiv_tag_deliveries_due(sub.id, now + 3600)
        .await
        .unwrap()
        .pop()
        .unwrap();
    repo.save_pixiv_tag_delivery(&retry, false, now)
        .await
        .unwrap();
    {
        let send = engine.send_delivery(&sub, &chat, retry);
        tokio::pin!(send);
        // Interrupt after the next request arrives, while its response is pending.
        tokio::select! {
            biased;
            _ = second_batch_arrived.notified() => {}
            result = &mut send => panic!("sender completed before interruption: {result:?}"),
        }
    }
    assert_eq!(
        repo.pixiv_push_progress(chat.id, illust.id)
            .await
            .unwrap()
            .sent_pages,
        (0..10).collect::<Vec<_>>()
    );
    assert!(repo
        .get_message_with_subscription(chat.id, 100)
        .await
        .unwrap()
        .is_some());
    drop(engine);
    repo.db().clone().close().await.unwrap();
    drop(repo);
    let repo = Arc::new(open_repo(&url).await);
    let engine = PixivTagEngine::new(repo.clone(), pixiv, notifier, 30, 3, &config, None, None);
    engine.tick(None).await.unwrap();
    assert!(
        repo.pixiv_push_progress(chat.id, illust.id)
            .await
            .unwrap()
            .done
    );
    assert!(repo
        .get_message_with_subscription(chat.id, 110)
        .await
        .unwrap()
        .is_some());
    assert_eq!(
        repo.get_task_by_type_value(TaskType::PixivTag, &task.value)
            .await
            .unwrap()
            .unwrap()
            .next_poll_at,
        next_search.naive_local()
    );
    server.verify().await;
    repo.db().clone().close().await.unwrap();
}

#[tokio::test]
async fn existing_author_history_preserves_partial_work_and_excludes_rankings() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.execute_unprepared("PRAGMA foreign_keys=ON")
        .await
        .unwrap();
    // Enable shared history over existing author subscriptions and pending work.
    let released_migrations = u32::try_from(
        migration::Migrator::migrations()
            .iter()
            .position(|migration| migration.name() == "m20261023_000000_pixiv_tag_ranking")
            .unwrap(),
    )
    .unwrap();
    migration::Migrator::up(&db, Some(released_migrations))
        .await
        .unwrap();
    let repo = Repo::new(db);
    repo.upsert_chat(42, "private".to_string(), None, true, Default::default())
        .await
        .unwrap();
    let author_task = repo
        .get_or_create_task(TaskType::Author, "1".to_string(), None)
        .await
        .unwrap();
    let author_sub_id: i32 = repo
        .db()
        .query_one(sea_orm::Statement::from_sql_and_values(
            sea_orm::DbBackend::Sqlite,
            "INSERT INTO subscriptions (chat_id, task_id, filter_tags, latest_data) \
             VALUES (?, ?, '{}', ?) RETURNING id",
            [
                42_i64.into(),
                author_task.id.into(),
                r#"{"type":"Author","state":{"latest_illust_id":9,"pending_illust":{"illust_id":10,"sent_pages":[0],"total_pages":2,"retry_count":1}}}"#
                    .into(),
            ],
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "id")
        .unwrap();
    repo.save_message(42, 200, author_sub_id, Some(10))
        .await
        .unwrap();
    repo.save_message(42, 201, author_sub_id, Some(9))
        .await
        .unwrap();
    let ranking_task = repo
        .get_or_create_task(TaskType::Ranking, "day".to_string(), None)
        .await
        .unwrap();
    let ranking_sub_id: i32 = repo
        .db()
        .query_one(sea_orm::Statement::from_sql_and_values(
            sea_orm::DbBackend::Sqlite,
            "INSERT INTO subscriptions (chat_id, task_id, filter_tags) VALUES (?, ?, '{}') RETURNING id",
            [42_i64.into(), ranking_task.id.into()],
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "id")
        .unwrap();
    repo.save_message(42, 202, ranking_sub_id, Some(20))
        .await
        .unwrap();

    migration::Migrator::up(repo.db(), None).await.unwrap();
    let pending = repo.pixiv_push_progress(42, 10).await.unwrap();
    assert!(!pending.done);
    assert_eq!(pending.sent_pages, vec![0]);
    assert!(repo.pixiv_push_progress(42, 9).await.unwrap().done);
    assert!(!repo.pixiv_push_progress(42, 20).await.unwrap().done);
}

#[tokio::test]
async fn acknowledged_pages_and_message_mapping_roll_back_together() {
    let repo = open_repo("sqlite::memory:").await;
    let (_, sub, chat) = subscribe(&repo).await;
    let _guard = repo.lock_pixiv_push(chat.id).await;
    repo.db()
        .execute_unprepared(
            "CREATE TRIGGER fail_message BEFORE INSERT ON messages
         BEGIN SELECT RAISE(ABORT, 'injected message write failure'); END;",
        )
        .await
        .unwrap();
    assert!(repo
        .save_pixiv_push_progress(
            chat.id,
            10,
            Utc::now().timestamp(),
            &[0],
            true,
            Some((sub.id, 100))
        )
        .await
        .is_err());
    assert!(!repo.pixiv_push_progress(chat.id, 10).await.unwrap().done);
    assert!(repo
        .get_message_with_subscription(chat.id, 100)
        .await
        .unwrap()
        .is_none());
    repo.db()
        .execute_unprepared("DROP TRIGGER fail_message")
        .await
        .unwrap();
    repo.save_pixiv_push_progress(
        chat.id,
        10,
        Utc::now().timestamp(),
        &[0],
        true,
        Some((sub.id, 100)),
    )
    .await
    .unwrap();
    assert!(repo.pixiv_push_progress(chat.id, 10).await.unwrap().done);
    assert!(repo
        .get_message_with_subscription(chat.id, 100)
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn expired_history_waits_for_pending_deliveries_and_author_checkpoints() {
    let repo = Arc::new(open_repo("sqlite::memory:").await);
    let (_, sub, chat) = subscribe(&repo).await;
    let other_task = repo
        .get_or_create_task(TaskType::PixivTag, "other".to_string(), None)
        .await
        .unwrap();
    let other_sub = repo
        .upsert_subscription(
            chat.id,
            other_task.id,
            TagFilter::default(),
            None,
            DeliveryPreference::default(),
        )
        .await
        .unwrap();
    let author = repo
        .get_or_create_task(TaskType::Author, "0001".to_string(), None)
        .await
        .unwrap();
    let author_sub = repo
        .upsert_subscription(
            chat.id,
            author.id,
            TagFilter::default(),
            None,
            DeliveryPreference::default(),
        )
        .await
        .unwrap();
    let now = Utc::now().timestamp();
    let published_at = now - 8 * 86400;
    let mut illust = illustration(10, "https://example.test", 2);
    illust.create_date = DateTime::from_timestamp(published_at, 0)
        .unwrap()
        .to_rfc3339();
    for id in [sub.id, other_sub.id] {
        repo.enqueue_pixiv_tag_delivery(id, &illust, now)
            .await
            .unwrap();
    }
    repo.save_pixiv_push_progress(chat.id, 10, published_at, &[], true, Some((sub.id, 100)))
        .await
        .unwrap();
    let mut partial = illust.clone();
    partial.id = 11;
    partial.user.id = 2;
    repo.enqueue_pixiv_tag_delivery(other_sub.id, &partial, now)
        .await
        .unwrap();
    repo.begin_pixiv_push(chat.id, &partial).await.unwrap();
    repo.save_pixiv_push_progress(chat.id, 11, published_at, &[0], false, None)
        .await
        .unwrap();
    let mut author_state = AuthorState {
        latest_illust_id: 9,
        pending_illust: Some(PendingIllust {
            illust_id: 10,
            retry_count: 1,
        }),
    };
    let first = repo
        .pixiv_tag_deliveries_due(sub.id, now)
        .await
        .unwrap()
        .remove(0);
    repo.save_pixiv_tag_delivery(&first, true, now)
        .await
        .unwrap();

    repo.prune_pixiv_push_history(now - 7 * 86400)
        .await
        .unwrap();
    assert!(repo.pixiv_push_progress(chat.id, 10).await.unwrap().done);
    repo.update_subscription_latest_data(
        author_sub.id,
        Some(SubscriptionState::Author(author_state.clone())),
    )
    .await
    .unwrap();
    let pending = repo
        .pixiv_tag_deliveries_due(other_sub.id, now)
        .await
        .unwrap()
        .remove(0);
    repo.save_pixiv_tag_delivery(&pending, true, now)
        .await
        .unwrap();
    repo.prune_pixiv_push_history(now - 7 * 86400)
        .await
        .unwrap();
    assert!(repo.pixiv_push_progress(chat.id, 10).await.unwrap().done);

    author_state.pending_illust = None;
    repo.update_subscription_latest_data(
        author_sub.id,
        Some(SubscriptionState::Author(author_state.clone())),
    )
    .await
    .unwrap();
    repo.prune_pixiv_push_history(now - 7 * 86400)
        .await
        .unwrap();
    assert!(repo.pixiv_push_progress(chat.id, 10).await.unwrap().done);
    let cache = tempfile::tempdir().unwrap();
    let notifier = Notifier::new(
        Bot::new("fake_token").throttle(Limits::default()),
        Arc::new(Downloader::new(
            reqwest::Client::new(),
            FileCacheManager::new(cache.path(), 7),
        )),
    );
    let pixiv = PixivClient::new("unused".to_string()).unwrap();
    let delivery_ctx = PixivDeliveryContext {
        default_image_size: ImageSize::Large,
        default_single: &[SingleDelivery::Photo],
        default_multi: &[MultiDelivery::Album],
        telegraph: None,
        rewrite_config: None,
    };
    assert!(matches!(
        process_illust_push(
            &repo,
            &notifier,
            &pixiv,
            &chat,
            &illust,
            &author_sub,
            &delivery_ctx,
        )
        .await
        .unwrap(),
        PushResult::Success { .. }
    ));
    repo.db()
        .execute_unprepared(
            "CREATE TRIGGER fail_author_progress BEFORE UPDATE OF latest_data ON subscriptions
         BEGIN SELECT RAISE(ABORT, 'injected cursor failure'); END;",
        )
        .await
        .unwrap();
    author_state.latest_illust_id = 10;
    assert!(repo
        .update_subscription_latest_data(
            author_sub.id,
            Some(SubscriptionState::Author(author_state.clone())),
        )
        .await
        .is_err());
    repo.prune_pixiv_push_history(now - 7 * 86400)
        .await
        .unwrap();
    assert!(repo.pixiv_push_progress(chat.id, 10).await.unwrap().done);
    repo.db()
        .execute_unprepared("DROP TRIGGER fail_author_progress")
        .await
        .unwrap();
    repo.update_subscription_latest_data(
        author_sub.id,
        Some(SubscriptionState::Author(author_state)),
    )
    .await
    .unwrap();
    repo.prune_pixiv_push_history(now - 7 * 86400)
        .await
        .unwrap();
    assert!(!repo.pixiv_push_progress(chat.id, 10).await.unwrap().done);
    assert_eq!(
        repo.pixiv_push_progress(chat.id, 11)
            .await
            .unwrap()
            .sent_pages,
        vec![0]
    );
    repo.delete_subscription(chat.id, other_sub.id)
        .await
        .unwrap();
    repo.prune_pixiv_push_history(now - 7 * 86400)
        .await
        .unwrap();
    assert!(repo
        .pixiv_push_progress(chat.id, 11)
        .await
        .unwrap()
        .sent_pages
        .is_empty());
    let remaining = repo
        .db()
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DbBackend::Sqlite,
            "SELECT count(*) AS n FROM pixiv_tag_deliveries",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get::<i64>("", "n")
        .unwrap();
    assert_eq!(remaining, 0);
}

#[tokio::test]
async fn concurrent_author_and_tag_pushes_send_once() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path_regex("/image/.*"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"mock image".to_vec()))
        .mount(&server)
        .await;
    Mock::given(path("/botfake_token/SendChatAction"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"ok": true, "result": true})),
        )
        .mount(&server)
        .await;
    Mock::given(path("/botfake_token/SendPhoto"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true, "result": {"message_id": 100, "date": 1700000000,
            "chat": {"id": 42, "type": "private"}}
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
    let pixiv = PixivClient::new("unused".to_string()).unwrap();
    let repo = Arc::new(open_repo("sqlite::memory:").await);
    let (_, sub, chat) = subscribe(&repo).await;
    let author = repo
        .get_or_create_task(TaskType::Author, "1".to_string(), None)
        .await
        .unwrap();
    let author_sub = repo
        .upsert_subscription(
            chat.id,
            author.id,
            TagFilter::default(),
            None,
            DeliveryPreference::default(),
        )
        .await
        .unwrap();
    let illust = illustration(10, &server.uri(), 1);

    let delivery_ctx = PixivDeliveryContext {
        default_image_size: ImageSize::Large,
        default_single: &[SingleDelivery::Photo],
        default_multi: &[MultiDelivery::Album],
        telegraph: None,
        rewrite_config: None,
    };
    // Queue both senders behind the same chat lock before releasing either.
    let guard = repo.lock_pixiv_push(chat.id).await;
    let author_send = process_illust_push(
        &repo,
        &notifier,
        &pixiv,
        &chat,
        &illust,
        &author_sub,
        &delivery_ctx,
    );
    let tag_send = process_illust_push(
        &repo,
        &notifier,
        &pixiv,
        &chat,
        &illust,
        &sub,
        &delivery_ctx,
    );
    tokio::pin!(author_send, tag_send);
    std::future::poll_fn(|cx| {
        assert!(author_send.as_mut().poll(cx).is_pending());
        assert!(tag_send.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    drop(guard);
    let (author_result, tag_result) = tokio::join!(&mut author_send, &mut tag_send);
    assert!(matches!(author_result.unwrap(), PushResult::Success { .. }));
    assert!(matches!(tag_result.unwrap(), PushResult::Success { .. }));
    server.verify().await;
}

struct StubPairUploader {
    preview_gateway: String,
    public_gateway: String,
}

#[async_trait::async_trait]
impl ImageUploader for StubPairUploader {
    async fn upload_images(
        &self,
        images: &[ImageUploadInput<'_>],
    ) -> media_publish::Result<Vec<String>> {
        Ok(images
            .iter()
            .enumerate()
            .map(|(i, _)| format!("{}/QmPage{i}", self.public_gateway))
            .collect())
    }

    async fn upload_images_with_url_pairs(
        &self,
        images: &[ImageUploadInput<'_>],
    ) -> media_publish::Result<Vec<TelegraphImageUrlPair>> {
        Ok(images
            .iter()
            .enumerate()
            .map(|(i, _)| TelegraphImageUrlPair {
                preview_url: format!("{}/QmPage{i}", self.preview_gateway),
                public_url: format!("{}/QmPage{i}", self.public_gateway),
                cid: Some(format!("QmPage{i}")),
            })
            .collect())
    }
}

fn multi_page_illustration_with_originals(
    id: u64,
    title: &str,
    host: &str,
    pages: usize,
) -> Illust {
    let image = |page| {
        serde_json::json!({
            "square_medium": format!("{host}/sq/{page}.jpg"),
            "medium": format!("{host}/med/{page}.jpg"),
            "large": format!("{host}/large/{page}.jpg"),
            "original": format!("{host}/orig/{page}.png")
        })
    };
    serde_json::from_value(serde_json::json!({
        "id": id,
        "title": title,
        "type": "illust",
        "image_urls": image(0),
        "caption": "",
        "restrict": 0,
        "user": {"id": 1, "name": "artist", "account": "fixture"},
        "tags": [{"name": "test"}],
        "create_date": Utc::now().to_rfc3339(),
        "page_count": pages,
        "width": 100,
        "height": 100,
        "sanity_level": 2,
        "x_restrict": 0,
        "meta_single_page": {},
        "meta_pages": (0..pages)
            .map(|i| serde_json::json!({"image_urls": image(i)}))
            .collect::<Vec<_>>(),
        "total_view": 2000,
        "total_bookmarks": 300,
        "is_bookmarked": false,
        "visible": true
    }))
    .unwrap()
}

fn extract_multipart_part<'a>(req: &'a wiremock::Request, field_name: &str) -> Option<&'a [u8]> {
    let content_type = req.headers.get("content-type")?.to_str().ok()?;
    let boundary = content_type.split("boundary=").nth(1)?.trim();
    let delimiter = format!("--{boundary}").into_bytes();
    let body = req.body.as_slice();
    let marker = format!("name=\"{field_name}\"").into_bytes();

    let mut pos = 0;
    while let Some(rel) = body[pos..]
        .windows(delimiter.len())
        .position(|w| w == delimiter.as_slice())
    {
        let part_start = pos + rel + delimiter.len();
        if body[part_start..].starts_with(b"--") {
            break;
        }
        let part_start = if body[part_start..].starts_with(b"\r\n") {
            part_start + 2
        } else {
            part_start
        };
        let next_delim = body[part_start..]
            .windows(delimiter.len())
            .position(|w| w == delimiter.as_slice())?;
        let part = &body[part_start..part_start + next_delim];
        let part = part.strip_suffix(b"\r\n").unwrap_or(part);
        if let Some(header_end) = part.windows(4).position(|w| w == b"\r\n\r\n") {
            let headers = &part[..header_end];
            if headers
                .windows(marker.len())
                .any(|w| w == marker.as_slice())
            {
                return Some(&part[header_end + 4..]);
            }
        }
        pos = part_start + next_delim;
    }
    None
}

fn extract_multipart_file<'a>(req: &'a wiremock::Request, field_name: &str) -> Option<&'a [u8]> {
    let value = extract_multipart_part(req, field_name)?;
    if let Some(attach_name) = value.strip_prefix(b"attach://") {
        let attach_name = std::str::from_utf8(attach_name).ok()?;
        return extract_multipart_part(req, attach_name);
    }
    Some(value)
}

#[tokio::test]
async fn multi_zip_and_telegraph_sends_both_and_enqueues_rewrite_only_after_send() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/orig/0.png"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"orig-bytes-0".to_vec()))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/orig/1.png"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"orig-bytes-1".to_vec()))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/createPage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {"url": "https://telegra.ph/Pixiv-Multi-01-02"}
        })))
        .expect(3)
        .mount(&server)
        .await;

    let msg_json = |id| {
        serde_json::json!({
            "ok": true,
            "result": {
                "message_id": id,
                "date": 1700000000,
                "chat": {"id": 42, "type": "private"}
            }
        })
    };
    Mock::given(path("/botfake_token/SendDocument"))
        .respond_with(ResponseTemplate::new(200).set_body_json(msg_json(201)))
        .with_priority(1)
        .up_to_n_times(2)
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(path("/botfake_token/SendDocument"))
        .respond_with(ResponseTemplate::new(413).set_body_json(serde_json::json!({
            "ok": false,
            "error_code": 413,
            "description": "Request Entity Too Large"
        })))
        .expect(1)
        .mount(&server)
        .await;
    // First SendMessage fails: rewrite must NOT be enqueued, and push marks done without replay.
    Mock::given(path("/botfake_token/SendMessage"))
        .respond_with(ResponseTemplate::new(500).set_body_json(serde_json::json!({
            "ok": false,
            "error_code": 500,
            "description": "temporary telegraph send failure"
        })))
        .with_priority(1)
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/botfake_token/SendMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(msg_json(202)))
        .expect(2)
        .mount(&server)
        .await;

    let repo = Arc::new(open_repo("sqlite::memory:").await);
    let (task, _, chat) = subscribe(&repo).await;
    let sub = repo
        .upsert_subscription(
            chat.id,
            task.id,
            TagFilter::default(),
            None,
            DeliveryPreference {
                multi: Some(vec![MultiDelivery::Zip, MultiDelivery::Telegraph]),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let notifier = Notifier::new(
        Bot::new("fake_token")
            .set_api_url(url::Url::parse(&server.uri()).unwrap())
            .throttle(Limits::default()),
        Arc::new(Downloader::new(
            reqwest::Client::new(),
            FileCacheManager::new(dir.path().join("cache"), 7),
        )),
    );
    let pixiv = PixivClient::new("unused".to_string()).unwrap();
    let publisher = TelegraphPublisher::new(
        Arc::new(TelegraphClient::new_with_urls(
            "tg_token".to_string(),
            format!("{}/unused-upload", server.uri()),
            server.uri(),
        )),
        Arc::new(StubPairUploader {
            preview_gateway: "https://preview.example/ipfs".to_string(),
            public_gateway: "https://ipfs.io/ipfs".to_string(),
        }),
    );
    let rewrite_config = IpfS3PreviewRewriteConfig {
        preview_gateway_url: "https://preview.example/ipfs".to_string(),
        public_gateway_url: "https://ipfs.io/ipfs".to_string(),
        delay_sec: 300,
    };
    let delivery_ctx = PixivDeliveryContext {
        default_image_size: ImageSize::Large,
        default_single: &[SingleDelivery::Photo],
        default_multi: &[MultiDelivery::Album],
        telegraph: Some(&publisher),
        rewrite_config: Some(&rewrite_config),
    };

    // Illust 77: ZIP succeeds, Telegraph SendMessage fails -> marks done (no duplicate ZIP/page on retry)
    // and enqueues 0 rewrites.
    let illust_77 = multi_page_illustration_with_originals(77, "My/Art:77", &server.uri(), 2);
    let first = process_illust_push(
        &repo,
        &notifier,
        &pixiv,
        &chat,
        &illust_77,
        &sub,
        &delivery_ctx,
    )
    .await
    .unwrap();
    assert!(matches!(first, PushResult::Success { illust_id: 77 }));
    assert!(repo.pixiv_push_progress(chat.id, 77).await.unwrap().done);
    assert!(repo
        .get_message_with_subscription(chat.id, 201)
        .await
        .unwrap()
        .is_some());
    assert!(telegraph_rewrites::Entity::find()
        .all(repo.db())
        .await
        .unwrap()
        .is_empty());
    // Re-running must be a no-op (no duplicate SendDocument or /createPage).
    let replay = process_illust_push(
        &repo,
        &notifier,
        &pixiv,
        &chat,
        &illust_77,
        &sub,
        &delivery_ctx,
    )
    .await
    .unwrap();
    assert!(matches!(replay, PushResult::Success { illust_id: 77 }));

    // Illust 78: both surfaces succeed -> done=true, silent Telegraph link, 1 rewrite row enqueued.
    let illust_78 = multi_page_illustration_with_originals(78, "My/Art:78", &server.uri(), 2);
    let before_send = Utc::now().timestamp();
    let second = process_illust_push(
        &repo,
        &notifier,
        &pixiv,
        &chat,
        &illust_78,
        &sub,
        &delivery_ctx,
    )
    .await
    .unwrap();
    assert!(matches!(second, PushResult::Success { illust_id: 78 }));
    assert!(repo.pixiv_push_progress(chat.id, 78).await.unwrap().done);

    let rewrites = telegraph_rewrites::Entity::find()
        .all(repo.db())
        .await
        .unwrap();
    assert_eq!(rewrites.len(), 1);
    assert!(rewrites[0].rewrite_after >= before_send + 300);
    let payload: TelegraphRewriteData = serde_json::from_str(&rewrites[0].payload_json).unwrap();
    assert_eq!(payload.preview_gateway_url, "https://preview.example/ipfs");
    assert_eq!(payload.public_gateway_url, "https://ipfs.io/ipfs");
    assert_eq!(payload.pages.len(), 1);

    // Illust 79: ZIP fails with 413 -> continues to deliver prepared Telegraph surface and enqueues rewrite.
    let illust_79 = multi_page_illustration_with_originals(79, "Big/Art:79", &server.uri(), 2);
    let third = process_illust_push(
        &repo,
        &notifier,
        &pixiv,
        &chat,
        &illust_79,
        &sub,
        &delivery_ctx,
    )
    .await
    .unwrap();
    assert!(matches!(third, PushResult::Success { illust_id: 79 }));
    assert!(repo.pixiv_push_progress(chat.id, 79).await.unwrap().done);
    assert!(repo
        .get_message_with_subscription(chat.id, 202)
        .await
        .unwrap()
        .is_some());
    assert_eq!(
        telegraph_rewrites::Entity::find()
            .all(repo.db())
            .await
            .unwrap()
            .len(),
        2
    );

    let requests = server.received_requests().await.unwrap();
    let telegram_paths: Vec<&str> = requests
        .iter()
        .map(|r| r.url.path())
        .filter(|p| p.starts_with("/botfake_token/"))
        .collect();
    assert_eq!(
        telegram_paths,
        vec![
            "/botfake_token/SendDocument",
            "/botfake_token/SendMessage",
            "/botfake_token/SendDocument",
            "/botfake_token/SendMessage",
            "/botfake_token/SendDocument",
            "/botfake_token/SendMessage",
        ]
    );

    // Inspect sent ZIP multipart payload and verify sanitized archive name + entry contents.
    let doc_req = requests
        .iter()
        .find(|r| r.url.path() == "/botfake_token/SendDocument")
        .unwrap();
    let body_lossy = String::from_utf8_lossy(&doc_req.body);
    assert!(body_lossy.contains("filename=\"My_Art_77_77.zip\""));
    let zip_bytes = extract_multipart_file(doc_req, "document").unwrap();
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes)).unwrap();
    assert_eq!(archive.len(), 2);
    for (idx, expected) in [(0, "orig-bytes-0"), (1, "orig-bytes-1")] {
        let mut entry = archive
            .by_name(&format!("My_Art_77_77_p{idx}.png"))
            .unwrap();
        let mut content = String::new();
        entry.read_to_string(&mut content).unwrap();
        assert_eq!(content, expected);
    }

    // Inspect Telegraph SendMessage payloads: silent on illust 78 (2nd surface), audible on illust 79 (1st delivered).
    let msg_reqs: Vec<_> = requests
        .iter()
        .filter(|r| r.url.path() == "/botfake_token/SendMessage")
        .collect();
    let msg_78: serde_json::Value = serde_json::from_slice(&msg_reqs[1].body).unwrap();
    assert!(msg_78["text"]
        .as_str()
        .unwrap()
        .contains("https://telegra.ph/Pixiv-Multi-01-02"));
    assert_eq!(msg_78["disable_notification"], serde_json::json!(true));
    let msg_79: serde_json::Value = serde_json::from_slice(&msg_reqs[2].body).unwrap();
    assert_ne!(msg_79["disable_notification"], serde_json::json!(true));

    server.verify().await;
}

#[tokio::test]
async fn tag_delivery_stops_retrying_after_max_retry_count() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/image/0.jpg"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"img".to_vec()))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/botfake_token/SendChatAction"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": true
        })))
        .mount(&server)
        .await;
    Mock::given(path("/botfake_token/SendPhoto"))
        .respond_with(ResponseTemplate::new(500).set_body_json(serde_json::json!({
            "ok": false,
            "error_code": 500,
            "description": "permanent failure"
        })))
        .expect(2)
        .mount(&server)
        .await;

    let repo = Arc::new(open_repo("sqlite::memory:").await);
    let (_task, sub, chat) = subscribe(&repo).await;
    let notifier = Notifier::new(
        Bot::new("fake_token")
            .set_api_url(url::Url::parse(&server.uri()).unwrap())
            .throttle(Limits::default()),
        Arc::new(Downloader::new(
            reqwest::Client::new(),
            FileCacheManager::new(dir.path().join("cache"), 7),
        )),
    );
    let engine = PixivTagEngine::new(
        repo.clone(),
        PixivClient::new("unused".to_string()).unwrap(),
        notifier,
        30,
        1,
        &PixivConfig::default(),
        None,
        None,
    );
    let now = Utc::now().timestamp();
    let illust = illustration(99, &server.uri(), 1);
    repo.enqueue_pixiv_tag_delivery(sub.id, &illust, now)
        .await
        .unwrap();

    // Attempt 1 (initial): fails -> scheduled for retry 1/1.
    let d1 = repo
        .pixiv_tag_deliveries_due(sub.id, now)
        .await
        .unwrap()
        .pop()
        .unwrap();
    engine.send_delivery(&sub, &chat, d1).await.unwrap();
    let d2 = repo
        .pixiv_tag_deliveries_due(sub.id, now + 86_400)
        .await
        .unwrap()
        .pop()
        .expect("retry 1/1 should still be queued");
    assert_eq!(d2.attempts, 1);

    // Attempt 2 (retry 1/1): fails -> exhausted, marked done.
    engine.send_delivery(&sub, &chat, d2).await.unwrap();
    assert!(repo
        .pixiv_tag_deliveries_due(sub.id, now + 86_400)
        .await
        .unwrap()
        .is_empty());
    server.verify().await;
}

#[tokio::test]
async fn multi_file_sends_each_original_page_as_document() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;

    for idx in 0..3 {
        Mock::given(method("GET"))
            .and(path(format!("/orig/{idx}.png")))
            .respond_with(
                ResponseTemplate::new(200).set_body_bytes(format!("page-data-{idx}").into_bytes()),
            )
            .expect(1)
            .mount(&server)
            .await;
    }

    let next_id = std::sync::atomic::AtomicI32::new(300);
    Mock::given(path("/botfake_token/SendDocument"))
        .respond_with(move |_: &wiremock::Request| {
            let id = next_id.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "result": {
                    "message_id": id,
                    "date": 1700000000,
                    "chat": {"id": 42, "type": "private"}
                }
            }))
        })
        .expect(3)
        .mount(&server)
        .await;

    let repo = Arc::new(open_repo("sqlite::memory:").await);
    let (task, _, chat) = subscribe(&repo).await;
    let sub = repo
        .upsert_subscription(
            chat.id,
            task.id,
            TagFilter::default(),
            None,
            DeliveryPreference {
                multi: Some(vec![MultiDelivery::File]),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let notifier = Notifier::new(
        Bot::new("fake_token")
            .set_api_url(url::Url::parse(&server.uri()).unwrap())
            .throttle(Limits::default()),
        Arc::new(Downloader::new(
            reqwest::Client::new(),
            FileCacheManager::new(dir.path().join("cache"), 7),
        )),
    );
    let pixiv = PixivClient::new("unused".to_string()).unwrap();
    let delivery_ctx = PixivDeliveryContext {
        default_image_size: ImageSize::Large,
        default_single: &[SingleDelivery::Photo],
        default_multi: &[MultiDelivery::Album],
        telegraph: None,
        rewrite_config: None,
    };
    let illust = multi_page_illustration_with_originals(88, "art/work:1", &server.uri(), 3);

    let result = process_illust_push(
        &repo,
        &notifier,
        &pixiv,
        &chat,
        &illust,
        &sub,
        &delivery_ctx,
    )
    .await
    .unwrap();
    assert!(matches!(result, PushResult::Success { illust_id: 88 }));
    assert!(repo.pixiv_push_progress(chat.id, 88).await.unwrap().done);
    assert!(repo
        .get_message_with_subscription(chat.id, 300)
        .await
        .unwrap()
        .is_some());

    let requests = server.received_requests().await.unwrap();
    let doc_reqs: Vec<_> = requests
        .iter()
        .filter(|r| r.url.path() == "/botfake_token/SendDocument")
        .collect();
    assert_eq!(doc_reqs.len(), 3);

    for (idx, req) in doc_reqs.iter().enumerate() {
        let body_lossy = String::from_utf8_lossy(&req.body);
        assert!(body_lossy.contains(&format!("filename=\"art_work_1_88_p{idx}.png\"")));
        assert_eq!(
            extract_multipart_file(req, "document").unwrap(),
            format!("page-data-{idx}").as_bytes()
        );
        if idx == 0 {
            assert!(extract_multipart_part(req, "caption").is_some());
            assert!(extract_multipart_part(req, "disable_notification").is_none());
        } else {
            assert!(extract_multipart_part(req, "caption").is_none());
            assert_eq!(
                extract_multipart_part(req, "disable_notification"),
                Some(&b"true"[..])
            );
        }
    }

    server.verify().await;
}
