use chrono::{DateTime, Utc};
use sea_orm::FromJsonQueryResult;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, FromJsonQueryResult)]
#[serde(tag = "type", content = "state")]
pub enum SubscriptionState {
    Author(AuthorState),
    Ranking(RankingState),
    BooruTag(BooruTagState),
    BooruPool(BooruPoolState),
    BooruRanking(BooruRankingState),
    EhTag(EhTagState),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorState {
    pub latest_illust_id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_illust: Option<PendingIllust>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RankingState {
    pub pushed_ids: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_illust: Option<PendingIllust>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingIllust {
    pub illust_id: u64,
    #[serde(default)]
    pub retry_count: u8,
}

/// State for booru tag subscriptions.
///
/// Tracks the floor post ID (`latest_post_id`), a drain-first `pending_queue`
/// for overflow pacing and send retries, and a bounded dedupe log (`pushed_posts`)
/// for score/fav-filtered subscriptions whose floor cursor lags behind the grace window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "BooruTagStateWire")]
pub struct BooruTagState {
    /// Floor post ID: posts with `id <= latest_post_id` are already settled.
    pub latest_post_id: u64,
    /// Drain-first queue of posts waiting to be sent or retried.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_queue: Vec<QueuedBooruPost>,
    /// Failed send attempts for `pending_queue[0]` (`0` means not yet attempted).
    #[serde(default)]
    pub retry_count: u8,
    /// Recently pushed or abandoned post IDs strictly above `latest_post_id`
    /// within the score/fav grace window.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pushed_posts: Vec<PushedBooruPost>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushedBooruPost {
    pub id: u64,
    pub pushed_at: DateTime<Utc>,
}

#[derive(Deserialize)]
struct BooruTagStateWire {
    latest_post_id: u64,
    #[serde(default)]
    pending_queue: Vec<QueuedBooruPost>,
    #[serde(default)]
    retry_count: u8,
    #[serde(default)]
    pushed_posts: Vec<PushedBooruPost>,
    // Legacy compatibility: older persisted rows stored pushed and unripened
    // entries in `hot_posts`. Retain `pushed == true` entries so upgrades never
    // re-push already-delivered or abandoned posts.
    #[serde(default)]
    hot_posts: Vec<LegacyHotPost>,
}

#[derive(Deserialize)]
struct LegacyHotPost {
    id: u64,
    first_seen: DateTime<Utc>,
    #[serde(default)]
    pushed: bool,
}

impl From<BooruTagStateWire> for BooruTagState {
    fn from(wire: BooruTagStateWire) -> Self {
        let mut pushed_posts = wire.pushed_posts;
        for legacy in wire.hot_posts {
            if legacy.pushed && !pushed_posts.iter().any(|p| p.id == legacy.id) {
                pushed_posts.push(PushedBooruPost {
                    id: legacy.id,
                    pushed_at: legacy.first_seen,
                });
            }
        }
        Self {
            latest_post_id: wire.latest_post_id,
            pending_queue: wire.pending_queue,
            retry_count: wire.retry_count,
            pushed_posts,
        }
    }
}

impl BooruTagState {
    pub fn cleared(latest_post_id: u64) -> Self {
        Self {
            latest_post_id,
            pending_queue: Vec::new(),
            retry_count: 0,
            pushed_posts: Vec::new(),
        }
    }

    /// Whether the front queued post has already failed and exceeded the retry budget.
    /// Unattempted overflow posts (`retry_count == 0`) are never abandoned upfront.
    pub fn should_abandon_front(&self, max_retry_count: i32) -> bool {
        self.retry_count > 0
            && (max_retry_count <= 0 || i32::from(self.retry_count) > max_retry_count)
    }

    pub fn record_pushed(&mut self, post_id: u64, pushed_at: DateTime<Utc>) {
        if post_id <= self.latest_post_id {
            return;
        }
        if let Some(existing) = self.pushed_posts.iter_mut().find(|p| p.id == post_id) {
            existing.pushed_at = pushed_at;
        } else {
            self.pushed_posts.push(PushedBooruPost {
                id: post_id,
                pushed_at,
            });
        }
    }

    /// Expire entries older than `cutoff` and trim to `cap` by evicting the lowest IDs,
    /// advancing `latest_post_id` past every evicted entry so none can be re-pushed.
    pub fn gc_and_cap_pushed(&mut self, cutoff: DateTime<Utc>, cap: usize) {
        let mut max_evicted = 0u64;
        self.pushed_posts.retain(|entry| {
            if entry.pushed_at < cutoff {
                max_evicted = max_evicted.max(entry.id);
                false
            } else {
                true
            }
        });
        self.latest_post_id = self.latest_post_id.max(max_evicted);
        self.pushed_posts
            .retain(|entry| entry.id > self.latest_post_id);

        if self.pushed_posts.len() > cap {
            self.pushed_posts.sort_by_key(|entry| entry.id);
            let drop_count = self.pushed_posts.len() - cap;
            if let Some(last_evicted) = self.pushed_posts.drain(0..drop_count).next_back() {
                self.latest_post_id = self.latest_post_id.max(last_evicted.id);
            }
            self.pushed_posts
                .retain(|entry| entry.id > self.latest_post_id);
        }
    }
}

/// State for booru pool subscriptions.
///
/// Tracks which posts in the pool have been sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BooruPoolState {
    /// Set of post IDs that have already been pushed
    pub pushed_post_ids: Vec<u64>,
    /// Retry count for failed pushes
    #[serde(default)]
    pub retry_count: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BooruRankingState {
    pub pushed_ids: Vec<u64>,
    #[serde(default)]
    pub retry_count: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_post: Option<QueuedBooruPost>,
    /// Per-post send-failure counters; abandons after threshold to prevent infinite retries.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_attempts: Vec<(u64, u8)>,
}

impl BooruRankingState {
    /// Drop the front of `pushed_ids` until length <= cap.
    ///
    /// **Ordering invariant**: `pushed_ids` must be in push-chronological order
    /// (oldest push at index 0, newest at the end) so that the front entries
    /// dropped here are truly the oldest-pushed ones. The scheduler maintains
    /// this invariant by using an order-preserving dedup (`retain`) instead of
    /// `sort_unstable() + dedup()` before calling this method.
    pub fn trim_pushed(&mut self, cap: usize) {
        if self.pushed_ids.len() > cap {
            let drop = self.pushed_ids.len() - cap;
            self.pushed_ids.drain(0..drop);
        }
    }
}

/// State for e-hentai tag subscriptions.
///
/// Tracks which gallery GIDs have been sent (dedup) and the latest posted
/// timestamp for cursor-based polling.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct EhTagState {
    /// GIDs that have already been pushed to the chat.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pushed_gids: Vec<u64>,
    /// Unix timestamp of the newest gallery processed (cursor).
    #[serde(default)]
    pub latest_posted_ts: i64,
    /// Galleries matched by subscription filters but not yet enqueued due to
    /// per-tick cap. Consumed before new cursor-based fetching.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_galleries: Vec<EhPendingGallery>,
    /// Max `posted` timestamp covered by the current overflow batch. Used to
    /// safely advance `latest_posted_ts` once all pending galleries are drained.
    #[serde(default)]
    pub pending_high_water_ts: i64,
}

/// A gallery that matched a subscription but could not be enqueued in the
/// current tick (e.g. per-tick cap). Stored durably so it can be picked up
/// on the next tick without re-fetching.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct EhPendingGallery {
    pub gid: u64,
    pub token: String,
    pub title: String,
    pub posted: i64,
    #[serde(default)]
    pub fingerprint: Option<String>,
}

impl EhTagState {
    /// Add a GID to the pushed set (dedup, preserves insertion order).
    pub fn add_pushed_gid(&mut self, gid: u64) {
        if !self.pushed_gids.contains(&gid) {
            self.pushed_gids.push(gid);
        }
    }

