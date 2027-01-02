use sea_orm::{ConnectionTrait, FromQueryResult, Statement, TransactionTrait};
use sea_orm_migration::prelude::*;
use serde_json::{Map, Value};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(Debug, FromQueryResult)]
struct PixivTagSettingRow {
    subscription_id: i32,
    min_bookmarks: Option<i64>,
    min_views: Option<i64>,
    min_bookmark_rate: Option<f64>,
    max_pages: Option<i64>,
}

#[derive(Debug, FromQueryResult)]
struct LegacyFilterRow {
    id: i32,
    raw_filter: String,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        let backend = db.get_database_backend();
        let txn = db.begin().await?;

        // Alter `subscriptions` in place so primary keys stay stable and
        // `ON DELETE CASCADE` on `pixiv_tag_deliveries` is never triggered.
        txn.execute_unprepared("ALTER TABLE subscriptions ADD COLUMN filter_config JSON")
            .await?;
        txn.execute_unprepared(
            "ALTER TABLE subscriptions ADD COLUMN delivery JSON NOT NULL DEFAULT '{}'",
        )
        .await?;

        // (a) Migrate `pixiv_tag_settings` rows into `subscriptions.filter_config`.
        let pixiv_tag_rows = PixivTagSettingRow::find_by_statement(Statement::from_string(
            backend,
            "SELECT subscription_id, min_bookmarks, min_views, min_bookmark_rate, max_pages \
             FROM pixiv_tag_settings",
        ))
        .all(&txn)
        .await?;

        for row in pixiv_tag_rows {
            let mut filter = Map::new();
            if let Some(v) = row.min_bookmarks {
                filter.insert("min_bookmarks".to_string(), Value::from(v));
            }
            if let Some(v) = row.min_views {
                filter.insert("min_views".to_string(), Value::from(v));
            }
            if let Some(v) = row.min_bookmark_rate {
                let num = serde_json::Number::from_f64(v).ok_or_else(|| {
                    DbErr::Custom(format!(
                        "Invalid non-finite min_bookmark_rate for subscription {}",
                        row.subscription_id
                    ))
                })?;
                filter.insert("min_bookmark_rate".to_string(), Value::Number(num));
            }
            if let Some(v) = row.max_pages {
                filter.insert("max_pages".to_string(), Value::from(v));
            }

            let payload = serde_json::json!({
                "type": "pixiv_tag",
                "filter": Value::Object(filter),
            });
            txn.execute(Statement::from_sql_and_values(
                backend,
                "UPDATE subscriptions SET filter_config = ? WHERE id = ?",
                [payload.to_string().into(), row.subscription_id.into()],
            ))
            .await?;
        }

        // (b) Migrate non-empty `subscriptions.booru_filter` into `filter_config`.
        let booru_rows = LegacyFilterRow::find_by_statement(Statement::from_string(
            backend,
            "SELECT id, CAST(booru_filter AS TEXT) AS raw_filter \
             FROM subscriptions WHERE booru_filter IS NOT NULL",
        ))
        .all(&txn)
        .await?;

        for row in booru_rows {
            if let Some(payload) = convert_booru_filter(row.id, &row.raw_filter)? {
                txn.execute(Statement::from_sql_and_values(
                    backend,
                    "UPDATE subscriptions SET filter_config = ? WHERE id = ?",
                    [payload.to_string().into(), row.id.into()],
                ))
                .await?;
            }
        }

        // (c) Split `subscriptions.eh_filter` into `filter_config` and `delivery`.
        let eh_rows = LegacyFilterRow::find_by_statement(Statement::from_string(
            backend,
            "SELECT id, CAST(eh_filter AS TEXT) AS raw_filter \
             FROM subscriptions WHERE eh_filter IS NOT NULL",
        ))
        .all(&txn)
        .await?;

