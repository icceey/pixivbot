use super::*;
use chrono::DateTime;

impl BooruEngine {
    fn has_score_fav_filter(
        subscription: &crate::db::entities::subscriptions::Model,
        engine_type: booru_client::BooruEngineType,
    ) -> bool {
        subscription.booru_filter.as_ref().is_some_and(|f| {
            f.score_min.is_some() || (f.fav_count_min.is_some() && engine_type.supports_fav_count())
        })
    }

    pub(super) async fn execute_booru_tag_task(
        &self,
        task: &crate::db::entities::tasks::Model,
    ) -> Result<()> {
        let (site_name, tags) = Self::parse_task_value(&task.value);

        let site_ctx = self
            .site_for_task_value(&task.value)
            .ok_or_else(|| anyhow::anyhow!("Unknown booru site: {}", site_name))?;

        let subscriptions = self.repo.list_subscriptions_by_task(task.id).await?;
        if subscriptions.is_empty() {
            self.schedule_next_poll(task.id, &site_ctx.config).await?;
            return Ok(());
        }

        let any_pending = subscriptions.iter().any(|sub| {
            booru_tag_subscription_state(sub).is_some_and(|s| !s.pending_queue.is_empty())
        });

        let all_pending = any_pending
            && subscriptions.iter().all(|sub| {
                booru_tag_subscription_state(sub).is_some_and(|s| !s.pending_queue.is_empty())
            });

        let (posts, reached_old) = if all_pending {
            debug!(
                "Task [{}]: all subscriptions have pending queues, skipping API fetch",
                task.id
            );
            (Vec::new(), true)
        } else {
            let active_subs: Vec<_> = subscriptions
                .iter()
                .filter(|sub| {
                    booru_tag_subscription_state(sub).is_none_or(|s| s.pending_queue.is_empty())
                })
                .collect();

            let oldest_latest_id = active_subs
                .iter()
                .filter_map(|sub| booru_tag_subscription_state(sub).map(|s| s.latest_post_id))
                .min();

            let grace_cutoff = active_subs
                .iter()
                .any(|sub| Self::has_score_fav_filter(sub, site_ctx.config.engine_type))
                .then(|| {
                    Utc::now()
                        - chrono::Duration::hours(self.booru_config.grace_window_hours as i64)
                });

            let booru_filters: Vec<Option<&BooruFilter>> = active_subs
                .iter()
                .map(|sub| sub.booru_filter.as_ref())
                .collect();
            let aggregate = BooruFilter::aggregate(&booru_filters);
            let api_tags = aggregate.to_api_tags(site_ctx.config.engine_type);

            self.fetch_posts_since(site_ctx, tags, oldest_latest_id, grace_cutoff, &api_tags)
                .await?
        };

        if posts.is_empty() && !any_pending {
            self.schedule_next_poll(task.id, &site_ctx.config).await?;
            return Ok(());
        }

        let mut has_pending_queue = false;

        for subscription in &subscriptions {
            let sub_state = booru_tag_subscription_state(subscription);

            if posts.is_empty()
                && sub_state
                    .as_ref()
                    .is_none_or(|s| s.pending_queue.is_empty())
            {
                continue;
            }

            let chat = match get_chat_if_should_notify(&self.repo, subscription.chat_id).await {
                Ok(Some(chat)) => chat,
                Ok(None) => continue,
                Err(e) => {
                    error!("Failed to process chat {}: {:#}", subscription.chat_id, e);
                    continue;
                }
            };

            match self
                .process_booru_tag_sub(
                    subscription,
                    &chat,
                    sub_state,
                    &posts,
                    reached_old,
                    site_name,
                    &site_ctx.config.base_url,
                    site_ctx.config.engine_type,
                )
                .await
            {
                Ok(Some(new_state)) => {
                    if !new_state.pending_queue.is_empty() {
                        has_pending_queue = true;
                    }
                    if let Err(e) = self
                        .repo
                        .update_subscription_latest_data(
                            subscription.id,
                            Some(SubscriptionState::BooruTag(new_state)),
                        )
                        .await
                    {
                        error!(
                            "Failed to update subscription {} state: {:#}",
                            subscription.id, e
                        );
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    error!(
                        "Failed to process booru subscription {}: {:#}",
                        subscription.id, e
                    );
                }
            }

            sleep(Duration::from_millis(INTER_SUBSCRIPTION_DELAY_MS)).await;
        }

        if has_pending_queue {
            self.schedule_drain_poll(task.id).await?;
        } else {
            self.schedule_next_poll(task.id, &site_ctx.config).await?;
        }
        Ok(())
    }

    /// Fetch posts since `oldest_latest_id` (and for score/fav-filtered tasks, back
    /// until `grace_cutoff`), capped at `MAX_FETCH_PAGES`.
    ///
    /// **Assumption**: The API returns posts sorted by ID descending (newest first).
    async fn fetch_posts_since(
        &self,
        site: &BooruSite,
        tags: &str,
        oldest_latest_id: Option<u64>,
        grace_cutoff: Option<DateTime<Utc>>,
        api_filter_tags: &[String],
    ) -> Result<(Vec<booru_client::BooruPost>, bool)> {
        let mut all_posts = Vec::new();
        let limit = site.config.page_limit;
        let mut reached_old = false;

        let query_tags = if api_filter_tags.is_empty() {
            tags.to_string()
        } else if tags.is_empty() {
            api_filter_tags.join(" ")
        } else {
            format!("{} {}", tags, api_filter_tags.join(" "))
        };

        for page in 1..=MAX_FETCH_PAGES {
            let posts = site
                .client
                .get_posts(&query_tags, limit, page)
                .await
                .context("Failed to fetch posts from booru")?;

            if posts.is_empty() {
                reached_old = true;
                break;
            }

            let reached_cursor = match oldest_latest_id {
                Some(last_id) => posts.iter().any(|p| p.id <= last_id),
                None => true,
            };
            let reached_grace_cutoff = grace_cutoff.is_some_and(|cutoff| {
                posts
                    .iter()
                    .any(|p| p.created_at.is_some_and(|created_at| created_at < cutoff))
            });
            reached_old = reached_cursor || reached_grace_cutoff;

            all_posts.extend(posts);

            if reached_old {
                break;
            }

            debug!(
                "All posts on page {} are new, fetching page {}",
                page,
                page + 1
            );
        }

        if !reached_old {
            error!(
                "Reached MAX_FETCH_PAGES ({}) for site '{}' tags '{}' without catching up to \
                 last known post (id: {:?}). Posts between the cursor and the oldest fetched \
                 post are permanently skipped.",
                MAX_FETCH_PAGES, site.config.name, tags, oldest_latest_id
            );
        }

        Ok((all_posts, reached_old))
    }

    #[allow(clippy::too_many_arguments)]
    async fn process_booru_tag_sub(
        &self,
        subscription: &crate::db::entities::subscriptions::Model,
        chat: &crate::db::entities::chats::Model,
        sub_state: Option<BooruTagState>,
        posts: &[booru_client::BooruPost],
        reached_old: bool,
        site_name: &str,
        base_url: &str,
        engine_type: booru_client::BooruEngineType,
    ) -> Result<Option<BooruTagState>> {
        let chat_id = ChatId(subscription.chat_id);
        let has_score_fav_filter = Self::has_score_fav_filter(subscription, engine_type);

        if let Some(ref state) = sub_state {
            if !state.pending_queue.is_empty() {
                return self
                    .drain_pending_queue(
                        subscription,
                        chat,
                        state,
                        has_score_fav_filter,
                        site_name,
                        base_url,
                        engine_type,
                    )
                    .await;
            }
        }

        let unique_posts = dedupe_booru_posts_by_id(posts);
        if unique_posts.is_empty() {
            return Ok(None);
        }

        let has_existing_state = sub_state.is_some();
        let prev_state = sub_state.unwrap_or_else(|| BooruTagState::cleared(0));
        let mut next_state = prev_state.clone();
        let now = Utc::now();
        let grace_cutoff =
            now - chrono::Duration::hours(self.booru_config.grace_window_hours as i64);

        if has_score_fav_filter {
            next_state.gc_and_cap_pushed(grace_cutoff, self.booru_config.hot_posts_cap);
        } else {
            next_state.pushed_posts.clear();
        }

        let pushed_ids: HashSet<u64> = next_state.pushed_posts.iter().map(|p| p.id).collect();
        let candidate_posts: Vec<&booru_client::BooruPost> = if has_existing_state {
            unique_posts
                .iter()
                .copied()
                .filter(|p| p.id > next_state.latest_post_id && !pushed_ids.contains(&p.id))
                .collect()
        } else {
            // First run: only consider the single newest post so we don't spam history.
            unique_posts
                .iter()
                .copied()
                .max_by_key(|p| p.id)
                .into_iter()
                .collect()
        };

        if candidate_posts.is_empty() {
            return Ok((has_existing_state && next_state != prev_state).then_some(next_state));
        }

        let newest_id = candidate_posts.iter().map(|p| p.id).max().unwrap_or(0);

        if !reached_old && has_existing_state {
            let oldest_fetched = candidate_posts.iter().map(|p| p.id).min().unwrap_or(0);
            warn!(
                "Catch-up overflow for sub {} chat {}: floor cursor is {} (newest fetched {}), \
                 posts in range {}..{} may have been missed (MAX_FETCH_PAGES exhausted)",
                subscription.id,
                chat_id,
                next_state.latest_post_id,
                newest_id,
                next_state.latest_post_id + 1,
                oldest_fetched.saturating_sub(1),
            );
        }

        // Plain subscriptions advance cursor immediately; score/fav subscriptions anchor
        // the floor just below the initial candidate on first run so older history stays
        // excluded while an unripened candidate from a shared lower-threshold task stays eligible.
        if !has_score_fav_filter {
            next_state.latest_post_id = next_state.latest_post_id.max(newest_id);
        } else if !has_existing_state {
            next_state.latest_post_id = next_state.latest_post_id.max(newest_id.saturating_sub(1));
        }

        let filtered = self.apply_booru_filters(subscription, chat, &candidate_posts, engine_type);
        let mut sendable: Vec<&booru_client::BooruPost> = filtered
            .into_iter()
            .filter(|p| {
                if booru_post_has_image_url(p) {
                    true
                } else {
                    debug!(
                        "No image URL for booru post {} (sub {} chat {}), skipping",
                        p.id, subscription.id, chat_id
                    );
                    false
                }
            })
            .collect();
        // Deliver oldest qualifying post first so chat order is chronological and
        // cap eviction never jumps the floor cursor ahead of queued overflow posts.
        sendable.sort_by_key(|p| p.id);

        let max_push = if has_score_fav_filter {
            MAX_GRACE_PUSH_PER_TICK
        } else {
            1
        };

        for (idx, post) in sendable.iter().enumerate() {
            if idx >= max_push {
                next_state
                    .pending_queue
                    .extend(sendable[idx..].iter().map(|p| Self::post_to_queued(p)));
                break;
            }
            if idx > 0 {
                sleep(Duration::from_millis(INTER_SUBSCRIPTION_DELAY_MS)).await;
            }

            let send_ok = self
                .push_single_post(
                    chat_id,
                    subscription.id,
                    post,
                    chat,
                    site_name,
                    base_url,
                    engine_type,
                )
                .await;

            if send_ok {
                if has_score_fav_filter {
                    next_state.record_pushed(post.id, now);
                }
            } else if self.max_retry_count > 0 {
                next_state
                    .pending_queue
                    .extend(sendable[idx..].iter().map(|p| Self::post_to_queued(p)));
                next_state.retry_count = 1;
                break;
            } else {
                warn!(
                    "Retry disabled (max_retry_count={}), abandoning failed booru post {} for sub {} chat {}",
                    self.max_retry_count, post.id, subscription.id, chat_id
                );
                if has_score_fav_filter {
                    next_state.record_pushed(post.id, now);
                }
                next_state
                    .pending_queue
                    .extend(sendable[idx + 1..].iter().map(|p| Self::post_to_queued(p)));
                break;
            }
        }

        if has_score_fav_filter {
            next_state.gc_and_cap_pushed(grace_cutoff, self.booru_config.hot_posts_cap);
        }

        if has_existing_state && next_state == prev_state {
            Ok(None)
        } else {
            Ok(Some(next_state))
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn drain_pending_queue(
        &self,
        subscription: &crate::db::entities::subscriptions::Model,
        chat: &crate::db::entities::chats::Model,
        state: &BooruTagState,
        has_score_fav_filter: bool,
        site_name: &str,
        base_url: &str,
        engine_type: booru_client::BooruEngineType,
    ) -> Result<Option<BooruTagState>> {
        let chat_id = ChatId(subscription.chat_id);
        let now = Utc::now();
        let grace_cutoff =
            now - chrono::Duration::hours(self.booru_config.grace_window_hours as i64);
        let mut next_state = state.clone();

        let finish_front = |state: &mut BooruTagState| {
            let front = state.pending_queue.remove(0);
            state.retry_count = 0;
            if has_score_fav_filter {
                state.record_pushed(front.id, now);
                state.gc_and_cap_pushed(grace_cutoff, self.booru_config.hot_posts_cap);
            }
        };

        if next_state.should_abandon_front(self.max_retry_count) {
            warn!(
                "Abandoning queued booru post {} for sub {} chat {} (failed attempts {}, max_retry_count={})",
                next_state.pending_queue[0].id,
                subscription.id,
                chat_id,
                next_state.retry_count,
                self.max_retry_count
            );
            finish_front(&mut next_state);
            return Ok(Some(next_state));
        }

        let first = &next_state.pending_queue[0];
        let image_urls = queued_booru_post_image_urls(first);

        if image_urls.is_empty() {
            warn!(
                "No image URL for queued booru post {} (sub {} chat {}), removing from queue",
                first.id, subscription.id, chat_id
            );
            finish_front(&mut next_state);
            return Ok(Some(next_state));
        }

        let caption_text = caption::build_booru_caption(
            &Self::queued_to_booru_post(first),
            site_name,
            base_url,
            engine_type,
        );

        let queued_rating = booru_client::BooruRating::from_short_str(&first.rating);
        let has_spoiler = sensitive::should_blur_booru(chat, &first.tags, queued_rating);

        let mut successful_send = None;
        for url in image_urls {
            let image_url = url.to_owned();
            let send_result = self
                .notifier
                .notify_with_images(
                    chat_id,
                    &[image_url],
                    Some(&caption_text),
                    has_spoiler,
                    &DownloadButtonConfig::for_booru_chat(site_name, first.id, chat),
                    None,
                )
                .await;
            if send_result.is_complete_success() {
                successful_send = Some(send_result);
                break;
            }
        }

        if let Some(send_result) = successful_send {
            save_first_message_record(
                &self.repo,
                chat_id,
                subscription.id,
                send_result.first_message_id,
                None,
            )
            .await;

            finish_front(&mut next_state);
            return Ok(Some(next_state));
        }

        let new_retry_count = next_state.retry_count.saturating_add(1);
        if self.max_retry_count <= 0 || i32::from(new_retry_count) > self.max_retry_count {
            warn!(
                "Abandoning queued booru post {} for sub {} chat {} after {} failed attempt(s) (max_retry_count={})",
                next_state.pending_queue[0].id,
                subscription.id,
                chat_id,
                new_retry_count,
                self.max_retry_count
            );
            finish_front(&mut next_state);
        } else {
            next_state.retry_count = new_retry_count;
        }
        Ok(Some(next_state))
    }
}