    /// Drop the front of `pushed_gids` until length <= cap.
    pub fn trim_pushed(&mut self, cap: usize) {
        if self.pushed_gids.len() > cap {
            let drop = self.pushed_gids.len() - cap;
            self.pushed_gids.drain(0..drop);
        }
    }
}

/// A queued booru post with full data for pending delivery.
///
/// Stores complete post data so we don't need to re-fetch from the API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedBooruPost {
    pub id: u64,
    pub tags: String,
    pub score: i32,
    pub fav_count: i32,
    pub file_url: Option<String>,
    pub sample_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jpeg_url: Option<String>,
    pub preview_url: Option<String>,
    pub rating: String,
    pub width: u32,
    pub height: u32,
    pub source: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    #[test]
    fn legacy_persisted_states_deserialize_compatibly() {
        let legacy_author: SubscriptionState = serde_json::from_str(
            r#"{
                "type": "Author",
                "state": {
                    "latest_illust_id": 90,
                    "pending_illust": {
                        "illust_id": 95,
                        "sent_pages": [0, 1],
                        "total_pages": 4,
                        "retry_count": 2
                    }
                }
            }"#,
        )
        .unwrap();
        assert_eq!(
            legacy_author,
            SubscriptionState::Author(AuthorState {
                latest_illust_id: 90,
                pending_illust: Some(PendingIllust {
                    illust_id: 95,
                    retry_count: 2,
                }),
            })
        );

