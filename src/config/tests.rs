use super::migrate_cli::{backup_path_for, migrate_file, OutputMode};
use super::{Config, ImageSize, MultiDelivery, SingleDelivery};
use std::collections::HashMap;
use tempfile::tempdir;

fn env_map(pairs: &[(&str, &str)]) -> Option<HashMap<String, String>> {
    Some(
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect(),
    )
}

#[test]
fn legacy_v0_translation_preserves_cone_telegraph_behavior_and_defaults() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("config.toml");
    // No [pixiv] refresh_token and no [telegraph] section, mimicking a v0.x EH-only
    // deployment with upload_telegraph = true and legacy scheduler/content keys.
    std::fs::write(
        &path,
        r#"
[telegram]
bot_token = "123456:TEST_TOKEN"

[database]
url = "sqlite::memory:"

[scheduler]
min_task_interval_sec = 3600
max_task_interval_sec = 5400
ranking_execution_time = "20:30"
author_name_update_time = "22:15"
pixiv_tag_window_days = 14
pixiv_tag_scan_target_hours = 6
pixiv_tag_scan_pages = 5
pixiv_tag_scan_min_interval_minutes = 10
pixiv_tag_scan_max_interval_minutes = 720
collection_max_retry_count = 4

[content]
image_size = "original"
download_original_threshold = 5

[ehentai]
send_archive = false
upload_telegraph = true
max_retry_count = 2
"#,
    )
    .unwrap();

    let (cfg, warnings) = Config::load_from(Some(&path), env_map(&[])).unwrap();
    // Creating [pixiv] for migrated scheduler/content keys must NOT enable Pixiv without a token.
    assert!(!cfg.pixiv.is_enabled());
    assert_eq!(cfg.pixiv.image_size, ImageSize::Original);
    assert_eq!(cfg.pixiv.min_interval_sec, 3600);
    assert_eq!(cfg.pixiv.max_interval_sec, 5400);
    assert_eq!(cfg.pixiv.ranking_execution_time, "20:30");
    assert_eq!(cfg.pixiv.author_name_update_time, "22:15");
    assert_eq!(cfg.pixiv.tag_window_days, 14);
    assert_eq!(cfg.pixiv.tag_scan_target_hours, 6);
    assert_eq!(cfg.pixiv.tag_scan_pages, 5);
    assert_eq!(cfg.pixiv.tag_scan_min_interval_minutes, 10);
    assert_eq!(cfg.pixiv.tag_scan_max_interval_minutes, 720);
    assert_eq!(cfg.scheduler.export_max_retry_count, 4);
    // Emptying [content] of legacy keys must still preserve default sensitive_tags.
    assert_eq!(cfg.content.sensitive_tags, vec!["R-18", "R-18G", "NSFW"]);
    // send_archive=false + upload_telegraph=true -> ["telegraph"] + auto_create_account=true.
    assert_eq!(cfg.ehentai.default_multi, vec![MultiDelivery::Telegraph]);
    assert!(!cfg.ehentai.default_sends_archive());
    assert!(cfg.ehentai.default_uploads_telegraph());
    assert!(cfg.telegraph.auto_create_account);
    assert!(warnings
        .iter()
        .any(|w| w.contains("download_original_threshold")));
    assert!(warnings.iter().any(|w| w.contains("auto_create_account")));

    // Legacy ehentai.telegraph_access_token maps to [telegraph].access_token without enabling auto_create_account.
    let token_path = dir.path().join("with_legacy_token.toml");
    std::fs::write(
        &token_path,
        r#"
[telegram]
bot_token = "123456:TEST_TOKEN"
[database]
url = "sqlite::memory:"
[ehentai]
upload_telegraph = true
telegraph_access_token = "legacy_tok"
max_retry_count = 3
"#,
    )
    .unwrap();
    let (cfg, _) = Config::load_from(Some(&token_path), env_map(&[])).unwrap();
    assert_eq!(cfg.telegraph.access_token(), Some("legacy_tok"));
    assert!(!cfg.telegraph.auto_create_account);
    assert_eq!(
        cfg.ehentai.default_multi,
        vec![MultiDelivery::Zip, MultiDelivery::Telegraph]
    );
    // export_max_retry_count is independent of ehentai.max_retry_count.
    assert_eq!(cfg.scheduler.export_max_retry_count, 10);

    // Explicit telegraph.auto_create_account = false must NOT be overwritten by legacy upload_telegraph = true.
    let explicit_false = dir.path().join("explicit_false.toml");
    std::fs::write(
        &explicit_false,
        r#"
[telegram]
bot_token = "123456:TEST_TOKEN"
[database]
url = "sqlite::memory:"
[ehentai]
upload_telegraph = true
[telegraph]
auto_create_account = false
"#,
    )
    .unwrap();
    let (cfg, _) = Config::load_from(Some(&explicit_false), env_map(&[])).unwrap();
    assert!(!cfg.telegraph.auto_create_account);

    // Legacy send_archive = false without upload_telegraph = true must fail rather than producing empty default_multi.
    let empty_eh = dir.path().join("empty_eh.toml");
    std::fs::write(
        &empty_eh,
        r#"
[telegram]
bot_token = "123456:TEST_TOKEN"
[database]
url = "sqlite::memory:"
[ehentai]
send_archive = false
"#,
    )
    .unwrap();
    assert!(Config::load_from(Some(&empty_eh), env_map(&[])).is_err());
}

