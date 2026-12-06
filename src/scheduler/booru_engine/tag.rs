use super::*;

impl BooruEngine {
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
            // Use the oldest latest_post_id across ALL subscriptions (including
            // those with pending queues) so that when a pending sub's queue drains,
            // it can still process newly fetched posts from its cursor position.
            let oldest_latest_id = subscriptions
                .iter()
                .filter_map(|sub| {
                    let state = booru_tag_subscription_state(sub)?;
                    Some(state.latest_post_id)
                })
                .min();

            let booru_filters: Vec<Option<&BooruFilter>> = subscriptions
                .iter()
                .filter(|sub| {
                    booru_tag_subscription_state(sub).is_none_or(|s| s.pending_queue.is_empty())
                })
                .map(|sub| sub.booru_filter.as_ref())
                .collect();
            let aggregate = BooruFilter::aggregate(&booru_filters);
            let api_tags = aggregate.to_api_tags(site_ctx.config.engine_type);

            self.fetch_posts_since(site_ctx, tags, oldest_latest_id, &api_tags)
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

    /// Fetch posts since the given ID. Returns `(posts, reached_old)` where
    /// `reached_old` indicates whether we successfully fetched back to (or past)
    /// the `oldest_latest_id`. When `false`, some posts between the cursor and
    /// the oldest fetched post may have been missed due to the MAX_FETCH_PAGES limit.
    ///
    /// **Assumption**: The API returns posts sorted by ID descending (newest first).
    /// This is the default behavior for Moebooru, Danbooru, and Gelbooru.
    /// If a future engine returns differently-ordered results, the pagination
    /// termination logic (checking `p.id <= last_id`) will malfunction.
    async fn fetch_posts_since(
        &self,
        site: &BooruSite,
        tags: &str,
        oldest_latest_id: Option<u64>,
        api_filter_tags: &[String],
    ) -> Result<(Vec<booru_client::BooruPost>, bool)> {
        let mut all_posts = Vec::new();
        let limit = site.config.page_limit;
        let mut reached_old = false;

        let query_tags = if api_filter_tags.is_empty() {
            tags.to_string()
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

            reached_old = match oldest_latest_id {
                Some(last_id) => posts.iter().any(|p| p.id <= last_id),
                None => true,
            };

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

        if let Some(ref state) = sub_state {
            if !state.pending_queue.is_empty() {
                return self
                    .drain_pending_queue(
                        subscription,
                        chat,
                        state,
                        site_name,
                        base_url,
                        engine_type,
                    )
                    .await;
            }
        }

        let has_score_fav_filter = subscription.booru_filter.as_ref().is_some_and(|f| {
            f.score_min.is_some() || (f.fav_count_min.is_some() && engine_type.supports_fav_count())
        });

        let has_existing_state = sub_state.is_some();
        let prev_state = sub_state.unwrap_or_else(|| BooruTagState::cleared(0));
        let latest_id = prev_state.latest_post_id;
        let unique_posts = dedupe_booru_posts_by_id(posts);

        if !has_score_fav_filter {
            let new_posts: Vec<&booru_client::BooruPost> = if has_existing_state {
                unique_posts
                    .iter()
                    .copied()
                    .filter(|p| p.id > latest_id)
                    .collect()
            } else {
                unique_posts.iter().take(1).copied().collect()
            };

            if new_posts.is_empty() {
                return Ok(None);
            }

            let newest_id = new_posts.iter().map(|p| p.id).max().unwrap_or(0);

            if !reached_old && has_existing_state {
                let oldest_fetched = new_posts.iter().map(|p| p.id).min().unwrap_or(0);
                warn!(
                    "Catch-up overflow for sub {} chat {}: advancing cursor from {} to {} \
                     but posts in range {}..{} may have been missed (MAX_FETCH_PAGES exhausted)",
                    subscription.id,
                    ChatId(subscription.chat_id),
                    latest_id,
                    newest_id,
                    latest_id + 1,
                    oldest_fetched.saturating_sub(1),
                );
            }

            let filtered = self.apply_booru_filters(subscription, chat, &new_posts, engine_type);

            if filtered.is_empty() {
                return Ok(Some(BooruTagState::cleared(newest_id)));
            }

            // Queue remaining posts for later delivery (applies to all modes).
            // Filter out posts without any image URL at construction time to avoid
            // tick-by-tick drain of permanently unsendable posts.
            let queue: Vec<QueuedBooruPost> = filtered
                .iter()
                .skip(1)
                .filter(|p| booru_post_has_image_url(p))
                .map(|p| Self::post_to_queued(p))
                .collect();

            let Some(first) = filtered.first() else {
                return Ok(Some(BooruTagState::cleared(newest_id)));
            };

            // Check if the first post has a sendable image URL. If not, skip it
            // rather than queueing it for retry (it will never become sendable).
            let has_image = booru_post_has_image_url(first);

            if !has_image {
                warn!(
                    "No image URL for booru post {} (sub {} chat {}), skipping",
                    first.id, subscription.id, chat_id
                );
                return Ok(Some(BooruTagState {
                    latest_post_id: newest_id,
                    pending_queue: queue,
                    retry_count: 0,
                    hot_posts: Vec::new(),
                }));
            }

            let send_ok = self
                .push_single_post(
                    chat_id,
                    subscription.id,
                    first,
                    chat,
                    site_name,
                    base_url,
                    engine_type,
                )
                .await;

            return Ok(Some(BooruTagState {
                latest_post_id: newest_id,
                pending_queue: if send_ok {
                    queue
                } else {
                    // Failed: put the unsent post back at the front of the queue
                    let mut full_queue = vec![Self::post_to_queued(first)];
                    full_queue.extend(queue);
                    full_queue
                },
                retry_count: if send_ok { 0 } else { 1 },
                hot_posts: Vec::new(),
            }));
        }

        let grace_window = chrono::Duration::hours(self.booru_config.grace_window_hours as i64);
        let now = Utc::now();
        let cutoff = now - grace_window;

        // GC: drop hot posts older than grace window. For pushed entries being
        // GC'd, advance the floor cursor to prevent re-push if they still appear
        // in API results after eviction (cursor may have been held back by them).
        let (live_hot, gc_hot): (Vec<HotPost>, Vec<HotPost>) = prev_state
            .hot_posts
            .into_iter()
            .partition(|h| h.first_seen >= cutoff);
        let gc_pushed_max = gc_hot
            .iter()
            .filter(|h| h.pushed)
            .map(|h| h.id)
            .max()
            .unwrap_or(0);
        let mut latest_id = latest_id.max(gc_pushed_max);
        let mut hot_posts = live_hot;

        let hot_ids: HashSet<u64> = hot_posts.iter().map(|h| h.id).collect();
        let mut candidate_posts: Vec<&booru_client::BooruPost> = unique_posts
            .iter()
            .copied()
            .filter(|p| p.id > latest_id || hot_ids.contains(&p.id))
            // Mirror non-grace path (line ~653): skip posts without any image URL
            // upfront. Letting them through would consume MAX_GRACE_SEND_ATTEMPTS
            // failed sends and pin the cursor at (post_id - 1) for the entire
            // grace window, since they're permanently unsendable.
            .filter(|p| booru_post_has_image_url(p))
            .collect();
        // Mirror non-grace first-run behavior (line ~617): on a brand-new
        // subscription (no prior state), only consider the single newest post
        // to avoid spamming the chat with the entire fetched window.
        if !has_existing_state {
            candidate_posts = candidate_posts
                .into_iter()
                .max_by_key(|p| p.id)
                .into_iter()
                .collect();
        }

        let filtered_now =
            self.apply_booru_filters(subscription, chat, &candidate_posts, engine_type);
        let filtered_set: HashSet<u64> = filtered_now.iter().map(|p| p.id).collect();

        // Precompute O(1) lookup sets to avoid O(n*m) scans of hot_posts
        // across per-post filters in the to_push and add-to-hot loops below.
        // hot_posts is capped at hot_posts_cap (default 500), candidate_posts
        // can span MAX_FETCH_PAGES — naive .iter().any() compounds quickly.
        let hot_pushed_ids: HashSet<u64> = hot_posts
            .iter()
            .filter(|h| h.pushed)
            .map(|h| h.id)
            .collect();
        let mut hot_all_ids: HashSet<u64> = hot_posts.iter().map(|h| h.id).collect();

        let to_push: Vec<&booru_client::BooruPost> = candidate_posts
            .iter()
            .copied()
            .filter(|p| filtered_set.contains(&p.id) && !hot_pushed_ids.contains(&p.id))
            .take(MAX_GRACE_PUSH_PER_TICK)
            .collect();

        for post in &to_push {
            let sent = self
                .push_single_post(
                    ChatId(subscription.chat_id),
                    subscription.id,
                    post,
                    chat,
                    site_name,
                    base_url,
                    engine_type,
                )
                .await;
            if sent {
                if let Some(h) = hot_posts.iter_mut().find(|h| h.id == post.id) {
                    h.pushed = true;
                } else {
                    hot_posts.push(HotPost {
                        id: post.id,
                        first_seen: now,
                        pushed: true,
                        attempts: 0,
                    });
                }
            } else if let Some(h) = hot_posts.iter_mut().find(|h| h.id == post.id) {
                h.attempts = h.attempts.saturating_add(1);
                if h.attempts >= MAX_GRACE_SEND_ATTEMPTS {
                    h.pushed = true;
                }
            } else {
                hot_posts.push(HotPost {
                    id: post.id,
                    first_seen: now,
                    pushed: false,
                    attempts: 1,
                });
            }
            sleep(Duration::from_millis(INTER_SUBSCRIPTION_DELAY_MS)).await;
        }

        for post in &candidate_posts {
            // Only add NEW posts to the score/fav grace window if they fail
            // *transient* (ripening) filters. Posts that fail PERMANENT filters
            // (rating / excluded tags) can never become eligible, and tracking
            // them in `hot_posts` would pin `min_hot.saturating_sub(1)` and
            // hold the cursor back for the entire grace window — increasing
            // the chance of hitting `MAX_FETCH_PAGES` and skipping posts.
            // Existing `hot_posts` entries are preserved unconditionally
            // because they may already be ripening.
            if !filtered_set.contains(&post.id)
                && !hot_all_ids.contains(&post.id)
                && self.passes_permanent_filters(subscription, chat, post)
            {
                hot_posts.push(HotPost {
                    id: post.id,
                    first_seen: now,
                    pushed: false,
                    attempts: 0,
                });
                hot_all_ids.insert(post.id);
            }
        }

        // Cap eviction: drop oldest by first_seen, but advance latest_id past any
        // dropped pushed entries to prevent re-push if API still returns them.
        if hot_posts.len() > self.booru_config.hot_posts_cap {
            hot_posts.sort_by_key(|h| h.first_seen);
            let drop = hot_posts.len() - self.booru_config.hot_posts_cap;
            let evicted: Vec<HotPost> = hot_posts.drain(0..drop).collect();
            let evicted_pushed_max = evicted
                .iter()
                .filter(|h| h.pushed)
                .map(|h| h.id)
                .max()
                .unwrap_or(0);
            latest_id = latest_id.max(evicted_pushed_max);
        }

        let new_latest_id = if let Some(min_hot) = hot_posts.iter().map(|h| h.id).min() {
            min_hot.saturating_sub(1).max(latest_id)
        } else {
            posts
                .iter()
                .map(|p| p.id)
                .max()
                .unwrap_or(latest_id)
                .max(latest_id)
        };

        Ok(Some(BooruTagState {
            latest_post_id: new_latest_id,
            pending_queue: Vec::new(),
            retry_count: 0,
            hot_posts,
        }))
    }

    async fn drain_pending_queue(
        &self,
        subscription: &crate::db::entities::subscriptions::Model,
        chat: &crate::db::entities::chats::Model,
        state: &BooruTagState,
        site_name: &str,
        base_url: &str,
        engine_type: booru_client::BooruEngineType,
    ) -> Result<Option<BooruTagState>> {
        let chat_id = ChatId(subscription.chat_id);

        // Check retry limit: max_retry_count <= 0 means retry disabled
        if state.should_abandon_queue(self.max_retry_count) {
            if self.max_retry_count <= 0 {
                warn!(
                    "Retry disabled (max_retry_count={}), clearing pending queue for booru sub {} chat {}",
                    self.max_retry_count, subscription.id, chat_id
                );
            } else {
                warn!(
                    "Max retry count reached for booru sub {} chat {}, clearing queue",
                    subscription.id, chat_id
                );
            }
            return Ok(Some(BooruTagState::cleared(state.latest_post_id)));
        }

        let first = &state.pending_queue[0];
        let image_urls = queued_booru_post_image_urls(first);

        if image_urls.is_empty() {
            warn!(
                "No image URL for queued booru post {} (sub {} chat {}), removing from queue",
                first.id, subscription.id, chat_id
            );
            return Ok(Some(state.popped_front()));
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
            let image_url = url.into_owned();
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

            Ok(Some(state.popped_front()))
        } else {
            Ok(Some(state.with_retry_increment()))
        }
    }
}