        let pushed_at = DateTime::parse_from_rfc3339("2026-12-25T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let legacy_booru: SubscriptionState = serde_json::from_str(
            r#"{
                "type": "BooruTag",
                "state": {
                    "latest_post_id": 999,
                    "pending_queue": [],
                    "retry_count": 0,
                    "hot_posts": [
                        {"id": 1005, "first_seen": "2026-12-25T10:00:00Z", "pushed": true, "attempts": 0},
                        {"id": 1003, "first_seen": "2026-12-25T11:00:00Z", "pushed": false, "attempts": 1}
                    ]
                }
            }"#,
        )
        .unwrap();
        assert_eq!(
            legacy_booru,
            SubscriptionState::BooruTag(BooruTagState {
                latest_post_id: 999,
                pending_queue: Vec::new(),
                retry_count: 0,
                pushed_posts: vec![PushedBooruPost {
                    id: 1005,
                    pushed_at,
                }],
            })
        );
    }

    #[test]
    fn booru_tag_gc_and_cap_evicts_lowest_ids_and_advances_floor() {
        let now = Utc::now();
        let cutoff = now - Duration::hours(48);
        let mut state = BooruTagState {
            latest_post_id: 100,
            pending_queue: Vec::new(),
            retry_count: 0,
            pushed_posts: vec![
                // Expired high ID advances floor past itself and lower live ID 102.
                PushedBooruPost {
                    id: 105,
                    pushed_at: cutoff - Duration::minutes(1),
                },
                PushedBooruPost {
                    id: 102,
                    pushed_at: now - Duration::hours(1),
                },
                PushedBooruPost {
                    id: 112,
                    pushed_at: now - Duration::hours(10),
                },
                PushedBooruPost {
                    id: 108,
                    pushed_at: now - Duration::hours(2),
                },
                PushedBooruPost {
                    id: 115,
                    pushed_at: now - Duration::hours(1),
                },
            ],
        };

        state.gc_and_cap_pushed(cutoff, 2);

        // Cap=2 evicts lowest live ID above 105 (108), keeping 112 and 115 protected
        // while advancing latest_post_id only to 108 so late-ripening 109..111 remain eligible.
        assert_eq!(state.latest_post_id, 108);
        let kept_ids: Vec<u64> = state.pushed_posts.iter().map(|p| p.id).collect();
        assert_eq!(kept_ids, vec![112, 115]);
    }
}
