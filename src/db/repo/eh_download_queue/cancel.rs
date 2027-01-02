use super::*;
use sea_orm::ConnectionTrait;

async fn find_eh_subscription_delivery_rows<C: ConnectionTrait>(
    conn: &C,
    subscription_id: i32,
    chat_id: Option<i64>,
) -> Result<Vec<eh_download_queue::Model>> {
    let mut query = eh_download_queue::Entity::find()
        .filter(eh_download_queue::Column::Source.eq(SOURCE_SUBSCRIPTION))
        .filter(eh_download_queue::Column::SubscriptionIds.is_not_null());
    if let Some(chat_id) = chat_id {
        query = query.filter(eh_download_queue::Column::ChatId.eq(chat_id));
    }
    let rows = query
        .all(conn)
        .await
        .context("Failed to select EH subscription deliveries for cancellation")?;
    Ok(rows
        .into_iter()
        .filter(|row| {
            parse_subscription_ids(row.subscription_ids.as_deref()).contains(&subscription_id)
        })
        .collect())
}

impl Repo {
    /// Cancel delivery ownership created for a subscription that has just been
    /// removed. Direct deliveries and other subscription owners are left
    /// untouched.
    pub async fn cancel_eh_subscription_queue_entries(
        &self,
        subscription_id: i32,
        send_archive: bool,
    ) -> Result<u64> {
        let mut chat_ids = find_eh_subscription_delivery_rows(&self.db, subscription_id, None)
            .await?
            .into_iter()
            .map(|row| row.chat_id)
            .collect::<Vec<_>>();
        chat_ids.sort_unstable();
        chat_ids.dedup();
        let _guards = EH_CHAT_LOCKS.lock_chats(&chat_ids).await;
        let scoped_chat_id = match chat_ids.as_slice() {
            [chat_id] => Some(*chat_id),
            _ => None,
        };
        retry_on_sqlite_lock(|| async {
            let txn = self
                .db
                .begin()
                .await
                .context("Failed to begin EH subscription cancellation transaction")?;
            let result = self
                .cancel_eh_subscription_queue_entries_in_txn(
                    &txn,
                    subscription_id,
                    scoped_chat_id,
                    send_archive,
                )
                .await;
            match result {
                Ok(changed) => txn
                    .commit()
                    .await
                    .context("Failed to commit EH subscription cancellation transaction")
                    .map(|()| changed),
                Err(error) => {
                    txn.rollback()
                        .await
                        .context("Failed to roll back EH subscription cancellation transaction")?;
                    Err(error)
                }
            }
        })
        .await
    }

    /// Delete an EH subscription scoped to `chat_id` and cancel/prune its deliveries
    /// while holding that chat's lock. Returns `Ok(false)` when no matching subscription
    /// exists in `chat_id`.
    pub async fn delete_eh_subscription_and_cancel_queue(
        &self,
        chat_id: i64,
        subscription_id: i32,
        send_archive: bool,
    ) -> Result<bool> {
        let _guard = EH_CHAT_LOCKS.lock_chat(chat_id).await;
        retry_on_sqlite_lock(|| async {
            let txn = self
                .db
                .begin()
                .await
                .context("Failed to begin EH subscription deletion transaction")?;
            let result: Result<bool> = async {
                let deleted = subscriptions::Entity::delete_many()
                    .filter(subscriptions::Column::Id.eq(subscription_id))
                    .filter(subscriptions::Column::ChatId.eq(chat_id))
                    .exec(&txn)
                    .await
                    .context("Failed to delete EH subscription")?;
                if deleted.rows_affected == 0 {
                    return Ok(false);
                }
                self.cancel_eh_subscription_queue_entries_in_txn(
                    &txn,
                    subscription_id,
                    Some(chat_id),
                    send_archive,
                )
                .await?;
                Ok(true)
            }
            .await;
            match result {
                Ok(deleted) => txn
                    .commit()
                    .await
                    .context("Failed to commit EH subscription deletion transaction")
                    .map(|()| deleted),
                Err(error) => {
                    txn.rollback()
                        .await
                        .context("Failed to roll back EH subscription deletion transaction")?;
                    Err(error)
                }
            }
        })
        .await
    }

