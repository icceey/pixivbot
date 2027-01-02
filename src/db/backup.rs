//! Pre-v1 SQLite hot backup via `VACUUM INTO`.

use anyhow::{bail, Context, Result};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, FromQueryResult, Statement};
use std::path::{Path, PathBuf};
use tracing::{info, warn};

const BACKUP_SUFFIX: &str = ".pre-v1.bak";
const BACKUP_TMP_SUFFIX: &str = ".pre-v1.bak.tmp";

#[derive(Debug, FromQueryResult)]
struct TableInfoRow {
    name: String,
}

/// Creates a transactionally consistent pre-v1 SQLite backup (`<db_path>.pre-v1.bak`)
/// using SQLite's native `VACUUM INTO` before the v1 schema migration runs.
///
/// Returns:
/// - `Ok(Some(backup_path))` when a new backup file was created.
/// - `Ok(None)` when skipped (non-file / `:memory:` URL, non-SQLite backend,
///   fresh or already-migrated schema, or backup file already exists).
pub async fn backup_sqlite_before_v1_migration(
    db_url: &str,
    db: &DatabaseConnection,
) -> Result<Option<PathBuf>> {
    if db.get_database_backend() != DatabaseBackend::Sqlite {
        return Ok(None);
    }

    let Some(db_path) = sqlite_file_path(db_url)? else {
        return Ok(None);
    };

    if !has_pre_v1_schema(db).await? {
        return Ok(None);
    }

    let backup_path = append_path_suffix(&db_path, BACKUP_SUFFIX);
    if backup_path
        .try_exists()
        .with_context(|| format!("failed to inspect backup path {}", backup_path.display()))?
    {
        info!(
            "Pre-v1 SQLite backup already exists at {}, skipping backup",
            backup_path.display()
        );
        return Ok(None);
    }

    let tmp_path = append_path_suffix(&db_path, BACKUP_TMP_SUFFIX);
    let tmp_path_str = tmp_path.to_str().ok_or_else(|| {
        anyhow::anyhow!(
            "SQLite backup path is not valid UTF-8: {}",
            tmp_path.display()
        )
    })?;
    if tmp_path_str.contains('\0') {
        bail!(
            "SQLite backup path contains NUL byte: {}",
            tmp_path.display()
        );
    }

    if tmp_path
        .try_exists()
        .with_context(|| format!("failed to inspect temp backup path {}", tmp_path.display()))?
    {
        std::fs::remove_file(&tmp_path).with_context(|| {
            format!(
                "failed to remove stale temp backup file {}",
                tmp_path.display()
            )
        })?;
    }

    let escaped = tmp_path_str.replace('\'', "''");
    let sql = format!("VACUUM INTO '{escaped}'");
    if let Err(err) = db.execute_unprepared(&sql).await {
        cleanup_tmp_file(&tmp_path);
        return Err(err).with_context(|| {
            format!(
                "failed to create pre-v1 SQLite backup via VACUUM INTO {}",
                tmp_path.display()
            )
        });
    }

    if let Err(err) = std::fs::rename(&tmp_path, &backup_path) {
        cleanup_tmp_file(&tmp_path);
        return Err(err).with_context(|| {
            format!(
                "failed to rename pre-v1 SQLite backup from {} to {}",
                tmp_path.display(),
                backup_path.display()
            )
        });
    }

    info!("Created pre-v1 SQLite backup at {}", backup_path.display());
    Ok(Some(backup_path))
}