        for row in eh_rows {
            let (filter_config, add_telegraph) = convert_eh_filter(row.id, &row.raw_filter)?;
            match (filter_config, add_telegraph) {
                (Some(payload), true) => {
                    txn.execute(Statement::from_sql_and_values(
                        backend,
                        r#"UPDATE subscriptions SET filter_config = ?, delivery = '{"add_telegraph":true}' WHERE id = ?"#,
                        [payload.to_string().into(), row.id.into()],
                    ))
                    .await?;
                }
                (Some(payload), false) => {
                    txn.execute(Statement::from_sql_and_values(
                        backend,
                        "UPDATE subscriptions SET filter_config = ? WHERE id = ?",
                        [payload.to_string().into(), row.id.into()],
                    ))
                    .await?;
                }
                (None, true) => {
                    txn.execute(Statement::from_sql_and_values(
                        backend,
                        r#"UPDATE subscriptions SET delivery = '{"add_telegraph":true}' WHERE id = ?"#,
                        [row.id.into()],
                    ))
                    .await?;
                }
                (None, false) => {}
            }
        }

        // (d) Remove dead legacy `booru_pool` tasks and their subscriptions.
        txn.execute_unprepared(
            "DELETE FROM subscriptions WHERE task_id IN (SELECT id FROM tasks WHERE type = 'booru_pool')",
        )
        .await?;
        txn.execute_unprepared("DELETE FROM tasks WHERE type = 'booru_pool'")
            .await?;

        // (e) Drop legacy filter table and columns.
        txn.execute_unprepared("DROP TABLE pixiv_tag_settings")
            .await?;
        txn.execute_unprepared("ALTER TABLE subscriptions DROP COLUMN booru_filter")
            .await?;
        txn.execute_unprepared("ALTER TABLE subscriptions DROP COLUMN eh_filter")
            .await?;

        txn.commit().await
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Custom(
            "Unified subscription model migration is irreversible".to_string(),
        ))
    }
}

fn convert_booru_filter(sub_id: i32, raw: &str) -> Result<Option<Value>, DbErr> {
    let parsed: Value = serde_json::from_str(raw).map_err(|err| {
        DbErr::Custom(format!(
            "Failed to parse subscriptions.booru_filter for subscription {sub_id}: {err}"
        ))
    })?;
    if Value::is_null(&parsed) {
        return Ok(None);
    }
    let obj = parsed.as_object().ok_or_else(|| {
        DbErr::Custom(format!(
            "Expected JSON object in subscriptions.booru_filter for subscription {sub_id}"
        ))
    })?;

    let mut filter = Map::new();
    if let Some(v) = obj.get("score_min").filter(|v| !v.is_null()) {
        filter.insert("score_min".to_string(), v.clone());
    }
    if let Some(v) = obj.get("fav_count_min").filter(|v| !v.is_null()) {
        filter.insert("fav_count_min".to_string(), v.clone());
    }
    if let Some(ratings) = obj
        .get("allowed_ratings")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
    {
        filter.insert("allowed_ratings".to_string(), Value::Array(ratings.clone()));
    }

    if filter.is_empty() {
        return Ok(None);
    }

    Ok(Some(serde_json::json!({
        "type": "booru",
        "filter": Value::Object(filter),
    })))
}

fn convert_eh_filter(sub_id: i32, raw: &str) -> Result<(Option<Value>, bool), DbErr> {
    let parsed: Value = serde_json::from_str(raw).map_err(|err| {
        DbErr::Custom(format!(
            "Failed to parse subscriptions.eh_filter for subscription {sub_id}: {err}"
        ))
    })?;
    if Value::is_null(&parsed) {
        return Ok((None, false));
    }
    let obj = parsed.as_object().ok_or_else(|| {
        DbErr::Custom(format!(
            "Expected JSON object in subscriptions.eh_filter for subscription {sub_id}"
        ))
    })?;

    let add_telegraph = obj
        .get("telegraph")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut filter = Map::new();
    if let Some(v) = obj.get("min_rating").filter(|v| !v.is_null()) {
        filter.insert("min_rating".to_string(), v.clone());
        if obj
            .get("min_rating_strict")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            filter.insert("min_rating_strict".to_string(), Value::Bool(true));
        }
    }
    if let Some(v) = obj.get("min_pages").filter(|v| !v.is_null()) {
        filter.insert("min_pages".to_string(), v.clone());
    }
    if let Some(v) = obj.get("max_pages").filter(|v| !v.is_null()) {
        filter.insert("max_pages".to_string(), v.clone());
    }

    let filter_config = (!filter.is_empty()).then(|| {
        serde_json::json!({
            "type": "ehentai",
            "filter": Value::Object(filter),
        })
    });

    Ok((filter_config, add_telegraph))
}

