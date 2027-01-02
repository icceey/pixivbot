use super::*;

#[tokio::test]
async fn markerless_publish_claim_rebinds_to_direct_original_before_chat_lock() {
    let repo = Arc::new(tests_helpers::setup_test_db().await.unwrap());
    setup_chat(&repo, -100, true).await;
    let tg_server = MockServer::start().await;
    let eh_server = MockServer::start().await;
    let temp = tempfile::tempdir().unwrap();
    let zip_path = temp.path().join("old-1280x.zip");
    create_test_zip(&zip_path, 1);
    let (old_job, deliveries) = seed_downloaded_job_with_deliveries(
        &repo,
        912,
        "same-token",
        "Old 1280x wave",
        &zip_path,
        &[(-100, false, "Old 1280x wave")],
    )
    .await;
    let old_claim = repo
        .get_next_eh_delivery_for_publish(true)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(old_claim.delivery.id, deliveries[0].id);
    assert!(old_claim.delivery.archive_sent_at.is_none());
    assert!(old_claim.delivery.telegraph_sent_at.is_none());

    let rebound = repo
        .enqueue_eh_download(
            -100,
            912,
            "same-token",
            "Requested original",
            false,
            SOURCE_DIRECT,
            &EhGalleryVariant::archive("original"),
            None,
            true,
            None,
        )
        .await
        .unwrap()
        .expect("delivery should be enqueued");
    let requested_job = job_for_delivery(&repo, &rebound).await;
    assert_eq!(rebound.status, DELIVERY_STATUS_WAITING);
    assert_ne!(rebound.job_id, Some(old_job.id));
    assert_eq!(requested_job.resolution, "original");
    assert_eq!(rebound.token, "same-token");
    assert_eq!(rebound.title, "Requested original");
    assert!(rebound.archive_sent_at.is_none());
    assert!(rebound.telegraph_sent_at.is_none());
    assert_eq!(rebound.started_at, old_claim.delivery.started_at);
    assert!(rebound.completed_at.is_none());
    assert!(rebound.error.is_none());
    assert_eq!(rebound.retry_count, 0);
    assert!(rebound.next_retry_at.is_none());

    let worker = EhPublishWorker::new(
        Arc::clone(&repo),
        make_notifier(&tg_server),
        make_eh_client(&eh_server),
        None,
        Arc::new(make_config()),
    );
    worker
        .process_claimed(
            old_claim,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await
        .unwrap();
    assert!(
        tg_server.received_requests().await.unwrap().is_empty(),
        "the stale publisher must re-read the re-bound delivery and send nothing"
    );
    assert_eq!(
        eh_download_queue::Entity::find_by_id(rebound.id)
            .one(repo.db())
            .await
            .unwrap()
            .unwrap()
            .status,
        DELIVERY_STATUS_WAITING
    );

    let selected = repo
        .claim_eh_download_job(Main, true)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(selected.id, requested_job.id);
    assert_eq!(selected.resolution, "original");
}

#[tokio::test]
async fn test_publish_archive_only_keeps_family_until_cleanup() {
    let repo = Arc::new(tests_helpers::setup_test_db().await.unwrap());
    let tg_server = MockServer::start().await;
    setup_chat(&repo, -100, true).await;
    let temp = tempfile::tempdir().unwrap();
    let zip_path = temp.path().join("abort-gated-archive-only.zip");
    create_test_zip(&zip_path, 2);
    let artifacts = seed_archive_artifact_family(&zip_path);
    let (_, deliveries) = seed_downloaded_job_with_deliveries(
        &repo,
        123457,
        "abort-gated",
        "Archive Only",
        &zip_path,
        &[(-100, false, "Archive Only")],
    )
    .await;
    let entry = &deliveries[0];

    mock_tg_send_document(&tg_server).await;
    let eh_server = MockServer::start().await;
    let worker = EhPublishWorker::new(
        Arc::clone(&repo),
        make_notifier(&tg_server),
        make_eh_client(&eh_server),
        None,
        Arc::new(make_config()),
    );

    worker.tick(None).await.unwrap();
    let done = eh_download_queue::Entity::find_by_id(entry.id)
        .one(repo.db())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.status, STATUS_DONE);
    assert!(done.completed_at.is_some());
    assert!(done.error.is_none());
    assert!(done.archive_sent_at.is_some());
    assert!(artifacts.final_zip().exists());
    assert!(artifacts.assembly_scratch().exists());
    assert!(artifacts.parts_dir().exists());
    assert!(artifacts.uploads_dir().join("archive.json").exists());
    let document_sends = tg_server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| request.url.path().ends_with("/SendDocument"))
        .count();
    assert_eq!(
        document_sends, 1,
        "delivery completion must not create a cleanup resend"
    );
    assert_eq!(
        job_for_delivery(&repo, &done).await.cleanup_status,
        CLEANUP_STATUS_PENDING
    );
}

#[tokio::test]
async fn test_publish_retry_skips_archive_after_marker() {
    let repo = Arc::new(tests_helpers::setup_test_db().await.unwrap());
    setup_chat(&repo, -100, true).await;
    let tg_server = MockServer::start().await;
    let notifier = make_notifier(&tg_server);
    let config = Arc::new(make_config());
    let temp_dir = tempfile::tempdir().unwrap();
    let zip_path = temp_dir.path().join("501.zip");
    create_test_zip(&zip_path, 2);
    let (job, deliveries) = seed_downloaded_job_with_deliveries(
        &repo,
        501,
        "tok",
        "Title",
        &zip_path,
        &[(-100, true, "Title")],
    )
    .await;
    let entry = &deliveries[0];
    eh_gallery_jobs::Entity::update_many()
        .col_expr(
            eh_gallery_jobs::Column::TelegraphStatus,
            Expr::value(TELEGRAPH_STATUS_READY),
        )
        .col_expr(
            eh_gallery_jobs::Column::TelegraphUrl,
            Expr::value(Some("https://telegra.ph/page".to_string())),
        )
        .filter(eh_gallery_jobs::Column::Id.eq(job.id))
        .exec(repo.db())
        .await
        .unwrap();

    // Pre-set archive_sent_at directly (bypassing the publishing guard for test setup)
    eh_download_queue::Entity::update_many()
        .col_expr(
            eh_download_queue::Column::ArchiveSentAt,
            Expr::value(Some(Local::now().naive_local())),
        )
        .filter(eh_download_queue::Column::Id.eq(entry.id))
        .exec(repo.db())
        .await
        .unwrap();

    // Only mock SendMessage (telegraph link); do NOT mock SendDocument (archive)
    mock_tg_send_message(&tg_server).await;

    let eh_server = MockServer::start().await;
    let worker = EhPublishWorker::new(
        Arc::clone(&repo),
        notifier,
        make_eh_client(&eh_server),
        None,
        config,
    );
    worker.tick(None).await.unwrap();

    let model = eh_download_queue::Entity::find_by_id(entry.id)
        .one(repo.db())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(model.status, STATUS_DONE);
    assert!(model.telegraph_sent_at.is_some());
}