    async fn cancel_eh_subscription_queue_entries_in_txn(
        &self,
        txn: &sea_orm::DatabaseTransaction,
        subscription_id: i32,
        chat_id: Option<i64>,
        send_archive: bool,
    ) -> Result<u64> {
        // Re-query after the caller has acquired every affected chat lock so a
        // send/cancel operation for the same chat observes one order.
        let active_rows = find_eh_subscription_delivery_rows(txn, subscription_id, chat_id).await?;
        let mut changed = 0u64;
        let mut affected_job_ids = BTreeSet::new();
        for row in active_rows {
            let job_id = row.job_id;
            let row_changed = self
                .remove_subscription_owner_from_eh_row_in_txn(txn, row, subscription_id)
                .await?;
            changed += row_changed;
            if row_changed == 1 {
                if let Some(job_id) = job_id {
                    affected_job_ids.insert(job_id);
                }
            }
        }
        for job_id in affected_job_ids {
            self.recompute_eh_job_telegraph_requirement_with_policy_in_txn(
                txn,
                job_id,
                send_archive,
            )
            .await?;
            self.evaluate_eh_job_liveness_in_txn(txn, job_id, send_archive)
                .await?;
        }
        Ok(changed)
    }

    async fn remove_subscription_owner_from_eh_row_in_txn(
        &self,
        txn: &sea_orm::DatabaseTransaction,
        mut row: eh_download_queue::Model,
        subscription_id: i32,
    ) -> Result<u64> {
        const MAX_RETRIES: usize = 3;
        for attempt in 0..MAX_RETRIES {
            if row.source != SOURCE_SUBSCRIPTION {
                return Ok(0);
            }

            let mut ids = parse_subscription_ids(row.subscription_ids.as_deref());
            if !ids.remove(&subscription_id) {
                return Ok(0);
            }
            let remaining_ids = format_subscription_ids(&ids);
            let mut telegraph_ids =
                parse_subscription_ids(row.telegraph_subscription_ids.as_deref());
            telegraph_ids.remove(&subscription_id);
            let remaining_telegraph_ids = format_subscription_ids(&telegraph_ids);
            let canceled = remaining_ids.is_none();
            let telegraph_still_required = remaining_telegraph_ids.is_some();
            let updated_delivery_modes = if telegraph_still_required {
                row.delivery_modes.clone()
            } else {
                row.parsed_delivery_modes()
                    .map(|modes| modes.without_telegraph().to_json())
                    .transpose()
                    .context("Failed to serialize EH delivery modes after telegraph cancel")?
            };
            let new_status = if canceled && is_active_subscription_queue_status(&row.status) {
                STATUS_CANCELED
            } else {
                &row.status
            };
            let result = eh_download_queue::Entity::update_many()
                .set(eh_download_queue::ActiveModel {
                    subscription_ids: Set(remaining_ids),
                    telegraph_subscription_ids: Set(remaining_telegraph_ids),
                    status: Set(new_status.to_string()),
                    telegraph: Set(telegraph_still_required),
                    delivery_modes: Set(updated_delivery_modes),
                    ..Default::default()
                })
                .filter(eh_download_queue::Column::Id.eq(row.id))
                .filter(eh_download_queue::Column::Status.eq(&row.status))
                .filter(eh_download_queue::Column::Source.eq(SOURCE_SUBSCRIPTION))
                .filter(job_id_filter(row.job_id))
                .filter(eh_download_queue::Column::SubscriptionIds.eq(row.subscription_ids.clone()))
                .filter(eh_download_queue::Column::Telegraph.eq(row.telegraph))
                .filter(telegraph_subscription_ids_filter(
                    row.telegraph_subscription_ids.clone(),
                ))
                .filter(match row.delivery_modes.as_deref() {
                    Some(modes) => eh_download_queue::Column::DeliveryModes.eq(modes),
                    None => eh_download_queue::Column::DeliveryModes.is_null(),
                })
                .exec(txn)
                .await
                .context("Failed to cancel eh subscription queue entry")?;
            if result.rows_affected == 1 {
                return Ok(1);
            }

            if attempt + 1 == MAX_RETRIES {
                anyhow::bail!(
                    "Failed to cancel EH subscription queue entry {} after {} attempts: row changed too frequently",
                    row.id,
                    MAX_RETRIES
                );
            }

            match eh_download_queue::Entity::find_by_id(row.id)
                .one(txn)
                .await?
            {
                Some(fresh) => row = fresh,
                None => return Ok(0),
            }
        }
        Ok(0)
    }

