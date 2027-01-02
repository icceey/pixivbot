use super::Repo;
use crate::db::entities::{subscriptions, tasks};
use crate::db::types::{DeliveryPreference, SubscriptionFilter, SubscriptionState, TagFilter};
use anyhow::{Context, Result};
use chrono::Local;
use sea_orm::{
    sea_query::OnConflict, ActiveModelTrait, ColumnTrait, EntityTrait, IntoActiveModel,
    PaginatorTrait, QueryFilter, Set, TransactionTrait,
};

fn normalize_and_validate_subscription_config(
    filter_config: Option<SubscriptionFilter>,
    delivery: DeliveryPreference,
) -> Result<(Option<SubscriptionFilter>, DeliveryPreference)> {
    let filter_config = match filter_config {
        Some(SubscriptionFilter::PixivTag(filter)) => {
            filter.validate().map_err(|msg| anyhow::anyhow!(msg))?;
            Some(SubscriptionFilter::PixivTag(filter))
        }
        Some(SubscriptionFilter::Booru(filter)) => {
            (!filter.is_empty()).then_some(SubscriptionFilter::Booru(filter))
        }
        Some(SubscriptionFilter::Ehentai(filter)) => {
            (!filter.is_empty()).then_some(SubscriptionFilter::Ehentai(filter))
        }
        None => None,
    };

    delivery.validate().map_err(|msg| anyhow::anyhow!(msg))?;
    Ok((filter_config, delivery.normalize()))
}