#[tokio::test]
async fn test_publish_skips_entry_canceled_after_claim() {
    let repo = Arc::new(tests_helpers::setup_test_db().await.unwrap());
    setup_chat(&repo, -100, true).await;
    let tg_server = MockServer::start().await;
    let notifier = make_notifier(&tg_server);
    let config = Arc::new(make_config());
    let temp_dir = tempfile::tempdir().unwrap();
    let zip_path = temp_dir.path().join("509.zip");
    create_test_zip(&zip_path, 2);
    let artifacts = ArchiveArtifacts::new(&zip_path);
    std::fs::create_dir_all(artifacts.uploads_dir()).unwrap();
    std::fs::write(
        artifacts.uploads_dir().join("archive.json"),
        b"upload state",
    )
    .unwrap();
    let entry = seed_delivery(
        &repo,
        -100,
        (509, "tok", "Title"),
        DeliveryOptions {
            job_status: JOB_STATUS_DOWNLOADED,
            zip_path: Some(zip_path.to_str().unwrap()),
            subscription_ids: Some("123"),
            ..Default::default()
        },
    )
    .await;
    let claimed = repo
        .get_next_eh_delivery_for_publish(true)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claimed.delivery.id, entry.id);
    repo.cancel_eh_subscription_queue_entries(123, true)
        .await
        .unwrap();

    let worker = EhPublishWorker::new(
        Arc::clone(&repo),
        notifier,
        make_eh_client(&MockServer::start().await),
        None,
        config,
    );
    worker
        .process_claimed(claimed, Arc::new(std::sync::atomic::AtomicBool::new(false)))
        .await
        .unwrap();

    let model = eh_download_queue::Entity::find_by_id(entry.id)
        .one(repo.db())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(model.status, STATUS_CANCELED);
    assert!(model.archive_sent_at.is_none());
    assert!(
        zip_path.exists(),
        "canceled publish must not clean shared ZIP"
    );
    assert!(
        artifacts.uploads_dir().exists(),
        "shared upload state must remain available for job cleanup"
    );
    assert!(tg_server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_publish_terminal_send_failure_is_delivery_local_and_keeps_shared_family() {
    let repo = Arc::new(tests_helpers::setup_test_db().await.unwrap());
    setup_chat(&repo, -100, true).await;
    let tg_server = MockServer::start().await;
    let mut cfg = make_config();
    cfg.default_multi = vec![MultiDelivery::Zip, MultiDelivery::Telegraph];
    cfg.max_retry_count = 0;
    let config = Arc::new(cfg);
    let temp_dir = tempfile::tempdir().unwrap();
    let zip_path = temp_dir.path().join("503.zip");
    create_test_zip(&zip_path, 2);
    let artifacts = seed_archive_artifact_family(&zip_path);
    let (job, deliveries) = seed_downloaded_job_with_deliveries(
        &repo,
        503,
        "tok",
        "Title",
        &zip_path,
        &[(-100, false, "Title")],
    )
    .await;
    let entry = &deliveries[0];
    mock_tg_send_document_for_chat(&tg_server, -100, 400, None).await;
    let worker = EhPublishWorker::new(
        Arc::clone(&repo),
        make_notifier(&tg_server),
        make_eh_client(&MockServer::start().await),
        None,
        config,
    );

    worker.tick(None).await.unwrap();
    let model = eh_download_queue::Entity::find_by_id(entry.id)
        .one(repo.db())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(model.status, STATUS_FAILED);
    assert!(model
        .error
        .as_deref()
        .unwrap()
        .contains("Failed to send archive document"));
    assert_eq!(model.retry_count, 1);
    let retired = job_for_delivery(&repo, &model).await;
    assert_eq!(retired.id, job.id);
    assert_eq!(retired.status, JOB_STATUS_RETIRED);
    assert_eq!(retired.cleanup_status, CLEANUP_STATUS_PENDING);
    assert!(artifacts.final_zip().exists());
    assert!(artifacts.assembly_scratch().exists());
    assert!(artifacts.parts_dir().exists());
    assert!(artifacts.uploads_dir().exists());
}

#[tokio::test]
async fn direct_archive_only_variant_after_partial_publish_starts_a_clean_delivery_wave() {
    let repo = Arc::new(tests_helpers::setup_test_db().await.unwrap());
    let tg_server = MockServer::start().await;
    let eh_server = MockServer::start().await;
    let temp = tempfile::tempdir().unwrap();
    let zip_path = temp.path().join("partial-publish.zip");
    create_test_zip(&zip_path, 1);
    setup_chat(&repo, -100, true).await;

    let initial = repo
        .enqueue_eh_download(
            -100,
            914,
            "token",
            "Original 1280x request",
            true,
            SOURCE_DIRECT,
            &EhGalleryVariant::archive("1280x"),
            None,
            true,
            None,
        )
        .await
        .unwrap()
        .expect("delivery should be enqueued");
    let old_download = repo
        .claim_eh_download_job(Main, true)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(old_download.id, initial.job_id.unwrap());
    repo.mark_eh_job_downloaded(
        Main,
        old_download.id,
        old_download.started_at.unwrap(),
        1,
        zip_path.to_str().unwrap(),
        0,
    )
    .await
    .unwrap();
    let old_upload = repo.get_next_eh_job_for_upload().await.unwrap().unwrap();
    repo.mark_eh_job_telegraph_ready(
        old_upload.id,
        old_upload.started_at.unwrap(),
        "https://telegra.ph/old-1280",
        None,
        None,
        true,
    )
    .await
    .unwrap();

    mock_tg_send_document(&tg_server).await;
    Mock::given(method("POST"))
        .and(path("/botfake_token/SendMessage"))
        .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
            "ok": false,
            "description": "mock Telegraph send failure"
        })))
        .expect(1)
        .mount(&tg_server)
        .await;
    let initial_worker = EhPublishWorker::new(
        Arc::clone(&repo),
        make_notifier(&tg_server),
        make_eh_client(&eh_server),
        None,
        Arc::new(make_config()),
    );
    initial_worker.tick(None).await.unwrap();

    let partial = eh_download_queue::Entity::find_by_id(initial.id)
        .one(repo.db())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(partial.status, DELIVERY_STATUS_WAITING);
    assert!(partial.archive_sent_at.is_some());
    assert!(partial.telegraph_sent_at.is_none());
    assert!(partial.next_retry_at.is_some());

    let same_job = repo
        .enqueue_eh_download(
            -100,
            914,
            "token",
            "Same 1280x request",
            true,
            SOURCE_DIRECT,
            &EhGalleryVariant::archive("1280x"),
            None,
            true,
            None,
        )
        .await
        .unwrap()
        .expect("delivery should be enqueued");
    assert_eq!(same_job.job_id, initial.job_id);
    assert_eq!(same_job.status, partial.status);
    assert_eq!(same_job.archive_sent_at, partial.archive_sent_at);
    assert_eq!(same_job.telegraph_sent_at, partial.telegraph_sent_at);
    assert_eq!(same_job.next_retry_at, partial.next_retry_at);

    let subscription_merge = repo
        .enqueue_eh_subscription_download(
            -100,
            914,
            914,
            "token",
            "Subscription original request",
            true,
            &EhGalleryVariant::archive("original"),
            None,
            true,
            None,
        )
        .await
        .unwrap()
        .expect("delivery should be enqueued");
    assert_eq!(subscription_merge.job_id, initial.job_id);
    assert_eq!(subscription_merge.archive_sent_at, partial.archive_sent_at);
    assert_eq!(
        subscription_merge.telegraph_sent_at,
        partial.telegraph_sent_at
    );

    let forced = repo
        .enqueue_eh_download(
            -100,
            914,
            "token",
            "Direct original request",
            false,
            SOURCE_DIRECT,
            &EhGalleryVariant::archive("original"),
            None,
            true,
            None,
        )
        .await
        .unwrap()
        .expect("delivery should be enqueued");
    assert_eq!(forced.id, initial.id);
    assert_eq!(forced.status, DELIVERY_STATUS_WAITING);
    assert_ne!(forced.job_id, initial.job_id);
    assert!(forced.archive_sent_at.is_none());
    assert!(forced.telegraph_sent_at.is_none());
    assert_eq!(forced.retry_count, 0);
    assert_eq!(forced.started_at, partial.started_at);
    assert!(forced.completed_at.is_none());
    assert!(forced.next_retry_at.is_none());
    assert_eq!(forced.source, SOURCE_DIRECT);
    assert!(!forced.telegraph);
    assert!(forced.subscription_ids.is_none());
    assert!(forced.telegraph_subscription_ids.is_none());
    assert_eq!(
        job_for_delivery(&repo, &initial).await.status,
        JOB_STATUS_RETIRED
    );

    let new_download = repo
        .claim_eh_download_job(Main, true)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(new_download.id, forced.job_id.unwrap());
    assert_eq!(new_download.resolution, "original");
    assert!(!new_download.telegraph_required);
    repo.mark_eh_job_downloaded(
        Main,
        new_download.id,
        new_download.started_at.unwrap(),
        1,
        zip_path.to_str().unwrap(),
        0,
    )
    .await
    .unwrap();

    tg_server.reset().await;
    mock_tg_send_document(&tg_server).await;
    let replacement_worker = EhPublishWorker::new(
        Arc::clone(&repo),
        make_notifier(&tg_server),
        make_eh_client(&eh_server),
        None,
        Arc::new(make_config()),
    );
    replacement_worker.tick(None).await.unwrap();

    let requests = tg_server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let body = String::from_utf8_lossy(&requests[0].body);
    assert!(body.contains("Direct original request.zip"));
    assert!(!body.contains("old-1280"));
}

