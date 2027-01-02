use sea_orm::{ConnectionTrait, TransactionTrait};
use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        let txn = db.begin().await?;

        txn.execute_unprepared("ALTER TABLE eh_download_queue ADD COLUMN delivery_modes TEXT")
            .await?;
        txn.execute_unprepared("ALTER TABLE eh_download_queue ADD COLUMN media_sent_at TIMESTAMP")
            .await?;
        txn.execute_unprepared(
            "ALTER TABLE eh_gallery_push_ledger ADD COLUMN media_sent_at TIMESTAMP",
        )
        .await?;

        txn.commit().await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        let txn = db.begin().await?;

        txn.execute_unprepared("ALTER TABLE eh_gallery_push_ledger DROP COLUMN media_sent_at")
            .await?;
        txn.execute_unprepared("ALTER TABLE eh_download_queue DROP COLUMN media_sent_at")
            .await?;
        txn.execute_unprepared("ALTER TABLE eh_download_queue DROP COLUMN delivery_modes")
            .await?;

        txn.commit().await
    }
}