fn sqlite_file_path(db_url: &str) -> Result<Option<PathBuf>> {
    let rest = if let Some(rest) = db_url.strip_prefix("sqlite://") {
        rest
    } else if let Some(rest) = db_url.strip_prefix("sqlite:") {
        rest
    } else {
        return Ok(None);
    };

    let mut parts = rest.splitn(2, '?');
    let raw_database = parts.next().unwrap_or_default();
    let params = parts.next();

    if let Some(params) = params {
        for (key, value) in url::form_urlencoded::parse(params.as_bytes()) {
            if key == "mode" && value == "memory" {
                return Ok(None);
            }
        }
    }

    let database = raw_database
        .strip_prefix("file://")
        .or_else(|| raw_database.strip_prefix("file:"))
        .unwrap_or(raw_database);

    if database.is_empty() || database == ":memory:" {
        return Ok(None);
    }

    let decoded = percent_encoding::percent_decode_str(database)
        .decode_utf8()
        .with_context(|| format!("invalid UTF-8 in SQLite URL path: {db_url}"))?;
    if decoded.is_empty() || decoded == ":memory:" {
        return Ok(None);
    }

    Ok(Some(PathBuf::from(decoded.into_owned())))
}

async fn has_pre_v1_schema(db: &DatabaseConnection) -> Result<bool> {
    let pixiv_tag_settings_exists = db
        .query_one(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT 1 FROM sqlite_master \
             WHERE type = 'table' AND name = 'pixiv_tag_settings' LIMIT 1",
        ))
        .await?
        .is_some();

    if pixiv_tag_settings_exists {
        return Ok(true);
    }

    let sub_cols: Vec<String> = TableInfoRow::find_by_statement(Statement::from_string(
        DatabaseBackend::Sqlite,
        "PRAGMA table_info(subscriptions)",
    ))
    .all(db)
    .await?
    .into_iter()
    .map(|row| row.name)
    .collect();

    if sub_cols.is_empty() {
        return Ok(false);
    }

    let has_legacy_col = sub_cols
        .iter()
        .any(|col| col == "booru_filter" || col == "eh_filter");
    let has_v1_cols = sub_cols.iter().any(|col| col == "filter_config")
        && sub_cols.iter().any(|col| col == "delivery");

    Ok(has_legacy_col || !has_v1_cols)
}