#[tokio::test]
async fn telegram_failure_retries_only_one_delivery_without_repeating_shared_work() {
    let repo = Arc::new(tests_helpers::setup_test_db().await.unwrap());
    let tg_server = MockServer::start().await;
    let eh_server = MockServer::start().await;
    let temp = tempfile::tempdir().unwrap();
    let zip_path = temp.path().join("shared.zip");
    create_test_zip(&zip_path, 1);
    setup_chat(&repo, -100, true).await;
    setup_chat(&repo, -200, true).await;
    mock_tg_send_document_for_chat(&tg_server, -100, 400, None).await;
    mock_tg_send_document_for_chat(&tg_server, -200, 200, None).await;
    let (job, deliveries) = seed_downloaded_job_with_deliveries(
        &repo,
        901,
        "publish-retry",
        "Shared Retry",
        &zip_path,
        &[(-100, false, "Failing"), (-200, false, "Working")],
    )
    .await;
    let worker = EhPublishWorker::new(
        Arc::clone(&repo),
        make_notifier(&tg_server),
        make_eh_client(&eh_server),
        None,
        Arc::new(make_config()),
    );

    worker.tick(None).await.unwrap();

    let failed = eh_download_queue::Entity::find_by_id(deliveries[0].id)
        .one(repo.db())
        .await
        .unwrap()
        .unwrap();
    let succeeded = eh_download_queue::Entity::find_by_id(deliveries[1].id)
        .one(repo.db())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(failed.status, DELIVERY_STATUS_WAITING);
    assert_eq!(failed.retry_count, 1);
    assert_eq!(succeeded.status, STATUS_DONE);
    assert_eq!(
        job_for_delivery(&repo, &succeeded).await.status,
        JOB_STATUS_DOWNLOADED
    );
    assert!(eh_server.received_requests().await.unwrap().is_empty());
    assert_eq!(job.id, succeeded.job_id.unwrap());
}

#[tokio::test]
async fn archive_only_delivery_bypasses_upload_wait_and_disabled_chat_does_not_block_sibling() {
    let repo = Arc::new(tests_helpers::setup_test_db().await.unwrap());
    let tg_server = MockServer::start().await;
    let eh_server = MockServer::start().await;
    let temp = tempfile::tempdir().unwrap();
    let zip_path = temp.path().join("archive-only.zip");
    create_test_zip(&zip_path, 1);
    setup_chat(&repo, -100, false).await;
    setup_chat(&repo, -200, true).await;
    mock_tg_send_document_for_chat(&tg_server, -200, 200, None).await;
    let (job, deliveries) = seed_downloaded_job_with_deliveries(
        &repo,
        902,
        "archive-only",
        "Archive Only",
        &zip_path,
        &[(-100, false, "Disabled"), (-200, false, "Enabled")],
    )
    .await;
    eh_gallery_jobs::Entity::update_many()
        .col_expr(
            eh_gallery_jobs::Column::TelegraphRequired,
            Expr::value(true),
        )
        .col_expr(
            eh_gallery_jobs::Column::TelegraphStatus,
            Expr::value(TELEGRAPH_STATUS_UPLOADING),
        )
        .filter(eh_gallery_jobs::Column::Id.eq(job.id))
        .exec(repo.db())
        .await
        .unwrap();
    let worker = EhPublishWorker::new(
        Arc::clone(&repo),
        make_notifier(&tg_server),
        make_eh_client(&eh_server),
        None,
        Arc::new(make_config()),
    );

    worker.tick(None).await.unwrap();

    let deferred = eh_download_queue::Entity::find_by_id(deliveries[0].id)
        .one(repo.db())
        .await
        .unwrap()
        .unwrap();
    let done = eh_download_queue::Entity::find_by_id(deliveries[1].id)
        .one(repo.db())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(deferred.status, DELIVERY_STATUS_WAITING);
    assert_eq!(deferred.retry_count, 0);
    assert!(deferred.next_retry_at.is_some());
    assert_eq!(done.status, STATUS_DONE);
    assert_eq!(
        job_for_delivery(&repo, &done).await.telegraph_status,
        TELEGRAPH_STATUS_UPLOADING
    );
}