#[test]
fn legacy_v0_rejects_conflicts_and_handles_env_precedence() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        r#"
[telegram]
bot_token = "123456:TEST_TOKEN"
[database]
url = "sqlite::memory:"
[scheduler]
min_task_interval_sec = 3600
"#,
    )
    .unwrap();

    // Same legacy key overridden by env takes env value without conflict.
    let (cfg, warnings) = Config::load_from(
        Some(&path),
        env_map(&[("PIX__SCHEDULER__MIN_TASK_INTERVAL_SEC", "5400")]),
    )
    .unwrap();
    assert_eq!(cfg.pixiv.min_interval_sec, 5400);
    assert!(!warnings.is_empty());

    // Matching legacy TOML int and v1 env string must not falsely conflict.
    let (cfg, warnings) = Config::load_from(
        Some(&path),
        env_map(&[("PIX__PIXIV__MIN_INTERVAL_SEC", "3600")]),
    )
    .unwrap();
    assert_eq!(cfg.pixiv.min_interval_sec, 3600);
    assert!(!warnings.is_empty());

    // Conflicting legacy TOML key and v1 env key must error instead of silently picking one.
    let err = Config::load_from(
        Some(&path),
        env_map(&[("PIX__PIXIV__MIN_INTERVAL_SEC", "7200")]),
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("Conflicting configuration"),
        "unexpected error: {err:#}"
    );

    // Conflicting legacy send_archive/upload_telegraph vs ehentai.default_multi must error.
    let eh_conflict = dir.path().join("eh_conflict.toml");
    std::fs::write(
        &eh_conflict,
        r#"
[telegram]
bot_token = "123456:TEST_TOKEN"
[database]
url = "sqlite::memory:"
[ehentai]
upload_telegraph = true
default_multi = ["zip"]
"#,
    )
    .unwrap();
    let err = Config::load_from(Some(&eh_conflict), env_map(&[])).unwrap_err();
    assert!(
        err.to_string().contains("Conflicting configuration"),
        "unexpected error: {err:#}"
    );

    // Comma-separated list env vars parse delivery lists without splitting commas in unrelated secrets.
    let (cfg, _) = Config::load_from(
        None,
        env_map(&[
            ("PIX__TELEGRAM__BOT_TOKEN", "secret,with,commas"),
            ("PIX__DATABASE__URL", "sqlite::memory:"),
            ("PIX__EHENTAI__IPB_MEMBER_ID", "12345"),
            ("PIX__EHENTAI__DEFAULT_MULTI", "telegraph,zip,telegraph"),
            ("PIX__PIXIV__DEFAULT_SINGLE", "file,photo,file"),
        ]),
    )
    .unwrap();
    assert_eq!(cfg.telegram.bot_token, "secret,with,commas");
    assert_eq!(cfg.ehentai.ipb_member_id.as_deref(), Some("12345"));
    assert_eq!(
        cfg.ehentai.default_multi,
        vec![MultiDelivery::Telegraph, MultiDelivery::Zip]
    );
    assert_eq!(
        cfg.pixiv.default_single,
        vec![SingleDelivery::File, SingleDelivery::Photo]
    );
}

#[test]
fn migrate_cli_round_trips_through_config_load_and_preserves_comments_and_backup() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let original = r#"# Top deployment comment
[telegram]
bot_token = "123456:REAL_SECRET_PLACEHOLDER"

[database]
url = "sqlite::memory:"

[scheduler]
tick_interval_sec = 45
# Keep author interval comment
min_task_interval_sec = 1800
max_task_interval_sec = 3600
ranking_execution_time = "18:00"
author_name_update_time = "23:00"
pixiv_tag_window_days = 10
pixiv_tag_scan_target_hours = 8
pixiv_tag_scan_pages = 4
pixiv_tag_scan_min_interval_minutes = 15
pixiv_tag_scan_max_interval_minutes = 600
collection_max_retry_count = 6