impl Repo {
    pub async fn upsert_subscription(
        &self,
        chat_id: i64,
        task_id: i32,
        filter_tags: TagFilter,
        filter_config: Option<SubscriptionFilter>,
        delivery: DeliveryPreference,
    ) -> Result<subscriptions::Model> {
        let (filter_config, delivery) =
            normalize_and_validate_subscription_config(filter_config, delivery)?;
        let now = Local::now().naive_local();

        let new_sub = subscriptions::ActiveModel {
            chat_id: Set(chat_id),
            task_id: Set(task_id),
            filter_tags: Set(filter_tags),
            filter_config: Set(filter_config),
            delivery: Set(delivery),
            created_at: Set(now),
            ..Default::default()
        };

        subscriptions::Entity::insert(new_sub)
            .on_conflict(
                OnConflict::columns([subscriptions::Column::ChatId, subscriptions::Column::TaskId])
                    .update_columns([
                        subscriptions::Column::FilterTags,
                        subscriptions::Column::FilterConfig,
                        subscriptions::Column::Delivery,
                    ])
                    .to_owned(),
            )
            .exec(&self.db)
            .await
            .context("Failed to upsert subscription")?;

        subscriptions::Entity::find()
            .filter(subscriptions::Column::ChatId.eq(chat_id))
            .filter(subscriptions::Column::TaskId.eq(task_id))
            .one(&self.db)
            .await
            .context("Failed to fetch upserted subscription")?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Subscription for chat {} task {} not found after upsert",
                    chat_id,
                    task_id
                )
            })
    }

    pub async fn get_subscription_by_id(
        &self,
        subscription_id: i32,
    ) -> Result<Option<subscriptions::Model>> {
        subscriptions::Entity::find_by_id(subscription_id)
            .one(&self.db)
            .await
            .context("Failed to query subscription by id")
    }

    pub async fn get_subscription_with_task(
        &self,
        chat_id: i64,
        subscription_id: i32,
    ) -> Result<Option<(subscriptions::Model, tasks::Model)>> {
        let found = subscriptions::Entity::find()
            .filter(subscriptions::Column::Id.eq(subscription_id))
            .filter(subscriptions::Column::ChatId.eq(chat_id))
            .find_also_related(tasks::Entity)
            .one(&self.db)
            .await
            .context("Failed to query subscription with task")?;
        Ok(found.and_then(|(sub, task)| task.map(|t| (sub, t))))
    }

    // Consumed by Milestone 3 `/edit` command and future subscription UI.
    #[allow(dead_code)]
    pub async fn update_subscription_config(
        &self,
        chat_id: i64,
        subscription_id: i32,
        filter_tags: TagFilter,
        filter_config: Option<SubscriptionFilter>,
        delivery: DeliveryPreference,
    ) -> Result<subscriptions::Model> {
        let (filter_config, delivery) =
            normalize_and_validate_subscription_config(filter_config, delivery)?;

        let subscription = subscriptions::Entity::find()
            .filter(subscriptions::Column::Id.eq(subscription_id))
            .filter(subscriptions::Column::ChatId.eq(chat_id))
            .one(&self.db)
            .await
            .context("Failed to query subscription")?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Subscription {} not found in chat {}",
                    subscription_id,
                    chat_id
                )
            })?;

        let mut active: subscriptions::ActiveModel = subscription.into_active_model();
        active.filter_tags = Set(filter_tags);
        active.filter_config = Set(filter_config);
        active.delivery = Set(delivery);
        active
            .update(&self.db)
            .await
            .context("Failed to update subscription config")
    }

    /// Rebind an existing subscription to a new task while updating its config.
    ///
    /// Preserves `subscriptions.id` and `latest_data` so persisted scheduler progress
    /// and message references remain intact. Rejects collisions if `(chat_id, new_task_id)`
    /// already exists on another subscription row.
    // Consumed by Milestone 3 `/edit` command and future subscription UI.
    #[allow(dead_code)]
    pub async fn rebind_subscription_task_and_config(
        &self,
        chat_id: i64,
        subscription_id: i32,
        new_task_id: i32,
        filter_tags: TagFilter,
        filter_config: Option<SubscriptionFilter>,
        delivery: DeliveryPreference,
    ) -> Result<subscriptions::Model> {
        let (filter_config, delivery) =
            normalize_and_validate_subscription_config(filter_config, delivery)?;

        let txn = self
            .db
            .begin()
            .await
            .context("Failed to begin subscription rebind transaction")?;

        let subscription = subscriptions::Entity::find()
            .filter(subscriptions::Column::Id.eq(subscription_id))
            .filter(subscriptions::Column::ChatId.eq(chat_id))
            .one(&txn)
            .await
            .context("Failed to query subscription for rebind")?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Subscription {} not found in chat {}",
                    subscription_id,
                    chat_id
                )
            })?;

        if subscription.task_id != new_task_id {
            let collision = subscriptions::Entity::find()
                .filter(subscriptions::Column::ChatId.eq(chat_id))
                .filter(subscriptions::Column::TaskId.eq(new_task_id))
                .filter(subscriptions::Column::Id.ne(subscription_id))
                .count(&txn)
                .await
                .context("Failed to check subscription rebind collision")?;
            if collision > 0 {
                anyhow::bail!(
                    "Subscription collision: chat {} already subscribes to task {}",
                    chat_id,
                    new_task_id
                );
            }
        }

        let mut active: subscriptions::ActiveModel = subscription.into_active_model();
        active.task_id = Set(new_task_id);
        active.filter_tags = Set(filter_tags);
        active.filter_config = Set(filter_config);
        active.delivery = Set(delivery);
        let updated = active
            .update(&txn)
            .await
            .context("Failed to rebind subscription task and config")?;

        txn.commit()
            .await
            .context("Failed to commit subscription rebind transaction")?;

        Ok(updated)
    }

    pub async fn list_subscriptions_by_chat(
        &self,
        chat_id: i64,
    ) -> Result<Vec<(subscriptions::Model, tasks::Model)>> {
        subscriptions::Entity::find()
            .filter(subscriptions::Column::ChatId.eq(chat_id))
            .find_also_related(tasks::Entity)
            .all(&self.db)
            .await
            .context("Failed to list subscriptions by chat")
            .map(|results| {
                results
                    .into_iter()
                    .filter_map(|(sub, task)| task.map(|t| (sub, t)))
                    .collect()
            })
    }

    pub async fn list_subscriptions_by_task(
        &self,
        task_id: i32,
    ) -> Result<Vec<subscriptions::Model>> {
        subscriptions::Entity::find()
            .filter(subscriptions::Column::TaskId.eq(task_id))
            .all(&self.db)
            .await
            .context("Failed to list subscriptions by task")
    }

    pub async fn get_subscription_by_chat_task(
        &self,
        chat_id: i64,
        task_id: i32,
    ) -> Result<Option<subscriptions::Model>> {
        subscriptions::Entity::find()
            .filter(subscriptions::Column::ChatId.eq(chat_id))
            .filter(subscriptions::Column::TaskId.eq(task_id))
            .one(&self.db)
            .await
            .context("Failed to query subscription by chat and task")
    }

    pub async fn subscription_exists(&self, subscription_id: i32) -> Result<bool> {
        let count = subscriptions::Entity::find_by_id(subscription_id)
            .count(&self.db)
            .await
            .context("Failed to check subscription existence")?;
        Ok(count == 1)
    }

    pub async fn delete_subscription(&self, chat_id: i64, sub_id: i32) -> Result<bool> {
        let result = subscriptions::Entity::delete_many()
            .filter(subscriptions::Column::Id.eq(sub_id))
            .filter(subscriptions::Column::ChatId.eq(chat_id))
            .exec(&self.db)
            .await
            .context("Failed to delete subscription")?;
        Ok(result.rows_affected == 1)
    }

    pub async fn count_subscriptions_for_task(&self, task_id: i32) -> Result<u64> {
        subscriptions::Entity::find()
            .filter(subscriptions::Column::TaskId.eq(task_id))
            .count(&self.db)
            .await
            .context("Failed to count subscriptions for task")
    }

    pub async fn update_subscription_latest_data(
        &self,
        subscription_id: i32,
        latest_data: Option<SubscriptionState>,
    ) -> Result<subscriptions::Model> {
        let subscription = subscriptions::Entity::find_by_id(subscription_id)
            .one(&self.db)
            .await
            .context("Failed to query subscription")?
            .ok_or_else(|| anyhow::anyhow!("Subscription {} not found", subscription_id))?;

        let mut active: subscriptions::ActiveModel = subscription.into_active_model();
        active.latest_data = Set(latest_data);
        active
            .update(&self.db)
            .await
            .context("Failed to update subscription latest_data")
    }
}