#[tokio::test]
async fn missing_ready_zip_resets_one_job_generation_for_all_archive_consumers() {
    let repo = Arc::new(tests_helpers::setup_test_db().await.unwrap());
    let tg_server = MockServer::start().await;
    let eh_server = MockServer::start().await;
    let temp = tempfile::tempdir().unwrap();
    let zip_path = temp.path().join("gone.zip");
    create_test_zip(&zip_path, 1);
    setup_chat(&repo, -100, true).await;
    setup_chat(&repo, -200, true).await;
    let (job, _) = seed_downloaded_job_with_deliveries(
        &repo,
        903,
        "missing-zip",
        "Missing ZIP",
        &zip_path,
        &[(-100, false, "First"), (-200, false, "Second")],
    )
    .await;
    let expected_started_at = Local::now().naive_local();
    eh_gallery_jobs::Entity::update_many()
        .col_expr(
            eh_gallery_jobs::Column::StartedAt,
            Expr::value(Some(expected_started_at)),
        )
        .filter(eh_gallery_jobs::Column::Id.eq(job.id))
        .exec(repo.db())
        .await
        .unwrap();
    std::fs::remove_file(&zip_path).unwrap();
    let claim = repo
        .get_next_eh_delivery_for_publish(true)
        .await
        .unwrap()
        .unwrap();
    let claimed_delivery_id = claim.delivery.id;
    let expected_zip_path = claim.job.zip_path.clone().unwrap();
    let worker = EhPublishWorker::new(
        Arc::clone(&repo),
        make_notifier(&tg_server),
        make_eh_client(&eh_server),
        None,
        Arc::new(make_config()),
    );

    worker
        .process_claimed(claim, Arc::new(std::sync::atomic::AtomicBool::new(false)))
        .await
        .unwrap();

    assert!(
        repo.get_next_eh_delivery_for_publish(true)
            .await
            .unwrap()
            .is_none(),
        "the reset job is not publishable until its shared redownload is due"
    );
    let reset = eh_gallery_jobs::Entity::find_by_id(job.id)
        .one(repo.db())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reset.status, JOB_STATUS_PENDING);
    assert!(reset.zip_path.is_none());
    assert_eq!(reset.retry_count, 1);
    let waiting = eh_download_queue::Entity::find()
        .filter(eh_download_queue::Column::JobId.eq(job.id))
        .filter(eh_download_queue::Column::Status.eq(DELIVERY_STATUS_WAITING))
        .all(repo.db())
        .await
        .unwrap();
    assert_eq!(waiting.len(), 2);
    assert!(waiting.iter().all(|delivery| delivery.retry_count == 0));
    assert!(waiting
        .iter()
        .find(|delivery| delivery.id == claimed_delivery_id)
        .unwrap()
        .next_retry_at
        .is_some());
    assert_eq!(
        repo.reset_eh_job_for_missing_zip(
            job.id,
            expected_started_at,
            &expected_zip_path,
            make_config().max_retry_count,
        )
        .await
        .unwrap(),
        EhMissingZipResetOutcome::Stale,
        "the second concurrent-style reset must not consume another shared retry"
    );
}