[content]
sensitive_tags = ["R-18", "Custom"]
image_size = "square_medium" # inline image_size comment
download_original_threshold = 3

[ehentai]
# Keep EH cookie comment
ipb_member_id = "99999"
send_archive = true
upload_telegraph = true
"#;
    std::fs::write(&path, original).unwrap();

    let (before_cfg, before_warnings) = Config::load_from(Some(&path), env_map(&[])).unwrap();
    assert!(!before_warnings.is_empty());

    let (report, _) = migrate_file(&path, &OutputMode::InPlace).unwrap();
    assert!(report.has_changes());

    let backup_path = backup_path_for(&path);
    assert_eq!(std::fs::read_to_string(&backup_path).unwrap(), original);

    let migrated_text = std::fs::read_to_string(&path).unwrap();
    assert!(migrated_text.contains("# Top deployment comment"));
    assert!(migrated_text.contains("# Keep EH cookie comment"));
    assert!(migrated_text.contains("123456:REAL_SECRET_PLACEHOLDER"));
    assert!(migrated_text.contains("ipb_member_id = \"99999\""));

    let (after_cfg, after_warnings) = Config::load_from(Some(&path), env_map(&[])).unwrap();
    assert!(
        after_warnings.is_empty(),
        "migrated config must load with zero legacy warnings, got: {after_warnings:?}"
    );
    assert_eq!(after_cfg.pixiv.image_size, before_cfg.pixiv.image_size);
    assert_eq!(
        after_cfg.pixiv.min_interval_sec,
        before_cfg.pixiv.min_interval_sec
    );
    assert_eq!(
        after_cfg.pixiv.max_interval_sec,
        before_cfg.pixiv.max_interval_sec
    );
    assert_eq!(
        after_cfg.pixiv.ranking_execution_time,
        before_cfg.pixiv.ranking_execution_time
    );
    assert_eq!(
        after_cfg.pixiv.author_name_update_time,
        before_cfg.pixiv.author_name_update_time
    );
    assert_eq!(
        after_cfg.pixiv.tag_window_days,
        before_cfg.pixiv.tag_window_days
    );
    assert_eq!(
        after_cfg.scheduler.export_max_retry_count,
        before_cfg.scheduler.export_max_retry_count
    );
    assert_eq!(
        after_cfg.content.sensitive_tags,
        before_cfg.content.sensitive_tags
    );
    assert_eq!(
        after_cfg.ehentai.default_multi,
        before_cfg.ehentai.default_multi
    );
    assert_eq!(
        after_cfg.telegraph.auto_create_account,
        before_cfg.telegraph.auto_create_account
    );

    // Re-running --in-place on an already migrated file must be a no-op and preserve original .bak.
    let (second_report, _) = migrate_file(&path, &OutputMode::InPlace).unwrap();
    assert!(!second_report.has_changes());
    assert_eq!(std::fs::read_to_string(&backup_path).unwrap(), original);
}

#[test]
fn config_validation_rejects_empty_delivery_and_invalid_booru_site_names() {
    let dir = tempdir().unwrap();

    for (name, toml) in [
        (
            "empty_pixiv_single",
            r#"
[telegram]
bot_token = "t"
[database]
url = "sqlite::memory:"
[pixiv]
default_single = []
"#,
        ),
        (
            "booru_site_colon",
            r#"
[telegram]
bot_token = "t"
[database]
url = "sqlite::memory:"
[[booru.sites]]
name = "bad:site"
engine_type = "moebooru"
base_url = "https://example.test"
"#,
        ),
        (
            "booru_site_space",
            r#"
[telegram]
bot_token = "t"
[database]
url = "sqlite::memory:"
[[booru.sites]]
name = "bad site"
engine_type = "moebooru"
base_url = "https://example.test"
"#,
        ),
        (
            "booru_site_equals",
            r#"
[telegram]
bot_token = "t"
[database]
url = "sqlite::memory:"
[[booru.sites]]
name = "bad=site"
engine_type = "moebooru"
base_url = "https://example.test"
"#,
        ),
        (
            "booru_site_duplicate_ci",
            r#"
[telegram]
bot_token = "t"
[database]
url = "sqlite::memory:"
[[booru.sites]]
name = "Yandere"
engine_type = "moebooru"
base_url = "https://example.test"
[[booru.sites]]
name = "yandere"
engine_type = "moebooru"
base_url = "https://example2.test"
"#,
        ),
    ] {
        let path = dir.path().join(format!("{name}.toml"));
        std::fs::write(&path, toml).unwrap();
        assert!(
            Config::load_from(Some(&path), env_map(&[])).is_err(),
            "expected validation error for {name}"
        );
    }
}