fn append_path_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn cleanup_tmp_file(path: &Path) {
    if let Err(err) = std::fs::remove_file(path) {
        if err.kind() != std::io::ErrorKind::NotFound {
            warn!(
                "Failed to remove temporary pre-v1 SQLite backup {}: {:#}",
                path.display(),
                err
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::establish_connection;
    use sea_orm::Database;
    use sea_orm_migration::MigratorTrait;

    #[derive(Debug, FromQueryResult)]
    struct ChatTitleRow {
        title: Option<String>,
    }

    fn migrations_before_unified() -> u32 {
        let pos = migration::Migrator::migrations()
            .iter()
            .position(|m| m.name() == "m20270102_000000_unified_subscription_model")
            .expect("unified migration must be registered");
        u32::try_from(pos).unwrap()
    }

    #[tokio::test]
    async fn wal_backup_captures_uncheckpointed_rows_handles_quotes_and_is_idempotent() {
        let dir = tempfile::Builder::new()
            .prefix("pixivbot-user's-db-")
            .tempdir()
            .unwrap();
        let db_path = dir.path().join("pixiv'bot.db");
        let db_url = format!("sqlite:{}?mode=rwc", db_path.display());

        let db = establish_connection(&db_url).await.unwrap();
        migration::Migrator::up(&db, Some(migrations_before_unified()))
            .await
            .unwrap();
        // Flush schema to main file, then disable autocheckpoint so new rows live only in `-wal`.
        db.execute_unprepared("PRAGMA wal_checkpoint(TRUNCATE)")
            .await
            .unwrap();
        db.execute_unprepared("PRAGMA wal_autocheckpoint = 0")
            .await
            .unwrap();

        db.execute_unprepared(
            "INSERT INTO chats (id, type, title, enabled) VALUES (42, 'private', 'wal-only-row', 1)",
        )
        .await
        .unwrap();

        let wal_path = append_path_suffix(&db_path, "-wal");
        assert!(
            std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0) > 0,
            "expected uncheckpointed data in -wal file"
        );

        // Confirm copying only the main `.db` file without `-wal` misses the uncheckpointed row.
        let verify_dir = tempfile::tempdir().unwrap();
        let naive_copy = verify_dir.path().join("naive.db");
        std::fs::copy(&db_path, &naive_copy).unwrap();
        let naive_db = Database::connect(format!("sqlite:{}?mode=ro", naive_copy.display()))
            .await
            .unwrap();
        assert!(
            ChatTitleRow::find_by_statement(Statement::from_string(
                DatabaseBackend::Sqlite,
                "SELECT title FROM chats WHERE id = 42",
            ))
            .one(&naive_db)
            .await
            .unwrap()
            .is_none(),
            "row should reside only in -wal prior to backup"
        );
        drop(naive_db);

        // Plant a stale .tmp file from an interrupted prior run; backup must clean and succeed.
        let tmp_path = append_path_suffix(&db_path, BACKUP_TMP_SUFFIX);
        std::fs::write(&tmp_path, b"stale partial backup").unwrap();

        let backup_path = backup_sqlite_before_v1_migration(&db_url, &db)
            .await
            .unwrap()
            .expect("expected pre-v1 backup to be created");
        assert_eq!(backup_path, append_path_suffix(&db_path, BACKUP_SUFFIX));
        assert!(backup_path.exists());
        assert!(!tmp_path.exists());

        // Copy only the standalone backup file into a fresh directory (no -wal/-shm) and verify rows.
        let standalone_bak = verify_dir.path().join("standalone.bak");
        std::fs::copy(&backup_path, &standalone_bak).unwrap();
        let bak_db = Database::connect(format!("sqlite:{}?mode=ro", standalone_bak.display()))
            .await
            .unwrap();
        let row = ChatTitleRow::find_by_statement(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT title FROM chats WHERE id = 42",
        ))
        .one(&bak_db)
        .await
        .unwrap()
        .expect("uncheckpointed WAL row must be present in VACUUM INTO backup");
        assert_eq!(row.title.as_deref(), Some("wal-only-row"));
        drop(bak_db);

        // Idempotency: subsequent call must not overwrite existing `.pre-v1.bak`.
        db.execute_unprepared(
            "INSERT INTO chats (id, type, title, enabled) VALUES (99, 'private', 'post-backup-row', 1)",
        )
        .await
        .unwrap();
        let second = backup_sqlite_before_v1_migration(&db_url, &db)
            .await
            .unwrap();
        assert!(second.is_none());

        let bak_db = Database::connect(format!("sqlite:{}?mode=ro", backup_path.display()))
            .await
            .unwrap();
        let post_row = ChatTitleRow::find_by_statement(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT title FROM chats WHERE id = 99",
        ))
        .one(&bak_db)
        .await
        .unwrap();
        assert!(
            post_row.is_none(),
            "existing backup must not be overwritten on repeated calls"
        );
    }

    #[tokio::test]
    async fn skips_memory_fresh_and_already_migrated_databases() {
        // 1. In-memory DB with pre-v1 schema is skipped.
        let mem_db = Database::connect("sqlite::memory:").await.unwrap();
        migration::Migrator::up(&mem_db, Some(migrations_before_unified()))
            .await
            .unwrap();
        assert!(
            backup_sqlite_before_v1_migration("sqlite::memory:", &mem_db)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            backup_sqlite_before_v1_migration("sqlite://?mode=memory", &mem_db)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            backup_sqlite_before_v1_migration("postgres://localhost/pixivbot", &mem_db)
                .await
                .unwrap()
                .is_none()
        );

        // 2. Fresh empty file DB (no tables yet) is skipped.
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("fresh.db");
        let db_url = format!("sqlite:{}?mode=rwc", db_path.display());
        let file_db = establish_connection(&db_url).await.unwrap();
        assert!(backup_sqlite_before_v1_migration(&db_url, &file_db)
            .await
            .unwrap()
            .is_none());
        assert!(!append_path_suffix(&db_path, BACKUP_SUFFIX).exists());

        // 3. Already-migrated v1 file DB is skipped.
        migration::Migrator::up(&file_db, None).await.unwrap();
        assert!(backup_sqlite_before_v1_migration(&db_url, &file_db)
            .await
            .unwrap()
            .is_none());
        assert!(!append_path_suffix(&db_path, BACKUP_SUFFIX).exists());
    }
}