#[tokio::test]
async fn missing_zip_reset_at_retry_limit_fails_job_and_deliveries_once() {
    let repo = Arc::new(tests_helpers::setup_test_db().await.unwrap());
    let tg_server = MockServer::start().await;
    let eh_server = MockServer::start().await;
    let temp = tempfile::tempdir().unwrap();
    let zip_path = temp.path().join("at-limit-gone.zip");
    create_test_zip(&zip_path, 1);
    setup_chat(&repo, -100, true).await;
    setup_chat(&repo, -200, true).await;
    let (job, deliveries) = seed_downloaded_job_with_deliveries(
        &repo,
        907,
        "at-limit",
        "At Limit",
        &zip_path,
        &[(-100, false, "First"), (-200, false, "Second")],
    )
    .await;
    let expected_started_at = Local::now().naive_local();
    eh_gallery_jobs::Entity::update_many()
        .col_expr(
            eh_gallery_jobs::Column::StartedAt,
            Expr::value(Some(expected_started_at)),
        )
        .col_expr(
            eh_gallery_jobs::Column::RetryCount,
            Expr::value(make_config().max_retry_count as i32),
        )
        .filter(eh_gallery_jobs::Column::Id.eq(job.id))
        .exec(repo.db())
        .await
        .unwrap();
    std::fs::remove_file(&zip_path).unwrap();
    let claim = repo
        .get_next_eh_delivery_for_publish(true)
        .await
        .unwrap()
        .unwrap();
    let expected_zip_path = claim.job.zip_path.clone().unwrap();
    let worker = EhPublishWorker::new(
        Arc::clone(&repo),
        make_notifier(&tg_server),
        make_eh_client(&eh_server),
        None,
        Arc::new(make_config()),
    );

    worker
        .handle_missing_zip(&claim.delivery, &claim.job)
        .await
        .unwrap();

    // The terminal download failure stays log + /estatus: no Telegram
    // notification and no provider request is allowed.
    assert!(tg_server.received_requests().await.unwrap().is_empty());
    assert!(eh_server.received_requests().await.unwrap().is_empty());

    let failed_job = job_for_delivery(&repo, &claim.delivery).await;
    assert_eq!(failed_job.status, JOB_STATUS_FAILED);
    assert!(failed_job.next_retry_at.is_none());
    assert_eq!(
        failed_job.zip_path.as_deref(),
        Some(expected_zip_path.as_str()),
        "durable cleanup must keep owning the leftover archive family"
    );
    for delivery in &deliveries {
        let failed_delivery = eh_download_queue::Entity::find_by_id(delivery.id)
            .one(repo.db())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(failed_delivery.status, DELIVERY_STATUS_FAILED);
    }

    // A repeated publish claim can never resurrect the failed job.
    assert!(repo
        .get_next_eh_delivery_for_publish(true)
        .await
        .unwrap()
        .is_none());
    assert!(repo
        .claim_eh_download_job(Main, true)
        .await
        .unwrap()
        .is_none());
    assert!(repo
        .claim_eh_download_job(Background, true)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn late_telegraph_demand_missing_zip_defers_archive_and_advances_upload_generation() {
    let repo = Arc::new(tests_helpers::setup_test_db().await.unwrap());
    let tg_server = MockServer::start().await;
    let eh_server = MockServer::start().await;
    let temp = tempfile::tempdir().unwrap();
    let zip_path = temp.path().join("late-demand-gone.zip");
    create_test_zip(&zip_path, 1);
    let variant = EhGalleryVariant::archive("1280x");
    let archive = repo
        .enqueue_eh_download(
            -100,
            905,
            "late-demand",
            "Late demand",
            false,
            SOURCE_DIRECT,
            &variant,
            None,
            true,
            None,
        )
        .await
        .unwrap()
        .expect("delivery should be enqueued");
    repo.enqueue_eh_download(
        -200,
        905,
        "late-demand",
        "Late demand",
        true,
        SOURCE_DIRECT,
        &variant,
        None,
        true,
        None,
    )
    .await
    .unwrap()
    .expect("delivery should be enqueued");
    let download = repo
        .claim_eh_download_job(Main, true)
        .await
        .unwrap()
        .unwrap();
    let downloaded_generation = download.started_at.unwrap();
    repo.mark_eh_job_downloaded(
        Main,
        download.id,
        downloaded_generation,
        10,
        zip_path.to_str().unwrap(),
        0,
    )
    .await
    .unwrap();
    let failed_upload = repo.get_next_eh_job_for_upload().await.unwrap().unwrap();
    let failed_upload_generation = failed_upload.started_at.unwrap();
    assert!(matches!(
        repo.record_eh_job_upload_failure(
            failed_upload.id,
            failed_upload_generation,
            "terminal provider failure",
            0,
            true,
        )
        .await
        .unwrap(),
        EhJobUploadFailureOutcome::Terminal { .. }
    ));

    let late = repo
        .enqueue_eh_download(
            -300,
            905,
            "late-demand",
            "Late demand",
            true,
            SOURCE_DIRECT,
            &variant,
            None,
            true,
            None,
        )
        .await
        .unwrap()
        .expect("delivery should be enqueued");
    assert_eq!(late.job_id, Some(download.id));
    let after_late_demand = job_for_delivery(&repo, &late).await;
    assert_eq!(
        after_late_demand.started_at,
        Some(failed_upload_generation),
        "late upload demand must retain the prior generation fence"
    );
    assert_eq!(after_late_demand.telegraph_status, TELEGRAPH_STATUS_PENDING);

    std::fs::remove_file(&zip_path).unwrap();
    let archive_claim = repo
        .get_next_eh_delivery_for_publish(true)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(archive_claim.delivery.id, archive.id);
    let worker = EhPublishWorker::new(
        Arc::clone(&repo),
        make_notifier(&tg_server),
        make_eh_client(&eh_server),
        None,
        Arc::new(make_config()),
    );
    worker
        .handle_missing_zip(&archive_claim.delivery, &archive_claim.job)
        .await
        .unwrap();

    let reset = job_for_delivery(&repo, &archive).await;
    assert_eq!(reset.status, JOB_STATUS_PENDING);
    assert!(reset.zip_path.is_none());
    assert_eq!(reset.started_at, Some(failed_upload_generation));
    assert_eq!(
        eh_download_queue::Entity::find_by_id(archive.id)
            .one(repo.db())
            .await
            .unwrap()
            .unwrap()
            .status,
        DELIVERY_STATUS_WAITING
    );

    eh_gallery_jobs::Entity::update_many()
        .col_expr(
            eh_gallery_jobs::Column::NextRetryAt,
            Expr::value(None::<chrono::NaiveDateTime>),
        )
        .filter(eh_gallery_jobs::Column::Id.eq(download.id))
        .exec(repo.db())
        .await
        .unwrap();
    let replacement_download = repo
        .claim_eh_download_job(Main, true)
        .await
        .unwrap()
        .unwrap();
    let replacement_generation = replacement_download.started_at.unwrap();
    assert!(replacement_generation > failed_upload_generation);
    create_test_zip(&zip_path, 1);
    repo.mark_eh_job_downloaded(
        Main,
        replacement_download.id,
        replacement_generation,
        10,
        zip_path.to_str().unwrap(),
        0,
    )
    .await
    .unwrap();
    let replacement_upload = repo.get_next_eh_job_for_upload().await.unwrap().unwrap();
    assert!(
        replacement_upload.started_at.unwrap() > replacement_generation,
        "the replacement upload must own a strictly newer generation"
    );
}

// A request has actually reached Telegram before the deadline expires. The
// archive marker must survive, and both the only worker slot and chat lock must
// become available to a later delivery without restarting the worker.
#[tokio::test]
async fn hung_telegraph_send_releases_chat_and_preserves_archive_progress() {
    let repo = Arc::new(tests_helpers::setup_test_db().await.unwrap());
    setup_chat(&repo, -100, true).await;
    let tg_server = MockServer::start().await;
    let eh_server = MockServer::start().await;
    let temp = tempfile::tempdir().unwrap();
    let zip_path = temp.path().join("deadline.zip");
    create_test_zip(&zip_path, 1);
    let (job, first) = seed_downloaded_job_with_deliveries(
        &repo,
        960,
        "first",
        "First",
        &zip_path,
        &[(-100, true, "First")],
    )
    .await;
    eh_gallery_jobs::Entity::update_many()
        .set(eh_gallery_jobs::ActiveModel {
            telegraph_status: Set(TELEGRAPH_STATUS_READY.to_string()),
            telegraph_url: Set(Some("https://telegra.ph/deadline".to_string())),
            ..Default::default()
        })
        .filter(eh_gallery_jobs::Column::Id.eq(job.id))
        .exec(repo.db())
        .await
        .unwrap();
    let (_, second) = seed_downloaded_job_with_deliveries(
        &repo,
        961,
        "second",
        "Second",
        &zip_path,
        &[(-100, false, "Second")],
    )
    .await;
    mock_tg_send_document(&tg_server).await;
    let request_received = Arc::new(tokio::sync::Notify::new());
    let received = Arc::clone(&request_received);
    Mock::given(method("POST"))
        .and(path("/botfake_token/SendMessage"))
        .respond_with(move |_: &wiremock::Request| {
            received.notify_one();
            ResponseTemplate::new(200).set_delay(Duration::from_secs(3600))
        })
        .mount(&tg_server)
        .await;
    let mut config = make_config();
    config.publish_concurrency = 1;
    config.publish_timeout_sec = 5;
    let worker = EhPublishWorker::new(
        Arc::clone(&repo),
        make_notifier(&tg_server),
        make_eh_client(&eh_server),
        None,
        Arc::new(config),
    );
    let tick = tokio::spawn(async move { worker.tick(None).await });
    tokio::time::timeout(Duration::from_secs(5), request_received.notified())
        .await
        .unwrap();
    // Pause only after the real request is observed, so virtual time cannot
    // expire the deadline while network/SQLite setup is still in flight.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(5)).await;
    tokio::time::resume();
    let error = tokio::time::timeout(Duration::from_secs(10), tick)
        .await
        .expect("stalled delivery must not hold the tick forever")
        .unwrap()
        .unwrap_err();
    assert!(format!("{:#}", error).contains("timed out"));
    let failed = eh_download_queue::Entity::find_by_id(first[0].id)
        .one(repo.db())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(failed.status, DELIVERY_STATUS_WAITING);
    assert_eq!(failed.retry_count, 1);
    assert!(failed.archive_sent_at.is_some());
    assert!(failed.telegraph_sent_at.is_none());
    let completed = eh_download_queue::Entity::find_by_id(second[0].id)
        .one(repo.db())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(completed.status, STATUS_DONE);
    assert_eq!(
        tg_server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| request.url.path().ends_with("/SendDocument"))
            .count(),
        2
    );
}

#[tokio::test]
async fn multi_surface_delivery_tracks_media_separately_and_retains_zip_until_all_surfaces_finish()
{
    let repo = Arc::new(tests_helpers::setup_test_db().await.unwrap());
    setup_chat(&repo, -100, true).await;
    setup_chat(&repo, -200, true).await;

    let task = repo
        .get_or_create_task(
            TaskType::Ehentai,
            "eh:artist:multi-surface".to_string(),
            None,
        )
        .await
        .unwrap();
    let sub_a = repo
        .upsert_subscription(
            -100,
            task.id,
            crate::db::types::TagFilter::default(),
            None,
            crate::db::types::DeliveryPreference {
                multi: Some(vec![MultiDelivery::Album, MultiDelivery::Telegraph]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let sub_b = repo
        .upsert_subscription(
            -200,
            task.id,
            crate::db::types::TagFilter::default(),
            None,
            crate::db::types::DeliveryPreference {
                multi: Some(vec![MultiDelivery::File, MultiDelivery::Zip]),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // Global default disables archive to verify per-delivery overrides work end-to-end.
    let mut cfg = make_config();
    cfg.default_multi = vec![MultiDelivery::Telegraph];
    let config = Arc::new(cfg);

    let eh_server = MockServer::start().await;
    let tg_server = MockServer::start().await;
    let temp = tempfile::tempdir().unwrap();
    let gid = 97_101_u64;
    let token = "abcd971010";
    let gallery = EhGallery {
        gid,
        token: token.to_string(),
        title: "Multi Surface Gallery".to_string(),
        title_jpn: None,
        category: "Doujinshi".to_string(),
        thumb: "https://ehgt.org/t/97101.jpg".to_string(),
        uploader: "tester".to_string(),
        posted: 1_700_000_100,
        filecount: 2,
        filesize: 2048,
        expunged: false,
        rating: 4.6,
        tags: vec!["artist:multi-surface".to_string()],
    };

    let engine = EhEngine::new(
        Arc::clone(&repo),
        make_eh_client(&eh_server),
        Arc::clone(&config),
        true,
        60,
    );
    engine
        .process_eh_sub_with_slots(&sub_a, std::slice::from_ref(&gallery), 3)
        .await
        .unwrap();
    engine
        .process_eh_sub_with_slots(&sub_b, std::slice::from_ref(&gallery), 3)
        .await
        .unwrap();

    let delivery_a = eh_download_queue::Entity::find()
        .filter(eh_download_queue::Column::ChatId.eq(-100))
        .filter(eh_download_queue::Column::Gid.eq(gid as i64))
        .one(repo.db())
        .await
        .unwrap()
        .unwrap();
    let delivery_b = eh_download_queue::Entity::find()
        .filter(eh_download_queue::Column::ChatId.eq(-200))
        .filter(eh_download_queue::Column::Gid.eq(gid as i64))
        .one(repo.db())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(delivery_a.job_id, delivery_b.job_id);
    assert!(delivery_a.telegraph);
    assert!(!delivery_b.telegraph);

    let source_zip = temp.path().join("source-multi.zip");
    create_test_zip(&source_zip, 2);
    let download_url = format!("{}/archive/{gid}/0", eh_server.uri());
    mock_archiver(
        &eh_server,
        gid,
        token,
        ArchiverPage {
            keyed: true,
            ..Default::default()
        },
    )
    .await;
    mock_eh_archiver_post(&eh_server, &download_url).await;
    mock_eh_archive_download(
        &eh_server,
        &format!("/archive/{gid}/0"),
        std::fs::read(&source_zip).unwrap(),
    )
    .await;

    EhDownloadWorker::new(
        Arc::clone(&repo),
        make_eh_client(&eh_server),
        Arc::clone(&config),
        temp.path().to_path_buf(),
        Main,
        None,
    )
    .tick()
    .await
    .unwrap();

    mock_telegraph_create_page(&tg_server).await;
    let uploader = Arc::new(ZipFirstMockUploader::default());
    EhUploadWorker::new(
        Arc::clone(&repo),
        make_notifier(&tg_server),
        make_telegraph_client(&tg_server),
        uploader,
        None,
        None,
        Arc::clone(&config),
    )
    .tick()
    .await
    .unwrap();

    // After Telegraph upload finishes, the shared ZIP must remain retained because
    // Chat A still needs Album and Chat B still needs File + Zip.
    let job_after_upload = job_for_delivery(&repo, &delivery_a).await;
    let shared_zip_path = job_after_upload
        .zip_path
        .clone()
        .expect("downloaded ZIP path");
    assert_eq!(job_after_upload.telegraph_status, TELEGRAPH_STATUS_READY);
    assert_eq!(job_after_upload.cleanup_status, CLEANUP_STATUS_NONE);
    assert!(std::path::Path::new(&shared_zip_path).exists());

    struct BodyLossyContains(&'static str);
    impl wiremock::Match for BodyLossyContains {
        fn matches(&self, request: &wiremock::Request) -> bool {
            String::from_utf8_lossy(&request.body).contains(self.0)
        }
    }

    // Attempt 1: Album succeeds for Chat A while Telegraph send fails;
    // individual image files succeed for Chat B while ZIP archive send fails.
    mock_tg_send_media_group(&tg_server, -100).await;
    Mock::given(method("POST"))
        .and(path("/botfake_token/SendMessage"))
        .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
            "ok": false,
            "description": "temporary telegraph send failure"
        })))
        .mount(&tg_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/botfake_token/SendDocument"))
        .and(BodyLossyContains("filename=\"page"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {"message_id": 50, "date": 1700000000, "chat": {"id": -200, "type": "private"}}
        })))
        .mount(&tg_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/botfake_token/SendDocument"))
        .and(BodyLossyContains(".zip"))
        .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
            "ok": false,
            "description": "temporary zip send failure"
        })))
        .mount(&tg_server)
        .await;

    let publish_worker = EhPublishWorker::new(
        Arc::clone(&repo),
        make_notifier(&tg_server),
        make_eh_client(&eh_server),
        None,
        Arc::clone(&config),
    );
    publish_worker.tick(None).await.unwrap();

    let partial_a = eh_download_queue::Entity::find_by_id(delivery_a.id)
        .one(repo.db())
        .await
        .unwrap()
        .unwrap();
    let partial_b = eh_download_queue::Entity::find_by_id(delivery_b.id)
        .one(repo.db())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(partial_a.status, DELIVERY_STATUS_WAITING);
    assert!(partial_a.media_sent_at.is_some());
    assert!(partial_a.telegraph_sent_at.is_none());
    assert!(partial_a.archive_sent_at.is_none());
    assert!(partial_a
        .error
        .as_deref()
        .unwrap_or_default()
        .contains("temporary telegraph send failure"));
    assert_eq!(partial_b.status, DELIVERY_STATUS_WAITING);
    assert!(partial_b.media_sent_at.is_some());
    assert!(partial_b.archive_sent_at.is_none());
    assert!(partial_b.telegraph_sent_at.is_none());
    assert!(partial_b
        .error
        .as_deref()
        .unwrap_or_default()
        .contains("temporary zip send failure"));

    // Cleanup maintenance must NOT remove the shared ZIP while Chat B's ZIP is unsent.
    assert!(
        run_eh_job_cleanup_maintenance_once(repo.as_ref(), None, 0, false)
            .await
            .unwrap()
            .is_none()
    );
    assert!(std::path::Path::new(&shared_zip_path).exists());

    // Attempt 2: only the failed surfaces succeed; media surfaces must NOT resend.
    eh_download_queue::Entity::update_many()
        .col_expr(
            eh_download_queue::Column::NextRetryAt,
            Expr::value(None::<chrono::NaiveDateTime>),
        )
        .filter(eh_download_queue::Column::Id.is_in([delivery_a.id, delivery_b.id]))
        .exec(repo.db())
        .await
        .unwrap();

    tg_server.reset().await;
    mock_tg_send_message(&tg_server).await;
    Mock::given(method("POST"))
        .and(path("/botfake_token/SendDocument"))
        .and(BodyLossyContains(".zip"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {"message_id": 60, "date": 1700000000, "chat": {"id": -200, "type": "private"}}
        })))
        .mount(&tg_server)
        .await;

    publish_worker.tick(None).await.unwrap();

    let retry_requests = tg_server.received_requests().await.unwrap();
    assert_eq!(
        retry_requests
            .iter()
            .filter(|req| req.url.path().ends_with("/SendMediaGroup"))
            .count(),
        0,
        "retry must not duplicate already-sent Album surface"
    );
    assert_eq!(
        retry_requests
            .iter()
            .filter(|req| req.url.path().ends_with("/SendMessage"))
            .count(),
        1
    );
    let retry_doc_requests: Vec<_> = retry_requests
        .iter()
        .filter(|req| req.url.path().ends_with("/SendDocument"))
        .collect();
    assert_eq!(
        retry_doc_requests.len(),
        1,
        "retry must send only the missing ZIP archive and never duplicate File sends"
    );
    assert!(String::from_utf8_lossy(&retry_doc_requests[0].body).contains(".zip"));

    let done_a = eh_download_queue::Entity::find_by_id(delivery_a.id)
        .one(repo.db())
        .await
        .unwrap()
        .unwrap();
    let done_b = eh_download_queue::Entity::find_by_id(delivery_b.id)
        .one(repo.db())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done_a.status, STATUS_DONE);
    assert!(done_a.media_sent_at.is_some());
    assert!(done_a.telegraph_sent_at.is_some());
    assert!(done_a.archive_sent_at.is_none());
    assert_eq!(done_b.status, STATUS_DONE);
    assert!(done_b.media_sent_at.is_some());
    assert!(done_b.archive_sent_at.is_some());
    assert!(done_b.telegraph_sent_at.is_none());

    let ledger_a = eh_gallery_push_ledger::Entity::find()
        .filter(eh_gallery_push_ledger::Column::ChatId.eq(-100))
        .filter(eh_gallery_push_ledger::Column::Gid.eq(gid as i64))
        .one(repo.db())
        .await
        .unwrap()
        .unwrap();
    assert!(ledger_a.media_sent_at.is_some());
    assert!(ledger_a.telegraph_sent_at.is_some());
    assert!(ledger_a.archive_sent_at.is_none());

    let ledger_b = eh_gallery_push_ledger::Entity::find()
        .filter(eh_gallery_push_ledger::Column::ChatId.eq(-200))
        .filter(eh_gallery_push_ledger::Column::Gid.eq(gid as i64))
        .one(repo.db())
        .await
        .unwrap()
        .unwrap();
    assert!(ledger_b.media_sent_at.is_some());
    assert!(ledger_b.archive_sent_at.is_some());
    assert!(ledger_b.telegraph_sent_at.is_none());

    // Now that all surfaces for all consumers finished, cleanup retires the job and deletes the ZIP.
    let settled_job = job_for_delivery(&repo, &done_a).await;
    assert_eq!(settled_job.status, JOB_STATUS_RETIRED);
    assert_eq!(settled_job.cleanup_status, CLEANUP_STATUS_PENDING);
    assert_eq!(
        run_eh_job_cleanup_maintenance_once(repo.as_ref(), None, 0, false)
            .await
            .unwrap(),
        Some(EhCleanupFinalizeOutcome::CleanRetired)
    );
    assert!(!std::path::Path::new(&shared_zip_path).exists());
}