#[cfg(test)]
mod tests {
    use crate::Migrator;
    use sea_orm::{ConnectionTrait, Database, DbBackend, FromQueryResult, Statement};
    use sea_orm_migration::MigratorTrait;
    use serde_json::{json, Value};

    #[derive(Debug, FromQueryResult)]
    struct MigratedSubRow {
        id: i32,
        task_id: i32,
        filter_tags: String,
        latest_data: Option<String>,
        filter_config: Option<String>,
        delivery: String,
    }

    #[derive(Debug, FromQueryResult)]
    struct ColumnNameRow {
        name: String,
    }

    #[derive(Debug, FromQueryResult)]
    struct CountRow {
        cnt: i64,
    }

    fn migrations_before_unified() -> u32 {
        let pos = Migrator::migrations()
            .iter()
            .position(|m| m.name() == "m20270102_000000_unified_subscription_model")
            .expect("unified migration must be registered");
        u32::try_from(pos).unwrap()
    }

    async fn setup_pre_v1_db() -> sea_orm::DatabaseConnection {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.execute_unprepared("PRAGMA foreign_keys = ON")
            .await
            .unwrap();
        Migrator::up(&db, Some(migrations_before_unified()))
            .await
            .unwrap();
        db.execute_unprepared("INSERT INTO chats (id, type, enabled) VALUES (1001, 'private', 1);")
            .await
            .unwrap();
        db
    }

    fn parse_json(raw: &str) -> Value {
        serde_json::from_str(raw).expect("valid JSON")
    }

    #[tokio::test]
    async fn migrates_all_subscription_types_losslessly_and_preserves_cascaded_deliveries() {
        let db = setup_pre_v1_db().await;

        db.execute_unprepared(
            r#"
            INSERT INTO tasks (id, type, value, next_poll_at) VALUES
                (1, 'author', '123456', CURRENT_TIMESTAMP),
                (2, 'pixiv_tag', '原神', CURRENT_TIMESTAMP),
                (3, 'pixiv_tag', 'blue archive', CURRENT_TIMESTAMP),
                (4, 'booru_tag', 'yandere:landscape|f=sr', CURRENT_TIMESTAMP),
                (5, 'booru_ranking', 'yandere:day', CURRENT_TIMESTAMP),
                (6, 'booru_pool', 'yandere:999', CURRENT_TIMESTAMP),
                (7, 'ehentai', 'female:elf|r4.5', CURRENT_TIMESTAMP),
                (8, 'ehentai', 'artist:foo', CURRENT_TIMESTAMP),
                (9, 'ehentai', 'parody:touhou|rgt4.2p20P100', CURRENT_TIMESTAMP),
                (10, 'ehentai', 'language:chinese', CURRENT_TIMESTAMP);

            INSERT INTO subscriptions (id, chat_id, task_id, filter_tags, latest_data, booru_filter, eh_filter) VALUES
                (10, 1001, 1, '{"include":["foo"],"exclude":[]}', '{"type":"Author","state":{"last_illust_id":42}}', NULL, NULL),
                (20, 1001, 2, '{"include":[],"exclude":["AI生成"]}', NULL, NULL, NULL),
                (21, 1001, 3, '{"include":[],"exclude":[]}', NULL, NULL, NULL),
                (30, 1001, 4, '{"include":[],"exclude":[]}', NULL, '{"score_min":50,"fav_count_min":100,"allowed_ratings":["safe","general"]}', NULL),
                (31, 1001, 5, '{"include":[],"exclude":[]}', NULL, '{"score_min":null,"fav_count_min":null,"allowed_ratings":[]}', NULL),
                (32, 1001, 6, '{"include":[],"exclude":[]}', NULL, '{"score_min":10}', NULL),
                (40, 1001, 7, '{"include":[],"exclude":[]}', NULL, NULL, '{"min_rating":4.5,"min_rating_strict":false,"telegraph":false}'),
                (41, 1001, 8, '{"include":[],"exclude":[]}', NULL, NULL, '{"min_rating_strict":false,"telegraph":true}'),
                (42, 1001, 9, '{"include":[],"exclude":[]}', NULL, NULL, '{"min_rating":4.2,"min_rating_strict":true,"min_pages":20,"max_pages":100,"telegraph":true}'),
                (43, 1001, 10, '{"include":[],"exclude":[]}', NULL, NULL, '{"min_rating_strict":false,"telegraph":false}');

            INSERT INTO pixiv_tag_settings (subscription_id, min_bookmarks, min_views, min_bookmark_rate, max_pages) VALUES
                (20, NULL, 3000, 0.15, 10),
                (21, 500, 10000, NULL, NULL);

            INSERT INTO pixiv_tag_deliveries (subscription_id, illust_id, illust, attempts, next_attempt_at, done) VALUES
                (20, 888001, '{"id":888001}', 1, 1700000000, 0),
                (21, 888002, '{"id":888002}', 0, 1700000100, 1);
            "#,
        )
        .await
        .unwrap();

        Migrator::up(&db, None).await.unwrap();

        // Schema checks: legacy table & columns are gone, new columns exist.
        let legacy_table = CountRow::find_by_statement(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT COUNT(*) AS cnt FROM sqlite_master WHERE type = 'table' AND name = 'pixiv_tag_settings'",
        ))
        .one(&db)
        .await
        .unwrap()
        .unwrap();
        assert_eq!(legacy_table.cnt, 0);

