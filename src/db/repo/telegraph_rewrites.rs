use super::Repo;
use crate::db::entities::telegraph_rewrites;
use anyhow::{Context, Result};
use chrono::Utc;
use sea_orm::{ConnectionTrait, DbBackend, FromQueryResult, Statement};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TelegraphRewriteRetryOutcome {
    RetryScheduled,
    TerminalFailure,
    Stale,
}

impl Repo {
    pub async fn enqueue_telegraph_rewrite(
        &self,
        payload_json: String,
        delay_sec: u64,
    ) -> Result<i64> {
        let now = Utc::now().timestamp();
        let delay = i64::try_from(delay_sec).unwrap_or(i64::MAX);
        let rewrite_after = now.saturating_add(delay);
        let result = self
            .db
            .execute(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "INSERT INTO telegraph_rewrites (payload_json, rewrite_after, created_at)
                 VALUES (?, ?, ?)",
                [payload_json.into(), rewrite_after.into(), now.into()],
            ))
            .await
            .context("Failed to enqueue Telegraph rewrite")?;
        Ok(result.last_insert_id() as i64)
    }

    /// Claim the next due pending, retryable, or stale-claimed Telegraph rewrite.
    ///
    /// State representation using the table's timestamp columns:
    /// - Pending initial:  `rewritten_at IS NULL, started_at IS NULL, next_retry_at IS NULL, error IS NULL`
    /// - Claimed:          `rewritten_at IS NULL, started_at = generation, next_retry_at IS NULL`
    /// - Pending retry:    `rewritten_at IS NULL, started_at = prev_gen, next_retry_at = deadline`
    /// - Done:             `rewritten_at = done_ts, started_at IS NULL, next_retry_at IS NULL, error IS NULL`
    /// - Terminal failure: `rewritten_at IS NULL, started_at IS NULL, next_retry_at IS NULL, error IS NOT NULL`
    ///
    /// `started_at` advances monotonically across retries and stale recoveries so
    /// completions or retries from an older generation are rejected.
    pub async fn claim_next_due_telegraph_rewrite(
        &self,
        stale_after_sec: i64,
    ) -> Result<Option<telegraph_rewrites::Model>> {
        let now = Utc::now().timestamp();
        let stale_cutoff = now.saturating_sub(stale_after_sec.max(0));
        telegraph_rewrites::Model::find_by_statement(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "UPDATE telegraph_rewrites
             SET started_at = MAX(?1, COALESCE(started_at + 1, ?1)),
                 next_retry_at = NULL
             WHERE id = (
                 SELECT id FROM telegraph_rewrites
                 WHERE rewritten_at IS NULL
                   AND rewrite_after <= ?1
                   AND (
                       (started_at IS NULL AND next_retry_at IS NULL AND error IS NULL)
                       OR (next_retry_at IS NOT NULL AND next_retry_at <= ?1)
                       OR (started_at IS NOT NULL AND next_retry_at IS NULL AND started_at <= ?2)
                   )
                 ORDER BY COALESCE(next_retry_at, rewrite_after) ASC, id ASC
                 LIMIT 1
             )
             RETURNING id, payload_json, rewrite_after, started_at, next_retry_at, retry_count, error, rewritten_at, created_at",
            [now.into(), stale_cutoff.into()],
        ))
        .one(&self.db)
        .await
        .context("Failed to claim next due Telegraph rewrite")
    }

    /// Complete a claimed Telegraph rewrite if `generation` still owns the claim.
    pub async fn mark_telegraph_rewrite_done(&self, id: i64, generation: i64) -> Result<bool> {
        let now = Utc::now().timestamp();
        let result = self
            .db
            .execute(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "UPDATE telegraph_rewrites
                 SET rewritten_at = ?1,
                     started_at = NULL,
                     next_retry_at = NULL,
                     error = NULL
                 WHERE id = ?2
                   AND rewritten_at IS NULL
                   AND started_at = ?3
                   AND next_retry_at IS NULL",
                [now.into(), id.into(), generation.into()],
            ))
            .await
            .context("Failed to mark Telegraph rewrite done")?;
        Ok(result.rows_affected() == 1)
    }

    /// Record a failed rewrite attempt for `generation`. Schedules an exponential
    /// backoff retry (120s doubled per retry, capped at 86400s) while within
    /// `max_retry_count`, or marks the row terminally failed once exhausted.
    pub async fn schedule_telegraph_rewrite_retry(
        &self,
        id: i64,
        generation: i64,
        error: &str,
        max_retry_count: u8,
    ) -> Result<TelegraphRewriteRetryOutcome> {
        let Some(row) =
            telegraph_rewrites::Model::find_by_statement(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "SELECT id, payload_json, rewrite_after, started_at, next_retry_at, retry_count, error, rewritten_at, created_at
                 FROM telegraph_rewrites
                 WHERE id = ?1
                   AND rewritten_at IS NULL
                   AND started_at = ?2
                   AND next_retry_at IS NULL",
                [id.into(), generation.into()],
            ))
            .one(&self.db)
            .await
            .context("Failed to fetch claimed Telegraph rewrite for retry")?
        else {
            return Ok(TelegraphRewriteRetryOutcome::Stale);
        };

        let next_retry_count = row
            .retry_count
            .checked_add(1)
            .context("Telegraph rewrite retry count overflow")?;
        let terminal = next_retry_count > i32::from(max_retry_count);

        let result = if terminal {
            self.db
                .execute(Statement::from_sql_and_values(
                    DbBackend::Sqlite,
                    "UPDATE telegraph_rewrites
                     SET started_at = NULL,
                         next_retry_at = NULL,
                         retry_count = ?1,
                         error = ?2
                     WHERE id = ?3
                       AND rewritten_at IS NULL
                       AND started_at = ?4
                       AND next_retry_at IS NULL
                       AND retry_count = ?5",
                    [
                        next_retry_count.into(),
                        error.into(),
                        id.into(),
                        generation.into(),
                        row.retry_count.into(),
                    ],
                ))
                .await
                .context("Failed to mark Telegraph rewrite terminally failed")?
        } else {
            let now = Utc::now().timestamp();
            let next_retry_at = now.saturating_add(Self::backoff_delay_secs(next_retry_count));
            self.db
                .execute(Statement::from_sql_and_values(
                    DbBackend::Sqlite,
                    "UPDATE telegraph_rewrites
                     SET next_retry_at = ?1,
                         retry_count = ?2,
                         error = ?3
                     WHERE id = ?4
                       AND rewritten_at IS NULL
                       AND started_at = ?5
                       AND next_retry_at IS NULL
                       AND retry_count = ?6",
                    [
                        next_retry_at.into(),
                        next_retry_count.into(),
                        error.into(),
                        id.into(),
                        generation.into(),
                        row.retry_count.into(),
                    ],
                ))
                .await
                .context("Failed to schedule Telegraph rewrite retry")?
        };

        if result.rows_affected() != 1 {
            return Ok(TelegraphRewriteRetryOutcome::Stale);
        }
        Ok(if terminal {
            TelegraphRewriteRetryOutcome::TerminalFailure
        } else {
            TelegraphRewriteRetryOutcome::RetryScheduled
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::repo::tests_helpers::setup_test_db;
    use sea_orm::EntityTrait;

    #[tokio::test]
    async fn claim_recovers_stale_claims_fences_stale_generations_and_terminates_after_backoff(
    ) -> Result<()> {
        let repo = setup_test_db().await?;
        let id = repo
            .enqueue_telegraph_rewrite(r#"{"pages":[]}"#.into(), 0)
            .await?;

        // Concurrent claims must grant exclusive ownership to exactly one caller.
        let (left, right) = tokio::join!(
            repo.claim_next_due_telegraph_rewrite(600),
            repo.claim_next_due_telegraph_rewrite(600),
        );
        let first_claim = match (left?, right?) {
            (Some(row), None) | (None, Some(row)) => row,
            other => panic!("expected exactly one claim, got {other:?}"),
        };
        assert_eq!(first_claim.id, id);
        let gen1 = first_claim.started_at.unwrap();

        // While active (non-stale), another claim returns None.
        assert!(repo.claim_next_due_telegraph_rewrite(600).await?.is_none());

        // Simulate stale claim older than stale_after_sec.
        let stale_ts = Utc::now().timestamp() - 700;
        repo.db
            .execute(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "UPDATE telegraph_rewrites SET started_at = ? WHERE id = ?",
                [stale_ts.into(), id.into()],
            ))
            .await?;
        let recovered = repo
            .claim_next_due_telegraph_rewrite(600)
            .await?
            .expect("stale claim must be recovered");
        let gen2 = recovered.started_at.unwrap();
        assert!(gen2 > stale_ts);
        assert!(gen2 >= gen1);

        // Zombie worker from stale_ts cannot complete or reschedule the recovered claim.
        assert!(!repo.mark_telegraph_rewrite_done(id, stale_ts).await?);
        assert_eq!(
            repo.schedule_telegraph_rewrite_retry(id, stale_ts, "stale err", 2)
                .await?,
            TelegraphRewriteRetryOutcome::Stale
        );

        // First failure (retry_count 0 -> 1, max 2): schedules retry #1 with 120s backoff.
        let before_retry1 = Utc::now().timestamp();
        assert_eq!(
            repo.schedule_telegraph_rewrite_retry(id, gen2, "http 500", 2)
                .await?,
            TelegraphRewriteRetryOutcome::RetryScheduled
        );
        let row_after_r1 = telegraph_rewrites::Entity::find_by_id(id)
            .one(repo.db())
            .await?
            .unwrap();
        assert_eq!(row_after_r1.retry_count, 1);
        assert_eq!(row_after_r1.error.as_deref(), Some("http 500"));
        let retry1_at = row_after_r1.next_retry_at.unwrap();
        assert!((before_retry1 + 120..=Utc::now().timestamp() + 120).contains(&retry1_at));
        // Not claimable before next_retry_at, even with stale_after_sec = 0.
        assert!(repo.claim_next_due_telegraph_rewrite(0).await?.is_none());
        // Duplicate completion/retry from gen2 is rejected while pending retry.
        assert!(!repo.mark_telegraph_rewrite_done(id, gen2).await?);

        // Expire retry #1 and claim again: generation advances monotonically even within same second.
        repo.db
            .execute(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "UPDATE telegraph_rewrites SET next_retry_at = 0 WHERE id = ?",
                [id.into()],
            ))
            .await?;
        let retry1_claim = repo
            .claim_next_due_telegraph_rewrite(600)
            .await?
            .expect("due retry #1 must be claimed");
        let gen3 = retry1_claim.started_at.unwrap();
        assert!(gen3 > gen2);

        // Second failure (retry_count 1 -> 2, max 2): schedules retry #2 with 240s backoff.
        let before_retry2 = Utc::now().timestamp();
        assert_eq!(
            repo.schedule_telegraph_rewrite_retry(id, gen3, "http 502", 2)
                .await?,
            TelegraphRewriteRetryOutcome::RetryScheduled
        );
        let row_after_r2 = telegraph_rewrites::Entity::find_by_id(id)
            .one(repo.db())
            .await?
            .unwrap();
        let retry2_at = row_after_r2.next_retry_at.unwrap();
        assert!((before_retry2 + 240..=Utc::now().timestamp() + 240).contains(&retry2_at));

        // Expire retry #2 and fail a third time (retry_count 2 -> 3 > max 2): terminal failure.
        repo.db
            .execute(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "UPDATE telegraph_rewrites SET next_retry_at = 0 WHERE id = ?",
                [id.into()],
            ))
            .await?;
        let retry2_claim = repo
            .claim_next_due_telegraph_rewrite(600)
            .await?
            .expect("due retry #2 must be claimed");
        let gen4 = retry2_claim.started_at.unwrap();
        assert!(gen4 > gen3);
        assert_eq!(
            repo.schedule_telegraph_rewrite_retry(id, gen4, "http 503", 2)
                .await?,
            TelegraphRewriteRetryOutcome::TerminalFailure
        );

        let terminal = telegraph_rewrites::Entity::find_by_id(id)
            .one(repo.db())
            .await?
            .unwrap();
        assert!(terminal.rewritten_at.is_none());
        assert!(terminal.started_at.is_none());
        assert!(terminal.next_retry_at.is_none());
        assert_eq!(terminal.retry_count, 3);
        assert_eq!(terminal.error.as_deref(), Some("http 503"));
        // Terminal failure row is never reclaimed.
        assert!(repo.claim_next_due_telegraph_rewrite(0).await?.is_none());
        Ok(())
    }
}