#[cfg(test)]
mod tests {
    use crate::config::MultiDelivery;
    use crate::db::entities::eh_download_queue;
    use crate::db::repo::eh_download_queue::STATUS_WAITING;
    use crate::db::repo::eh_gallery_jobs::EhGalleryVariant;
    use crate::db::repo::tests_helpers;
    use crate::db::repo::Repo;
    use crate::db::types::{
        BooruFilter, DeliveryPreference, EhFilter, EhTagState, PixivTagFilter, SubscriptionFilter,
        SubscriptionState, TagFilter, TaskType,
    };
    use booru_client::BooruRating;
    use migration::MigratorTrait;
    use sea_orm::{ConnectionTrait, Database, EntityTrait};

    #[tokio::test]
    async fn by_id_crud_enforces_chat_isolation_and_rebind_preserves_state_and_rejects_collisions()
    {
        let repo = tests_helpers::setup_test_db().await.unwrap();
        for chat_id in [-100, -200] {
            repo.upsert_chat(chat_id, "private".into(), None, true, Default::default())
                .await
                .unwrap();
        }

        let t1 = repo
            .get_or_create_task(TaskType::Ehentai, "eh:artist:a|f=r4".into(), None)
            .await
            .unwrap();
        let t2 = repo
            .get_or_create_task(TaskType::Ehentai, "eh:artist:a|f=r4.5".into(), None)
            .await
            .unwrap();
        let t3 = repo
            .get_or_create_task(TaskType::Ehentai, "eh:artist:a|f=r4.8".into(), None)
            .await
            .unwrap();

        let sub_a = repo
            .upsert_subscription(
                -100,
                t1.id,
                TagFilter::default(),
                Some(SubscriptionFilter::Ehentai(EhFilter {
                    min_rating: Some(4.0),
                    ..Default::default()
                })),
                DeliveryPreference::default(),
            )
            .await
            .unwrap();
        let progress = Some(SubscriptionState::EhTag(EhTagState {
            pushed_gids: vec![101, 102],
            latest_posted_ts: 1_700_000_000,
            pending_galleries: vec![],
            pending_high_water_ts: 0,
        }));
        repo.update_subscription_latest_data(sub_a.id, progress.clone())
            .await
            .unwrap();

        let _sub_colliding = repo
            .upsert_subscription(
                -100,
                t2.id,
                TagFilter::default(),
                None,
                DeliveryPreference::default(),
            )
            .await
            .unwrap();

        let queued = repo
            .enqueue_eh_subscription_download(
                -100,
                sub_a.id,
                60_001,
                "cccccccccc",
                "Protected Gallery",
                false,
                &EhGalleryVariant::archive("1280x"),
                None,
                true,
                None,
            )
            .await
            .unwrap()
            .unwrap();

        // Cross-chat read, update, rebind, and delete must all be rejected.
        assert!(repo
            .get_subscription_with_task(-200, sub_a.id)
            .await
            .unwrap()
            .is_none());
        assert!(repo
            .update_subscription_config(
                -200,
                sub_a.id,
                TagFilter::default(),
                None,
                DeliveryPreference::default(),
            )
            .await
            .is_err());
        assert!(repo
            .rebind_subscription_task_and_config(
                -200,
                sub_a.id,
                t3.id,
                TagFilter::default(),
                None,
                DeliveryPreference::default(),
            )
            .await
            .is_err());
        assert!(!repo.delete_subscription(-200, sub_a.id).await.unwrap());
        assert!(!repo
            .delete_eh_subscription_and_cancel_queue(-200, sub_a.id, true)
            .await
            .unwrap());

        // Original subscription and its queued EH delivery remain intact.
        let (unchanged, unchanged_task) = repo
            .get_subscription_with_task(-100, sub_a.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(unchanged_task.id, t1.id);
        assert_eq!(unchanged.latest_data, progress);
        assert_eq!(
            eh_download_queue::Entity::find_by_id(queued.id)
                .one(repo.db())
                .await
                .unwrap()
                .unwrap()
                .status,
            STATUS_WAITING
        );

        // Rebind to a task already subscribed by the same chat must reject the collision.
        assert!(repo
            .rebind_subscription_task_and_config(
                -100,
                sub_a.id,
                t2.id,
                TagFilter::default(),
                None,
                DeliveryPreference::default(),
            )
            .await
            .is_err());

        // Rebind to a non-colliding task preserves id and latest_data while updating task + config.
        let new_tags = TagFilter::parse_from_args(&["+keep", "-drop"]);
        let new_filter = Some(SubscriptionFilter::Ehentai(EhFilter {
            min_rating: Some(4.8),
            min_rating_strict: true,
            ..Default::default()
        }));
        let new_delivery = DeliveryPreference {
            multi: Some(vec![MultiDelivery::Zip, MultiDelivery::Telegraph]),
            ..Default::default()
        };
        let rebound = repo
            .rebind_subscription_task_and_config(
                -100,
                sub_a.id,
                t3.id,
                new_tags.clone(),
                new_filter.clone(),
                new_delivery.clone(),
            )
            .await
            .unwrap();
        assert_eq!(rebound.id, sub_a.id);
        assert_eq!(rebound.task_id, t3.id);
        assert_eq!(rebound.latest_data, progress);
        assert_eq!(rebound.filter_tags, new_tags);
        assert_eq!(rebound.filter_config, new_filter);
        assert_eq!(rebound.delivery, new_delivery);

        // Invalid PixivTagFilter (neither min_views nor min_bookmarks) is rejected before write.
        let tag_task = repo
            .get_or_create_task(TaskType::PixivTag, "invalid_tag".into(), None)
            .await
            .unwrap();
        assert!(repo
            .upsert_subscription(
                -100,
                tag_task.id,
                TagFilter::default(),
                Some(SubscriptionFilter::PixivTag(PixivTagFilter {
                    min_views: None,
                    min_bookmarks: None,
                    min_bookmark_rate: Some(0.15),
                    max_pages: None,
                })),
                DeliveryPreference::default(),
            )
            .await
            .is_err());
    }

    #[tokio::test]
    async fn v0_to_v1_migration_deserializes_through_entity_and_resolves_effective_multi() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.execute_unprepared("PRAGMA foreign_keys = ON")
            .await
            .unwrap();
        let before_unified = u32::try_from(
            migration::Migrator::migrations()
                .iter()
                .position(|m| m.name() == "m20270102_000000_unified_subscription_model")
                .expect("unified migration must be registered"),
        )
        .unwrap();
        migration::Migrator::up(&db, Some(before_unified))
            .await
            .unwrap();

        db.execute_unprepared(
            r#"
            INSERT INTO chats (id, type, enabled) VALUES (1001, 'private', 1);
            INSERT INTO tasks (id, type, value, next_poll_at) VALUES
                (1, 'pixiv_tag', '原神', CURRENT_TIMESTAMP),
                (2, 'booru_tag', 'yandere:landscape|f=sr', CURRENT_TIMESTAMP),
                (3, 'ehentai', 'eh:female:elf|f=rgt4.5', CURRENT_TIMESTAMP),
                (4, 'ehentai', 'eh:artist:tg_only', CURRENT_TIMESTAMP);
            INSERT INTO subscriptions (id, chat_id, task_id, filter_tags, booru_filter, eh_filter) VALUES
                (10, 1001, 1, '{"include":[],"exclude":["AI生成"]}', NULL, NULL),
                (20, 1001, 2, '{"include":[],"exclude":[]}', '{"score_min":50,"allowed_ratings":["safe"]}', NULL),
                (30, 1001, 3, '{"include":[],"exclude":[]}', NULL, '{"min_rating":4.5,"min_rating_strict":true,"min_pages":20,"telegraph":true}'),
                (40, 1001, 4, '{"include":[],"exclude":[]}', NULL, '{"telegraph":true}');
            INSERT INTO pixiv_tag_settings (subscription_id, min_bookmarks, min_views, min_bookmark_rate, max_pages) VALUES
                (10, NULL, 3000, 0.15, 10);
            "#,
        )
        .await
        .unwrap();

        migration::Migrator::up(&db, None).await.unwrap();
        let repo = Repo::new(db);

        let subs = repo.list_subscriptions_by_chat(1001).await.unwrap();
        assert_eq!(subs.len(), 4);
        let by_id = |id: i32| &subs.iter().find(|(s, _)| s.id == id).unwrap().0;

        assert_eq!(
            by_id(10).pixiv_tag_filter(),
            Some(&PixivTagFilter {
                min_bookmarks: None,
                min_views: Some(3000),
                min_bookmark_rate: Some(0.15),
                max_pages: Some(10),
            })
        );
        assert_eq!(
            by_id(20).booru_filter(),
            Some(&BooruFilter {
                score_min: Some(50),
                fav_count_min: None,
                allowed_ratings: vec![BooruRating::Safe],
            })
        );

        let eh_filtered = by_id(30);
        assert_eq!(
            eh_filtered.eh_filter(),
            Some(&EhFilter {
                min_rating: Some(4.5),
                min_rating_strict: true,
                min_pages: Some(20),
                max_pages: None,
            })
        );
        assert!(eh_filtered.delivery.add_telegraph);
        assert_eq!(
            eh_filtered.delivery.effective_multi(&[MultiDelivery::Zip]),
            vec![MultiDelivery::Zip, MultiDelivery::Telegraph]
        );
        assert_eq!(
            eh_filtered
                .delivery
                .effective_multi(&[MultiDelivery::Zip, MultiDelivery::Telegraph]),
            vec![MultiDelivery::Zip, MultiDelivery::Telegraph]
        );

        let eh_tg_only = by_id(40);
        assert!(eh_tg_only.eh_filter().is_none());
        assert!(eh_tg_only.delivery.add_telegraph);
        assert_eq!(
            eh_tg_only.delivery.effective_multi(&[MultiDelivery::Zip]),
            vec![MultiDelivery::Zip, MultiDelivery::Telegraph]
        );

        // Explicit `multi` override takes precedence over `add_telegraph` and defaults.
        let explicit = DeliveryPreference {
            multi: Some(vec![MultiDelivery::Zip]),
            add_telegraph: true,
            ..Default::default()
        };
        assert_eq!(
            explicit.effective_multi(&[MultiDelivery::Zip, MultiDelivery::Telegraph]),
            vec![MultiDelivery::Zip]
        );
    }
}
