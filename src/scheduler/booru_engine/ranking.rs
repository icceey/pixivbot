use super::*;

impl BooruEngine {
    pub(super) async fn execute_booru_ranking_task(
        &self,
        task: &crate::db::entities::tasks::Model,
    ) -> Result<()> {
        let key = BooruTaskKey::parse(&task.value)
            .ok_or_else(|| anyhow::anyhow!("Invalid ranking task_value: {}", task.value))?;
        let site_ctx = self
            .registry
            .get(&key.site)
            .ok_or_else(|| anyhow::anyhow!("Unknown site in ranking task: {}", key.site))?;
        let mode = key
            .ranking
            .clone()
            .ok_or_else(|| anyhow::anyhow!("Ranking task missing mode: {}", task.value))?;

        let subscriptions = self.repo.list_subscriptions_by_task(task.id).await?;
        if subscriptions.is_empty() {
            self.schedule_ranking_next_poll(task.id, &mode).await?;
            return Ok(());
        }

        let posts = match &mode {
            BooruRankingMode::Orderby(kind) => {
                let order_tag = Self::orderby_tag_for(site_ctx.config.engine_type, *kind);
                let api_filter_tags: Vec<Option<&BooruFilter>> = subscriptions
                    .iter()
                    .map(|s| s.booru_filter.as_ref())
                    .collect();
                let aggregate = BooruFilter::aggregate(&api_filter_tags);

                let mut parts = Vec::new();
                if !key.tags.is_empty() {
                    parts.push(key.tags.clone());
                }
                parts.push(order_tag);
                for t in aggregate.to_api_tags(site_ctx.config.engine_type) {
                    parts.push(t);
                }

                let query = parts.join(" ");
                site_ctx
                    .client
                    .get_posts(&query, self.booru_config.ranking_top_n, 1)
                    .await
                    .context("Failed to fetch ranking posts")?
            }
            BooruRankingMode::Popular(scale) => site_ctx
                .client
                .get_popular_posts(*scale, self.booru_config.ranking_top_n)
                .await
                .context("Failed to fetch popular ranking posts")?,
            BooruRankingMode::Interval(_) => {
                let aggregate_filter = BooruFilter::aggregate(
                    &subscriptions
                        .iter()
                        .map(|s| s.booru_filter.as_ref())
                        .collect::<Vec<_>>(),
                );
                let mut query = key.tags.clone();
                if !aggregate_filter.is_empty() {
                    let api_tags = aggregate_filter.to_api_tags(site_ctx.config.engine_type);
                    if !query.is_empty() && !api_tags.is_empty() {
                        query.push(' ');
                    }
                    query.push_str(&api_tags.join(" "));
                }

                let mut posts = site_ctx
                    .client
                    .get_posts(&query, self.booru_config.ranking_top_n * 3, 1)
                    .await
                    .context("Failed to fetch interval ranking posts")?;
                use rand::seq::SliceRandom;
                let mut rng = rand::rng();
                posts.shuffle(&mut rng);
                posts.truncate(self.booru_config.ranking_top_n as usize);
                posts
            }
        };

        // `posts` is constant for this task; build the deduplicated reference vec once and reuse
        // across all subscriptions to avoid per-subscription allocations.
        let post_refs = dedupe_booru_posts_by_id(&posts);

        for sub in &subscriptions {
            let chat = match get_chat_if_should_notify(&self.repo, sub.chat_id).await {
                Ok(Some(c)) => c,
                Ok(None) => continue,
                Err(e) => {
                    error!("chat fetch failed: {:#}", e);
                    continue;
                }
            };

            let state =
                booru_ranking_subscription_state(sub).unwrap_or_else(|| BooruRankingState {
                    pushed_ids: Vec::new(),
                    retry_count: 0,
                    pending_post: None,
                    failed_attempts: Vec::new(),
                });

            let filtered: Vec<&booru_client::BooruPost> =
                self.apply_booru_filters(sub, &chat, &post_refs, site_ctx.config.engine_type);
            let new_posts: Vec<&booru_client::BooruPost> = filtered
                .iter()
                .copied()
                .filter(|p| !state.pushed_ids.contains(&p.id))
                .take(MAX_RANKING_PUSH_PER_TICK)
                .collect();

            if new_posts.is_empty() {
                continue;
            }

            let mut new_state = state.clone();
            for post in &new_posts {
                let sent = self
                    .push_single_post(
                        ChatId(sub.chat_id),
                        sub.id,
                        post,
                        &chat,
                        &key.site,
                        &site_ctx.config.base_url,
                        site_ctx.config.engine_type,
                    )
                    .await;
                if sent {
                    new_state.pushed_ids.push(post.id);
                    new_state.failed_attempts.retain(|(id, _)| *id != post.id);
                } else {
                    let entry = new_state
                        .failed_attempts
                        .iter_mut()
                        .find(|(id, _)| *id == post.id);
                    let attempts = match entry {
                        Some((_, n)) => {
                            *n = n.saturating_add(1);
                            *n
                        }
                        None => {
                            new_state.failed_attempts.push((post.id, 1));
                            1
                        }
                    };
                    if attempts >= MAX_RANKING_SEND_ATTEMPTS {
                        warn!(
                            "Abandoning ranking post {} for sub {} after {} send failures",
                            post.id, sub.id, attempts
                        );
                        new_state.pushed_ids.push(post.id);
                        new_state.failed_attempts.retain(|(id, _)| *id != post.id);
                    }
                }
                sleep(Duration::from_millis(INTER_SUBSCRIPTION_DELAY_MS)).await;
            }

            // Deduplicate while preserving insertion order (oldest push at front,
            // newest at back). This ensures trim_pushed drops truly oldest entries
            // rather than lowest-ID entries that sort_unstable() would place first.
            let mut seen = std::collections::HashSet::new();
            new_state.pushed_ids.retain(|id| seen.insert(*id));

            // GC: drop failed_attempts for posts that fell out of the current ranking.
            // Must use the full filtered ranking, not just the push batch, so that
            // a post still present in the ranking but outside MAX_RANKING_PUSH_PER_TICK
            // retains its counter and is not retried from scratch on the next tick.
            let current_ids: std::collections::HashSet<u64> =
                filtered.iter().map(|p| p.id).collect();
            gc_failed_attempts(&mut new_state.failed_attempts, &current_ids);

            new_state.trim_pushed(self.booru_config.ranking_pushed_cap);
            if let Err(e) = self
                .repo
                .update_subscription_latest_data(
                    sub.id,
                    Some(SubscriptionState::BooruRanking(new_state)),
                )
                .await
            {
                error!("update sub state failed: {:#}", e);
            }
        }

        self.schedule_ranking_next_poll(task.id, &mode).await?;
        Ok(())
    }

