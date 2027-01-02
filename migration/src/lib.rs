pub use sea_orm_migration::prelude::*;

mod m20251206_000001_init_database;
mod m20251219_000001_add_messages_table;
mod m20260116_000000_add_allow_without_mention;
mod m20260410_000000_add_booru_filter;
mod m20260421_000000_refactor_booru_task_value;
mod m20260626_000000_add_ehentai;
mod m20260628_000000_eh_pipeline_decouple;
mod m20260628_000100_eh_unique_constraint;
mod m20260629_000000_eh_review_fixes;
mod m20260630_000200_eh_queue_subscription_id;
mod m20260707_000300_eh_background_download;
mod m20260707_000400_eh_telegraph_rewrite;
mod m20260718_000000_eh_download_gp_cost;
mod m20260719_000000_eh_gp_spend_attempts;
mod m20260824_000000_eh_shared_gallery_jobs;
mod m20260826_000000_eh_result_reuse_and_push_ledger;
mod m20260827_000000_eh_legacy_artifact_handoff;
mod m20260828_000000_eh_job_fingerprint_generations;
mod m20260829_000000_eh_result_generation_order;
mod m20261023_000000_pixiv_tag_ranking;
mod m20261024_000000_pixiv_tag_page_limit;
mod m20261024_000100_pixiv_tag_scan_time;
mod m20261024_000200_pixiv_history_retention;
mod m20261031_000000_pixiv_tag_filters;
mod m20261101_000000_collection_jobs;
mod m20261101_000100_collection_job_retries;
mod m20270102_000000_unified_subscription_model;
mod m20270102_000100_telegraph_rewrites_and_collection_outputs;
mod m20270102_000200_eh_multi_surface_delivery;

pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(m20251206_000001_init_database::Migration),
            Box::new(m20251219_000001_add_messages_table::Migration),
            Box::new(m20260116_000000_add_allow_without_mention::Migration),
            Box::new(m20260410_000000_add_booru_filter::Migration),
            Box::new(m20260421_000000_refactor_booru_task_value::Migration),
            Box::new(m20260626_000000_add_ehentai::Migration),
            Box::new(m20260628_000000_eh_pipeline_decouple::Migration),
            Box::new(m20260628_000100_eh_unique_constraint::Migration),
            Box::new(m20260629_000000_eh_review_fixes::Migration),
            Box::new(m20260630_000200_eh_queue_subscription_id::Migration),
            Box::new(m20260707_000300_eh_background_download::Migration),
            Box::new(m20260707_000400_eh_telegraph_rewrite::Migration),
            Box::new(m20260718_000000_eh_download_gp_cost::Migration),
            Box::new(m20260719_000000_eh_gp_spend_attempts::Migration),
            Box::new(m20260824_000000_eh_shared_gallery_jobs::Migration),
            Box::new(m20260826_000000_eh_result_reuse_and_push_ledger::Migration),
            Box::new(m20260827_000000_eh_legacy_artifact_handoff::Migration),
            Box::new(m20260828_000000_eh_job_fingerprint_generations::Migration),
            Box::new(m20260829_000000_eh_result_generation_order::Migration),
            Box::new(m20261023_000000_pixiv_tag_ranking::Migration),
            Box::new(m20261024_000000_pixiv_tag_page_limit::Migration),
            Box::new(m20261024_000100_pixiv_tag_scan_time::Migration),
            Box::new(m20261024_000200_pixiv_history_retention::Migration),
            Box::new(m20261031_000000_pixiv_tag_filters::Migration),
            Box::new(m20261101_000000_collection_jobs::Migration),
            Box::new(m20261101_000100_collection_job_retries::Migration),
            Box::new(m20270102_000000_unified_subscription_model::Migration),
            Box::new(m20270102_000100_telegraph_rewrites_and_collection_outputs::Migration),
            Box::new(m20270102_000200_eh_multi_surface_delivery::Migration),
        ]
    }
}