#[tokio::test]
async fn single_page_gallery_follows_single_photo_and_file_without_telegraph_upload() {
    let repo = Arc::new(tests_helpers::setup_test_db().await.unwrap());
    setup_chat(&repo, -100, true).await;

    let task = repo
        .get_or_create_task(TaskType::Ehentai, "eh:artist:single-page".to_string(), None)
        .await
        .unwrap();
    let sub = repo
        .upsert_subscription(
            -100,
            task.id,
            crate::db::types::TagFilter::default(),
            None,
            crate::db::types::DeliveryPreference::default(),
        )
        .await
        .unwrap();

    let mut cfg = make_config();
    cfg.default_single = vec![SingleDelivery::Photo, SingleDelivery::File];
    cfg.default_multi = vec![MultiDelivery::Zip, MultiDelivery::Telegraph];
    let config = Arc::new(cfg);

    let eh_server = MockServer::start().await;
    let tg_server = MockServer::start().await;
    let temp = tempfile::tempdir().unwrap();
    let gid = 97_202_u64;
    let token = "abcd972020";
    let gallery = EhGallery {
        gid,
        token: token.to_string(),
        title: "Single Page Illustration".to_string(),
        title_jpn: None,
        category: "Image Set".to_string(),
        thumb: "https://ehgt.org/t/97202.jpg".to_string(),
        uploader: "tester".to_string(),
        posted: 1_700_000_200,
        filecount: 1,
        filesize: 512,
        expunged: false,
        rating: 4.8,
        tags: vec!["artist:single-page".to_string()],
    };

    let engine = EhEngine::new(
        Arc::clone(&repo),
        make_eh_client(&eh_server),
        Arc::clone(&config),
        true,
        60,
    );
    engine
        .process_eh_sub_with_slots(&sub, std::slice::from_ref(&gallery), 3)
        .await
        .unwrap();

    let delivery = eh_download_queue::Entity::find()
        .filter(eh_download_queue::Column::ChatId.eq(-100))
        .filter(eh_download_queue::Column::Gid.eq(gid as i64))
        .one(repo.db())
        .await
        .unwrap()
        .unwrap();
    assert!(
        !delivery.telegraph,
        "1-page gallery must not request Telegraph upload"
    );
    let job = job_for_delivery(&repo, &delivery).await;
    assert!(!job.telegraph_required);

    let source_zip = temp.path().join("source-single.zip");
    create_test_zip(&source_zip, 1);
    let download_url = format!("{}/archive/{gid}/0", eh_server.uri());
    mock_archiver(
        &eh_server,
        gid,
        token,
        ArchiverPage {
            keyed: true,
            ..Default::default()
        },
    )
    .await;
    mock_eh_archiver_post(&eh_server, &download_url).await;
    mock_eh_archive_download(
        &eh_server,
        &format!("/archive/{gid}/0"),
        std::fs::read(&source_zip).unwrap(),
    )
    .await;

    EhDownloadWorker::new(
        Arc::clone(&repo),
        make_eh_client(&eh_server),
        Arc::clone(&config),
        temp.path().to_path_buf(),
        Main,
        None,
    )
    .tick()
    .await
    .unwrap();

    let downloaded_job = job_for_delivery(&repo, &delivery).await;
    let shared_zip_path = downloaded_job
        .zip_path
        .clone()
        .expect("downloaded ZIP path");
    assert_eq!(downloaded_job.status, JOB_STATUS_DOWNLOADED);
    assert_eq!(
        downloaded_job.telegraph_status,
        TELEGRAPH_STATUS_NOT_REQUIRED
    );

    // Upload worker must do zero work for a single-page gallery.
    let uploader = Arc::new(ZipFirstMockUploader::default());
    let uploaded = EhUploadWorker::new(
        Arc::clone(&repo),
        make_notifier(&tg_server),
        make_telegraph_client(&tg_server),
        uploader.clone(),
        None,
        None,
        Arc::clone(&config),
    )
    .tick()
    .await
    .unwrap();
    assert!(!uploaded);
    assert_eq!(
        uploader.zip_calls.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert_eq!(
        uploader
            .image_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );

    mock_tg_send_photo(&tg_server, -100).await;
    mock_tg_send_document(&tg_server).await;

    EhPublishWorker::new(
        Arc::clone(&repo),
        make_notifier(&tg_server),
        make_eh_client(&eh_server),
        None,
        Arc::clone(&config),
    )
    .tick(None)
    .await
    .unwrap();

    let requests = tg_server.received_requests().await.unwrap();
    let photo_requests: Vec<_> = requests
        .iter()
        .filter(|req| req.url.path().ends_with("/SendPhoto"))
        .collect();
    let doc_requests: Vec<_> = requests
        .iter()
        .filter(|req| req.url.path().ends_with("/SendDocument"))
        .collect();
    let msg_requests: Vec<_> = requests
        .iter()
        .filter(|req| req.url.path().ends_with("/SendMessage"))
        .collect();
    assert_eq!(photo_requests.len(), 1);
    assert_eq!(doc_requests.len(), 1);
    assert!(msg_requests.is_empty());
    let doc_body = String::from_utf8_lossy(&doc_requests[0].body);
    assert!(doc_body.contains("page000.jpg"));
    assert!(!doc_body.contains(".zip"));

    let done = eh_download_queue::Entity::find_by_id(delivery.id)
        .one(repo.db())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.status, STATUS_DONE);
    assert!(done.media_sent_at.is_some());
    assert!(done.archive_sent_at.is_none());
    assert!(done.telegraph_sent_at.is_none());

    let ledger = eh_gallery_push_ledger::Entity::find()
        .filter(eh_gallery_push_ledger::Column::ChatId.eq(-100))
        .filter(eh_gallery_push_ledger::Column::Gid.eq(gid as i64))
        .one(repo.db())
        .await
        .unwrap()
        .unwrap();
    assert!(ledger.media_sent_at.is_some());
    assert!(ledger.archive_sent_at.is_none());
    assert!(ledger.telegraph_sent_at.is_none());

    assert_eq!(
        run_eh_job_cleanup_maintenance_once(repo.as_ref(), None, 0, true)
            .await
            .unwrap(),
        Some(EhCleanupFinalizeOutcome::CleanRetired)
    );
    assert!(!std::path::Path::new(&shared_zip_path).exists());
}

