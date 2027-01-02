//! Database module
pub mod backup;
pub mod entities;
pub mod repo;
pub mod types;

use anyhow::Result;
use sea_orm::{ConnectOptions, Database, DatabaseConnection};
use std::time::Duration;
use tracing::info;

/// WAL lets readers proceed while a writer commits, and NORMAL fsync cadence
/// keeps write locks short enough for the concurrent scheduler engines sharing
/// this SQLite file. The busy timeout absorbs remaining writer contention
/// instead of surfacing `(code: 5) database is locked` to the EH engines.
const SQLITE_BUSY_TIMEOUT_MS: u64 = 30_000;

pub async fn establish_connection(database_url: &str) -> Result<DatabaseConnection> {
    let mut opt = ConnectOptions::new(database_url);
    // SQLite allocates a dedicated worker thread and page cache per pooled
    // connection. Keep the pool modest and avoid short connection lifetimes
    // that constantly respawn worker threads and fragment glibc malloc arenas.
    opt.max_connections(8)
        .min_connections(1)
        .connect_timeout(Duration::from_secs(8))
        .acquire_timeout(Duration::from_secs(30))
        .idle_timeout(Duration::from_secs(600));
    if opt.get_url().starts_with("sqlite:") {
        opt.map_sqlx_sqlite_opts(|sqlx_opt| {
            sqlx_opt
                .journal_mode(sea_orm::sqlx::sqlite::SqliteJournalMode::Wal)
                .synchronous(sea_orm::sqlx::sqlite::SqliteSynchronous::Normal)
                .busy_timeout(Duration::from_millis(SQLITE_BUSY_TIMEOUT_MS))
        });
    }

    let connection = Database::connect(opt).await?;
    info!("Connected to database: {}", database_url);

    Ok(connection)
}
