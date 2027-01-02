use sea_orm::{ConnectionTrait, TransactionTrait};
use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let txn = manager.get_connection().begin().await?;
        txn.execute_unprepared(
            "CREATE TABLE telegraph_rewrites (
                id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL,
                payload_json TEXT NOT NULL,
                rewrite_after INTEGER NOT NULL,
                started_at INTEGER,
                next_retry_at INTEGER,
                retry_count INTEGER NOT NULL DEFAULT 0,
                error TEXT,
                rewritten_at INTEGER,
                created_at INTEGER NOT NULL
            );
            CREATE INDEX idx_telegraph_rewrites_due
                ON telegraph_rewrites(rewritten_at, rewrite_after, next_retry_at);
            ALTER TABLE collection_jobs ADD COLUMN outputs TEXT NULL;",
        )
        .await?;
        txn.commit().await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let txn = manager.get_connection().begin().await?;
        txn.execute_unprepared(
            "ALTER TABLE collection_jobs DROP COLUMN outputs;
             DROP TABLE telegraph_rewrites;",
        )
        .await?;
        txn.commit().await
    }
}