    fn orderby_tag_for(engine: booru_client::BooruEngineType, kind: OrderbyKind) -> String {
        match engine {
            booru_client::BooruEngineType::Gelbooru => match kind {
                OrderbyKind::Score => "sort:score".into(),
                OrderbyKind::Fav => {
                    warn!("Gelbooru does not support order=fav; falling back to sort:score");
                    "sort:score".into()
                }
                OrderbyKind::Random => "sort:random".into(),
            },
            _ => match kind {
                OrderbyKind::Score => "order:score".into(),
                OrderbyKind::Fav => "order:favcount".into(),
                OrderbyKind::Random => "order:random".into(),
            },
        }
    }

    async fn schedule_ranking_next_poll(
        &self,
        task_id: i32,
        mode: &BooruRankingMode,
    ) -> Result<()> {
        let interval = match mode {
            BooruRankingMode::Orderby(_) => chrono::Duration::hours(2),
            BooruRankingMode::Popular(PopularScale::Day) => chrono::Duration::hours(12),
            BooruRankingMode::Popular(PopularScale::Week) => chrono::Duration::days(3),
            BooruRankingMode::Popular(PopularScale::Month) => chrono::Duration::days(7),
            BooruRankingMode::Interval(interval_key) => {
                // Defense-in-depth: /brand validates 5min..30days at parse time, but
                // clamp here too in case a malformed task_value reaches the scheduler
                // (manual DB edits, future bugs, etc.) — prevents tight polling loops.
                let min_interval = chrono::Duration::minutes(5);
                let max_interval = chrono::Duration::days(30);
                let parsed = parse_duration_key(interval_key).unwrap_or_else(|| {
                    warn!("Invalid duration {}, defaulting to 6h", interval_key);
                    chrono::Duration::hours(6)
                });
                parsed.clamp(min_interval, max_interval)
            }
        };
        let next = Local::now() + interval;
        self.repo.update_task_after_poll(task_id, next).await?;
        Ok(())
    }
}

/// Remove entries from `failed_attempts` whose post IDs are no longer present
/// in the current ranking set. Should be keyed on the FULL filtered ranking,
/// not just the current push batch, so that posts outside the batch retain
/// their counters across ticks.
fn gc_failed_attempts(
    failed_attempts: &mut Vec<(u64, u8)>,
    current_ranking_ids: &std::collections::HashSet<u64>,
) {
    failed_attempts.retain(|(id, _)| current_ranking_ids.contains(id));
}
