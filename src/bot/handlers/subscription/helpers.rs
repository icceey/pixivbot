use crate::bot::BotHandler;
use crate::db::entities::{subscriptions, tasks};
use crate::db::types::{DeliveryPreference, SubscriptionFilter, TagFilter, TaskType};
use anyhow::{Context, Result};
use tracing::{error, info};

impl BotHandler {
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn create_or_update_subscription(
        &self,
        chat_id: i64,
        task_type: TaskType,
        task_value: &str,
        display_name: Option<&str>,
        filter_tags: TagFilter,
        filter_config: Option<SubscriptionFilter>,
        delivery: DeliveryPreference,
    ) -> Result<subscriptions::Model> {
        let task = self
            .repo
            .get_or_create_task(
                task_type,
                task_value.to_string(),
                display_name.map(ToOwned::to_owned),
            )
            .await
            .context("Failed to create task")?;

        self.repo
            .upsert_subscription(chat_id, task.id, filter_tags, filter_config, delivery)
            .await
            .context("Failed to upsert subscription")
    }

    /// Delete a subscription by ID, enforcing `chat_id` ownership, cancelling queued
    /// EH deliveries when applicable, and removing orphaned tasks.
    pub(crate) async fn delete_subscription_by_id(
        &self,
        chat_id: i64,
        subscription_id: i32,
    ) -> Result<Option<(subscriptions::Model, tasks::Model)>> {
        let Some((subscription, task)) = self
            .repo
            .get_subscription_with_task(chat_id, subscription_id)
            .await
            .context("Failed to query subscription")?
        else {
            return Ok(None);
        };

        let deleted = if task.r#type == TaskType::Ehentai {
            self.repo
                .delete_eh_subscription_and_cancel_queue(
                    chat_id,
                    subscription.id,
                    self.eh_config.default_sends_archive(),
                )
                .await
                .context("Failed to delete EH subscription and cancel queued downloads")?
        } else {
            self.repo
                .delete_subscription(chat_id, subscription.id)
                .await
                .context("Failed to delete subscription")?
        };

        if !deleted {
            return Ok(None);
        }

        self.cleanup_orphaned_task(task.id, task.r#type, &task.value)
            .await;

        Ok(Some((subscription, task)))
    }

    pub(crate) async fn delete_subscription(
        &self,
        chat_id: i64,
        task_type: TaskType,
        task_value: &str,
    ) -> Result<Option<String>> {
        let task = self
            .repo
            .get_task_by_type_value(task_type, task_value)
            .await
            .context("Failed to query task")?
            .ok_or_else(|| anyhow::anyhow!("未找到"))?;

        let subscription = self
            .repo
            .get_subscription_by_chat_task(chat_id, task.id)
            .await
            .context("Failed to query subscription")?
            .ok_or_else(|| anyhow::anyhow!("未订阅"))?;

        let Some((_, deleted_task)) = self
            .delete_subscription_by_id(chat_id, subscription.id)
            .await?
        else {
            anyhow::bail!("未订阅");
        };

        Ok(deleted_task.author_name)
    }

    pub(super) async fn cleanup_orphaned_task(
        &self,
        task_id: i32,
        task_type: TaskType,
        task_value: &str,
    ) {
        match self.repo.count_subscriptions_for_task(task_id).await {
            Ok(0) => {
                if let Err(e) = self.repo.delete_task(task_id).await {
                    error!("Failed to delete task {}: {:#}", task_id, e);
                } else {
                    info!(
                        "Deleted task {} ({} {}) - no more subscriptions",
                        task_id, task_type, task_value
                    );
                }
            }
            Err(e) => {
                error!(
                    "Failed to count subscriptions for task {}: {:#}",
                    task_id, e
                );
            }
            _ => {}
        }
    }
}