#[tokio::test]
async fn partial_direct_media_failure_and_timeout_mark_media_sent_without_replaying() {
    struct BodyLossyContains(&'static str);
    impl wiremock::Match for BodyLossyContains {
        fn matches(&self, request: &wiremock::Request) -> bool {
            String::from_utf8_lossy(&request.body).contains(self.0)
        }
    }

    // Case 1: Page 1 succeeds, page 2 fails with HTTP 400 -> media_sent_at is committed,
    // Telegraph still delivers, and page 1 is never replayed.
    let repo = Arc::new(tests_helpers::setup_test_db().await.unwrap());
    setup_chat(&repo, -100, true).await;
    let tg_server = MockServer::start().await;
    let eh_server = MockServer::start().await;
    let temp = tempfile::tempdir().unwrap();
    let zip_path = temp.path().join("partial-media.zip");
    create_test_zip(&zip_path, 2);

    let delivery = repo
        .enqueue_eh_download(
            -100,
            97_301,
            "tok97301",
            "Partial Media",
            true,
            SOURCE_DIRECT,
            &EhGalleryVariant::archive("1280x"),
            None,
            false,
            Some(&crate::db::types::EhDeliveryModes {
                single: Vec::new(),
                multi: vec![MultiDelivery::File, MultiDelivery::Telegraph],
            }),
        )
        .await
        .unwrap()
        .unwrap();
    let job_id = delivery.job_id.unwrap();
    eh_gallery_jobs::Entity::update_many()
        .set(eh_gallery_jobs::ActiveModel {
            status: Set(JOB_STATUS_DOWNLOADED.to_string()),
            zip_path: Set(Some(zip_path.to_str().unwrap().to_string())),
            telegraph_status: Set(TELEGRAPH_STATUS_READY.to_string()),
            telegraph_url: Set(Some("https://telegra.ph/partial-media".to_string())),
            ..Default::default()
        })
        .filter(eh_gallery_jobs::Column::Id.eq(job_id))
        .exec(repo.db())
        .await
        .unwrap();

    Mock::given(method("POST"))
        .and(path("/botfake_token/SendDocument"))
        .and(BodyLossyContains("page000.jpg"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {"message_id": 71, "date": 1700000000, "chat": {"id": -100, "type": "private"}}
        })))
        .expect(1)
        .mount(&tg_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/botfake_token/SendDocument"))
        .and(BodyLossyContains("page001.jpg"))
        .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
            "ok": false,
            "description": "page 2 rejected"
        })))
        .expect(1)
        .mount(&tg_server)
        .await;
    mock_tg_send_message(&tg_server).await;

    let worker = EhPublishWorker::new(
        Arc::clone(&repo),
        make_notifier(&tg_server),
        make_eh_client(&eh_server),
        None,
        Arc::new(make_config()),
    );
    worker.tick(None).await.unwrap();
    tg_server.verify().await;

    let done = eh_download_queue::Entity::find_by_id(delivery.id)
        .one(repo.db())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.status, STATUS_DONE);
    assert!(done.media_sent_at.is_some());
    assert!(done.telegraph_sent_at.is_some());

    // Case 2: Page 1 succeeds, page 2 stalls past publish_timeout_sec -> timeout recovery
    // marks media sent and finishes the delivery without replaying page 1.
    let tg_timeout_server = MockServer::start().await;
    let delivery_timeout = repo
        .enqueue_eh_download(
            -100,
            97_302,
            "tok97302",
            "Timeout Media",
            false,
            SOURCE_DIRECT,
            &EhGalleryVariant::archive("1280x"),
            None,
            false,
            Some(&crate::db::types::EhDeliveryModes {
                single: Vec::new(),
                multi: vec![MultiDelivery::File],
            }),
        )
        .await
        .unwrap()
        .unwrap();
    let timeout_job_id = delivery_timeout.job_id.unwrap();
    eh_gallery_jobs::Entity::update_many()
        .set(eh_gallery_jobs::ActiveModel {
            status: Set(JOB_STATUS_DOWNLOADED.to_string()),
            zip_path: Set(Some(zip_path.to_str().unwrap().to_string())),
            ..Default::default()
        })
        .filter(eh_gallery_jobs::Column::Id.eq(timeout_job_id))
        .exec(repo.db())
        .await
        .unwrap();

    Mock::given(method("POST"))
        .and(path("/botfake_token/SendDocument"))
        .and(BodyLossyContains("page000.jpg"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {"message_id": 72, "date": 1700000000, "chat": {"id": -100, "type": "private"}}
        })))
        .expect(1)
        .mount(&tg_timeout_server)
        .await;
    let page2_received = Arc::new(tokio::sync::Notify::new());
    let notify = Arc::clone(&page2_received);
    Mock::given(method("POST"))
        .and(path("/botfake_token/SendDocument"))
        .and(BodyLossyContains("page001.jpg"))
        .respond_with(move |_: &wiremock::Request| {
            notify.notify_one();
            ResponseTemplate::new(200).set_delay(Duration::from_secs(3600))
        })
        .expect(1)
        .mount(&tg_timeout_server)
        .await;

    let mut cfg = make_config();
    cfg.publish_concurrency = 1;
    cfg.publish_timeout_sec = 5;
    let timeout_worker = EhPublishWorker::new(
        Arc::clone(&repo),
        make_notifier(&tg_timeout_server),
        make_eh_client(&eh_server),
        None,
        Arc::new(cfg),
    );
    let tick = tokio::spawn(async move { timeout_worker.tick(None).await });
    tokio::time::timeout(Duration::from_secs(5), page2_received.notified())
        .await
        .unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(5)).await;
    tokio::time::resume();
    let err = tokio::time::timeout(Duration::from_secs(10), tick)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(format!("{err:#}").contains("timed out"));
    tg_timeout_server.verify().await;

    let finished = eh_download_queue::Entity::find_by_id(delivery_timeout.id)
        .one(repo.db())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(finished.status, STATUS_DONE);
    assert!(finished.media_sent_at.is_some());
}