        let cols: Vec<String> = ColumnNameRow::find_by_statement(Statement::from_string(
            DbBackend::Sqlite,
            "PRAGMA table_info(subscriptions)",
        ))
        .all(&db)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.name)
        .collect();
        assert!(cols.iter().any(|c| c == "filter_config"));
        assert!(cols.iter().any(|c| c == "delivery"));
        assert!(!cols.iter().any(|c| c == "booru_filter"));
        assert!(!cols.iter().any(|c| c == "eh_filter"));

        // `booru_pool` tasks and their subscriptions were removed.
        let pool_tasks = CountRow::find_by_statement(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT COUNT(*) AS cnt FROM tasks WHERE type = 'booru_pool'",
        ))
        .one(&db)
        .await
        .unwrap()
        .unwrap();
        assert_eq!(pool_tasks.cnt, 0);

        // `pixiv_tag_deliveries` must survive intact (proves no table rebuild / CASCADE).
        let deliveries = CountRow::find_by_statement(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT COUNT(*) AS cnt FROM pixiv_tag_deliveries WHERE subscription_id IN (20, 21)",
        ))
        .one(&db)
        .await
        .unwrap()
        .unwrap();
        assert_eq!(deliveries.cnt, 2);

        let subs = MigratedSubRow::find_by_statement(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT id, task_id, CAST(filter_tags AS TEXT) AS filter_tags, \
                    CAST(latest_data AS TEXT) AS latest_data, \
                    CAST(filter_config AS TEXT) AS filter_config, \
                    CAST(delivery AS TEXT) AS delivery \
             FROM subscriptions ORDER BY id",
        ))
        .all(&db)
        .await
        .unwrap();

        let ids: Vec<i32> = subs.iter().map(|s| s.id).collect();
        assert_eq!(ids, vec![10, 20, 21, 30, 31, 40, 41, 42, 43]);

        let by_id = |id: i32| subs.iter().find(|s| s.id == id).unwrap();

        // Author: untouched id/filter_tags/latest_data, NULL filter_config, '{}' delivery.
        let author = by_id(10);
        assert_eq!(author.task_id, 1);
        assert_eq!(
            parse_json(&author.filter_tags),
            json!({"include":["foo"],"exclude":[]})
        );
        assert_eq!(
            parse_json(author.latest_data.as_deref().unwrap()),
            json!({"type":"Author","state":{"last_illust_id":42}})
        );
        assert!(author.filter_config.is_none());
        assert_eq!(parse_json(&author.delivery), json!({}));

        // Pixiv tag: NULL fields omitted, non-null preserved.
        assert_eq!(
            parse_json(by_id(20).filter_config.as_deref().unwrap()),
            json!({
                "type": "pixiv_tag",
                "filter": {
                    "min_views": 3000,
                    "min_bookmark_rate": 0.15,
                    "max_pages": 10
                }
            })
        );
        assert_eq!(parse_json(&by_id(20).delivery), json!({}));

        assert_eq!(
            parse_json(by_id(21).filter_config.as_deref().unwrap()),
            json!({
                "type": "pixiv_tag",
                "filter": {
                    "min_bookmarks": 500,
                    "min_views": 10000
                }
            })
        );

        // Booru: non-empty migrated, empty-equivalent object left NULL.
        assert_eq!(
            parse_json(by_id(30).filter_config.as_deref().unwrap()),
            json!({
                "type": "booru",
                "filter": {
                    "score_min": 50,
                    "fav_count_min": 100,
                    "allowed_ratings": ["safe", "general"]
                }
            })
        );
        assert_eq!(parse_json(&by_id(30).delivery), json!({}));
        assert!(by_id(31).filter_config.is_none());
        assert_eq!(parse_json(&by_id(31).delivery), json!({}));

        // EH (40): non-strict rating, no telegraph -> omits min_rating_strict and telegraph.
        assert_eq!(
            parse_json(by_id(40).filter_config.as_deref().unwrap()),
            json!({
                "type": "ehentai",
                "filter": {
                    "min_rating": 4.5
                }
            })
        );
        assert_eq!(parse_json(&by_id(40).delivery), json!({}));

        // EH (41): telegraph-only -> filter_config NULL, delivery {"add_telegraph":true}.
        assert!(by_id(41).filter_config.is_none());
        assert_eq!(
            parse_json(&by_id(41).delivery),
            json!({"add_telegraph": true})
        );

        // EH (42): strict rating + pages + telegraph -> both columns populated cleanly.
        assert_eq!(
            parse_json(by_id(42).filter_config.as_deref().unwrap()),
            json!({
                "type": "ehentai",
                "filter": {
                    "min_rating": 4.2,
                    "min_rating_strict": true,
                    "min_pages": 20,
                    "max_pages": 100
                }
            })
        );
        assert_eq!(
            parse_json(&by_id(42).delivery),
            json!({"add_telegraph": true})
        );

        // EH (43): empty filter + telegraph=false -> NULL filter_config, '{}' delivery.
        assert!(by_id(43).filter_config.is_none());
        assert_eq!(parse_json(&by_id(43).delivery), json!({}));
    }

    #[tokio::test]
    async fn rolls_back_entire_migration_when_legacy_filter_json_is_malformed() {
        let db = setup_pre_v1_db().await;

        db.execute_unprepared(
            r#"
            INSERT INTO tasks (id, type, value, next_poll_at) VALUES
                (1, 'ehentai', 'artist:broken', CURRENT_TIMESTAMP),
                (2, 'booru_pool', 'yandere:123', CURRENT_TIMESTAMP);
            INSERT INTO subscriptions (id, chat_id, task_id, eh_filter) VALUES
                (10, 1001, 1, '{not-valid-json'),
                (11, 1001, 2, NULL);
            "#,
        )
        .await
        .unwrap();

        let err = Migrator::up(&db, None).await.unwrap_err();
        assert!(err.to_string().contains("eh_filter"));

        // Transaction rolled back: legacy schema and rows are completely untouched.
        let cols: Vec<String> = ColumnNameRow::find_by_statement(Statement::from_string(
            DbBackend::Sqlite,
            "PRAGMA table_info(subscriptions)",
        ))
        .all(&db)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.name)
        .collect();
        assert!(cols.iter().any(|c| c == "booru_filter"));
        assert!(cols.iter().any(|c| c == "eh_filter"));
        assert!(!cols.iter().any(|c| c == "filter_config"));
        assert!(!cols.iter().any(|c| c == "delivery"));

        let legacy_table = CountRow::find_by_statement(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT COUNT(*) AS cnt FROM sqlite_master WHERE type = 'table' AND name = 'pixiv_tag_settings'",
        ))
        .one(&db)
        .await
        .unwrap()
        .unwrap();
        assert_eq!(legacy_table.cnt, 1);

        let pool_tasks = CountRow::find_by_statement(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT COUNT(*) AS cnt FROM tasks WHERE type = 'booru_pool'",
        ))
        .one(&db)
        .await
        .unwrap()
        .unwrap();
        assert_eq!(pool_tasks.cnt, 1);
    }
}