    /// True if a claimed queue row is still active and has not been canceled
    /// after its originating subscription was removed.
    pub async fn eh_download_is_active(
        &self,
        id: i32,
        expected_status: &str,
        send_archive: bool,
    ) -> Result<bool> {
        let row = eh_download_queue::Entity::find()
            .filter(eh_download_queue::Column::Id.eq(id))
            .filter(eh_download_queue::Column::Status.eq(expected_status))
            .one(&self.db)
            .await
            .context("Failed to check eh download activity")?;
        let Some(row) = row else {
            return Ok(false);
        };
        if row.source != SOURCE_SUBSCRIPTION {
            return Ok(true);
        }
        retry_on_sqlite_lock(|| async {
            let txn = self
                .db
                .begin()
                .await
                .context("Failed to begin inactive EH download soft-cancel transaction")?;
            let result: Result<bool> = async {
                let Some(mut row) = eh_download_queue::Entity::find()
                    .filter(eh_download_queue::Column::Id.eq(id))
                    .filter(eh_download_queue::Column::Status.eq(expected_status))
                    .one(&txn)
                    .await
                    .context("Failed to re-read EH download activity in transaction")?
                else {
                    return Ok(false);
                };
                const MAX_RETRIES: usize = 3;
                for attempt in 0..MAX_RETRIES {
                    if row.status != expected_status {
                        return Ok(false);
                    }
                    if row.source != SOURCE_SUBSCRIPTION {
                        return Ok(true);
                    }
                    let ids = parse_subscription_ids(row.subscription_ids.as_deref());
                    let alive = if ids.is_empty() {
                        false
                    } else {
                        subscriptions::Entity::find()
                            .filter(subscriptions::Column::Id.is_in(ids.iter().copied()))
                            .count(&txn)
                            .await
                            .context("Failed to check EH subscription owners")?
                            > 0
                    };
                    if alive {
                        return Ok(true);
                    }

                    let result = eh_download_queue::Entity::update_many()
                        .set(eh_download_queue::ActiveModel {
                            status: Set(STATUS_CANCELED.to_string()),
                            telegraph: Set(false),
                            subscription_ids: Set(None),
                            telegraph_subscription_ids: Set(None),
                            telegraph_url: Set(None),
                            archive_sent_at: Set(None),
                            media_sent_at: Set(None),
                            telegraph_sent_at: Set(None),
                            delivery_modes: Set(None),
                            telegraph_rewrite_data: Set(None),
                            telegraph_rewrite_status: Set(None),
                            telegraph_rewrite_after: Set(None),
                            telegraph_rewrite_started_at: Set(None),
                            telegraph_rewrite_next_retry_at: Set(None),
                            telegraph_rewrite_retry_count: Set(0),
                            telegraph_rewrite_error: Set(None),
                            telegraph_rewritten_at: Set(None),
                            ..Default::default()
                        })
                        .filter(eh_download_queue::Column::Id.eq(row.id))
                        .filter(eh_download_queue::Column::Status.eq(&row.status))
                        .filter(eh_download_queue::Column::Source.eq(SOURCE_SUBSCRIPTION))
                        .filter(eh_download_queue::Column::Telegraph.eq(row.telegraph))
                        .filter(subscription_ids_filter(row.subscription_ids.clone()))
                        .filter(telegraph_subscription_ids_filter(
                            row.telegraph_subscription_ids.clone(),
                        ))
                        .exec(&txn)
                        .await
                        .context("Failed to soft-cancel inactive EH download")?;
                    if result.rows_affected == 1 {
                        if let Some(job_id) = row.job_id {
                            self.recompute_eh_job_telegraph_requirement_with_policy_in_txn(
                                &txn,
                                job_id,
                                send_archive,
                            )
                            .await?;
                            self.evaluate_eh_job_liveness_in_txn(&txn, job_id, send_archive)
                                .await?;
                        }
                        return Ok(false);
                    }

                    if attempt + 1 == MAX_RETRIES {
                        anyhow::bail!(
                            "Failed to soft-cancel inactive EH download {} after {} attempts: row changed too frequently",
                            row.id,
                            MAX_RETRIES
                        );
                    }

                    match eh_download_queue::Entity::find_by_id(row.id)
                        .one(&txn)
                        .await?
                    {
                        Some(fresh) => row = fresh,
                        None => return Ok(false),
                    }
                }
                Ok(false)
            }
            .await;
            match result {
                Ok(active) => txn
                    .commit()
                    .await
                    .context("Failed to commit inactive EH download soft-cancel transaction")
                    .map(|()| active),
                Err(error) => {
                    txn.rollback()
                        .await
                        .context("Failed to roll back inactive EH download soft-cancel transaction")?;
                    Err(error)
                }
            }
        })
        .await
    }
}
