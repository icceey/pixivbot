use crate::bypass::{self, BypassConfig};
use crate::engine_type::BooruEngineType;
use crate::error::{Error, Result};
use crate::models::*;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

const DEFAULT_USER_AGENT: &str = "pixivbot/1.0 (booru_client)";

pub struct BooruClient {
    client: reqwest::Client,
    base_url: String,
    engine_type: BooruEngineType,
    api_key: Option<String>,
    username: Option<String>,
    bypass: Option<BypassConfig>,
}

impl BooruClient {
    pub fn new(base_url: &str, engine_type: BooruEngineType) -> Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()?;
        Ok(Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
            engine_type,
            api_key: None,
            username: None,
            bypass: None,
        })
    }

    pub fn with_auth(mut self, username: &str, api_key: &str) -> Self {
        self.username = Some(username.to_string());
        self.api_key = Some(api_key.to_string());
        self
    }

    /// Route every API request through the given FlareSolverr endpoint to
    /// transparently bypass Cloudflare-style bot-protection challenges.
    /// When set, all calls to `request()` go through the proxy; there is no
    /// fallback or auto-detection. Image hotlinks are unaffected (they are
    /// fetched by Telegram, not by this client).
    pub fn with_bypass(mut self, bypass: BypassConfig) -> Self {
        self.bypass = Some(bypass);
        self
    }

    pub fn engine_type(&self) -> BooruEngineType {
        self.engine_type
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub async fn get_posts(&self, tags: &str, limit: u32, page: u32) -> Result<Vec<BooruPost>> {
        match self.engine_type {
            BooruEngineType::Moebooru => self.get_posts_moebooru(tags, limit, page).await,
            BooruEngineType::Danbooru => self.get_posts_danbooru(tags, limit, page).await,
            BooruEngineType::Gelbooru => self.get_posts_gelbooru(tags, limit, page).await,
        }
    }

    pub async fn get_popular_posts(
        &self,
        scale: PopularScale,
        limit: u32,
    ) -> Result<Vec<BooruPost>> {
        match self.engine_type {
            BooruEngineType::Moebooru => self.get_popular_posts_moebooru(scale, limit).await,
            BooruEngineType::Danbooru => self.get_popular_posts_danbooru(scale, limit).await,
            BooruEngineType::Gelbooru => Err(Error::Api {
                message: "Gelbooru does not support popular_by_{day,week,month} endpoints"
                    .to_string(),
                status: 0,
            }),
        }
    }

    pub async fn get_pool(&self, pool_id: u64) -> Result<BooruPoolInfo> {
        match self.engine_type {
            BooruEngineType::Moebooru => Ok(self
                .get_moebooru_pool_page(pool_id, None)
                .await?
                .into_pool_info()),
            BooruEngineType::Danbooru => self.get_pool_danbooru(pool_id).await,
            BooruEngineType::Gelbooru => Err(Error::Api {
                message: "Gelbooru does not support pool queries".to_string(),
                status: 0,
            }),
        }
    }

    pub async fn get_pool_posts(
        &self,
        pool_id: u64,
        limit: u32,
        page: u32,
    ) -> Result<Vec<BooruPost>> {
        match self.engine_type {
            BooruEngineType::Moebooru => self.get_pool_posts_moebooru(pool_id, limit, page).await,
            BooruEngineType::Danbooru => {
                let tags = format!("pool:{pool_id}");
                self.get_posts_danbooru(&tags, limit, page).await
            }
            BooruEngineType::Gelbooru => {
                // Gelbooru doesn't have a proper pool API (get_pool returns error),
                // so reject pool post fetching too for consistency.
                Err(Error::Api {
                    message: format!(
                        "Gelbooru does not support pool operations (pool ID: {})",
                        pool_id
                    ),
                    status: 0,
                })
            }
        }
    }

    /// Fetch Danbooru post details for one pool segment, in the given ID order.
    pub async fn get_danbooru_pool_segment(
        &self,
        pool_id: u64,
        post_ids: &[u64],
    ) -> Result<Vec<BooruPost>> {
        let ids: Vec<_> = post_ids.iter().map(u64::to_string).collect();
        // Pool metadata can include deleted posts.
        let tags = format!("id:{} status:any", ids.join(","));
        let mut posts: HashMap<_, _> = self
            .get_posts_danbooru(&tags, post_ids.len() as u32, 1)
            .await?
            .into_iter()
            .map(|post| (post.id, post))
            .collect();
        post_ids
            .iter()
            .map(|id| {
                posts.remove(id).ok_or_else(|| Error::Api {
                    message: format!("Danbooru pool {pool_id} is missing post {id}"),
                    status: 0,
                })
            })
            .collect()
    }

    /// Fetch the pool-wide post count, posts in server order, and pool name from one page.
    pub async fn get_moebooru_pool_posts_page(
        &self,
        pool_id: u64,
        page: u32,
    ) -> Result<(u32, Vec<BooruPost>, String)> {
        let pool = self.get_moebooru_pool_page(pool_id, Some(page)).await?;
        Ok((
            pool.post_count,
            pool.posts
                .into_iter()
                .map(MoebooruRawPost::into_booru_post)
                .collect(),
            pool.name.unwrap_or_default(),
        ))
    }

    /// Fetch all posts in pool order, leaving media selection to the caller.
    pub async fn pool_images(&self, pool_id: u64) -> Result<Vec<BooruPost>> {
        match self.engine_type {
            BooruEngineType::Danbooru => self.pool_images_danbooru(pool_id).await,
            BooruEngineType::Moebooru => self.pool_images_moebooru(pool_id).await,
            BooruEngineType::Gelbooru => Err(Error::Api {
                message: "Gelbooru does not support pool queries".to_string(),
                status: 0,
            }),
        }
    }

    async fn pool_images_danbooru(&self, pool_id: u64) -> Result<Vec<BooruPost>> {
        const POSTS_PER_PAGE: u32 = 200;
        let pool = self.get_pool(pool_id).await?;
        let expected = pool.post_ids.len();
        let mut remaining: HashMap<_, _> = pool
            .post_ids
            .into_iter()
            .enumerate()
            .map(|(index, id)| (id, index))
            .collect();
        if expected < pool.post_count as usize || remaining.len() != expected {
            return Err(Error::Api {
                message: format!("Danbooru pool {pool_id} has inconsistent post IDs"),
                status: 0,
            });
        }

        // Deleted posts may still appear in the pool metadata.
        let tags = format!("pool:{pool_id} status:any");
        let mut ordered = vec![None; expected];
        for page in 1.. {
            if remaining.is_empty() {
                break;
            }
            let before = remaining.len();
            for post in self.get_posts_danbooru(&tags, POSTS_PER_PAGE, page).await? {
                if let Some(index) = remaining.remove(&post.id) {
                    ordered[index] = Some(post);
                }
            }
            if remaining.len() == before {
                return Err(Error::Api {
                    message: format!(
                        "Danbooru pool {pool_id} is missing {} of {expected} posts at page {page}",
                        remaining.len(),
                    ),
                    status: 0,
                });
            }
        }
        Ok(ordered.into_iter().flatten().collect())
    }

    async fn pool_images_moebooru(&self, pool_id: u64) -> Result<Vec<BooruPost>> {
        let mut page = 1;
        let mut pool = self.get_moebooru_pool_page(pool_id, Some(page)).await?;
        let expected = pool.post_count as usize;
        let mut posts = Vec::new();
        let mut seen = HashSet::new();
        // The server fixes the page size according to the user's pool browse mode.
        loop {
            if pool.post_count as usize != expected
                || posts.len() + pool.posts.len() > expected
                || (pool.posts.is_empty() && posts.len() < expected)
                || pool.posts.iter().any(|post| !seen.insert(post.id))
            {
                return Err(Error::Api {
                    message: format!(
                        "Moebooru pool {pool_id} returned an inconsistent page {page} ({}/{expected} posts fetched)",
                        posts.len(),
                    ),
                    status: 0,
                });
            }
            posts.extend(pool.posts.into_iter().map(MoebooruRawPost::into_booru_post));
            if posts.len() == expected {
                return Ok(posts);
            }
            page += 1;
            pool = self.get_moebooru_pool_page(pool_id, Some(page)).await?;
        }
    }

    async fn get_posts_moebooru(
        &self,
        tags: &str,
        limit: u32,
        page: u32,
    ) -> Result<Vec<BooruPost>> {
        let url = format!("{}/post.json", self.base_url);
        let raw: Vec<MoebooruRawPost> = self
            .request(
                &url,
                &[
                    ("tags", tags),
                    ("limit", &limit.to_string()),
                    ("page", &page.to_string()),
                ],
            )
            .await?;
        Ok(raw.into_iter().map(|r| r.into_booru_post()).collect())
    }

    async fn get_moebooru_pool_page(
        &self,
        pool_id: u64,
        page: Option<u32>,
    ) -> Result<MoebooruRawPool> {
        let url = format!("{}/pool/show.json", self.base_url);
        let id = pool_id.to_string();
        let page = page.map(|page| page.to_string());
        let mut params = vec![("id", id.as_str())];
        if let Some(page) = page.as_deref() {
            params.push(("page", page));
        }
        self.request(&url, &params).await
    }

    async fn get_pool_posts_moebooru(
        &self,
        pool_id: u64,
        limit: u32,
        page: u32,
    ) -> Result<Vec<BooruPost>> {
        let raw = self.get_moebooru_pool_page(pool_id, Some(page)).await?;
        Ok(raw
            .posts
            .into_iter()
            .take(limit as usize)
            .map(|r| r.into_booru_post())
            .collect())
    }

    async fn get_popular_posts_moebooru(
        &self,
        scale: PopularScale,
        limit: u32,
    ) -> Result<Vec<BooruPost>> {
        let endpoint = match scale {
            PopularScale::Day => "popular_by_day",
            PopularScale::Week => "popular_by_week",
            PopularScale::Month => "popular_by_month",
        };
        let url = format!("{}/post/{}.json", self.base_url, endpoint);
        // moebooru popular endpoints accept ?limit= same as /post.json; pass it
        // server-side to avoid downloading the full popular list. Keep .take()
        // below as a safety cap in case the server ignores the param.
        let raw: Vec<MoebooruRawPost> =
            self.request(&url, &[("limit", &limit.to_string())]).await?;
        Ok(raw
            .into_iter()
            .take(limit as usize)
            .map(|r| r.into_booru_post())
            .collect())
    }

    async fn get_popular_posts_danbooru(
        &self,
        scale: PopularScale,
        limit: u32,
    ) -> Result<Vec<BooruPost>> {
        let url = format!("{}/explore/posts/popular.json", self.base_url);
        let raw: Vec<DanbooruRawPost> = self
            .request(
                &url,
                &[("scale", scale.as_str()), ("limit", &limit.to_string())],
            )
            .await?;
        Ok(raw.into_iter().map(|r| r.into_booru_post()).collect())
    }

    async fn get_posts_danbooru(
        &self,
        tags: &str,
        limit: u32,
        page: u32,
    ) -> Result<Vec<BooruPost>> {
        let url = format!("{}/posts.json", self.base_url);
        let raw: Vec<DanbooruRawPost> = self
            .request(
                &url,
                &[
                    ("tags", tags),
                    ("limit", &limit.to_string()),
                    ("page", &page.to_string()),
                ],
            )
            .await?;
        Ok(raw.into_iter().map(|r| r.into_booru_post()).collect())
    }

    async fn get_pool_danbooru(&self, pool_id: u64) -> Result<BooruPoolInfo> {
        let url = format!("{}/pools/{}.json", self.base_url, pool_id);
        let raw: DanbooruRawPool = self.request(&url, &[]).await?;
        Ok(raw.into_pool_info())
    }

    async fn get_posts_gelbooru(
        &self,
        tags: &str,
        limit: u32,
        page: u32,
    ) -> Result<Vec<BooruPost>> {
        let url = format!("{}/index.php", self.base_url);
        // Gelbooru uses 0-indexed pid
        let pid = page.saturating_sub(1);
        let resp: std::result::Result<GelbooruPostsResponse, _> = self
            .request(
                &url,
                &[
                    ("page", "dapi"),
                    ("s", "post"),
                    ("q", "index"),
                    ("json", "1"),
                    ("tags", tags),
                    ("limit", &limit.to_string()),
                    ("pid", &pid.to_string()),
                ],
            )
            .await;
        match resp {
            Ok(r) => Ok(r.post.into_iter().map(|r| r.into_booru_post()).collect()),
            Err(Error::Json(_)) => {
                // Gelbooru returns empty/non-JSON body for zero-result queries
                Ok(vec![])
            }
            Err(e) => Err(e),
        }
    }

    async fn request<T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
        params: &[(&str, &str)],
    ) -> Result<T> {
        let mut query_params: Vec<(&str, &str)> = params.to_vec();

        if let (Some(user), Some(key)) = (&self.username, &self.api_key) {
            match self.engine_type {
                BooruEngineType::Moebooru => {
                    query_params.push(("login", user));
                    query_params.push(("api_key", key));
                }
                BooruEngineType::Gelbooru => {
                    query_params.push(("user_id", user));
                    query_params.push(("api_key", key));
                }
                BooruEngineType::Danbooru => {}
            }
        }

        let (status, text) = if let Some(bypass_cfg) = &self.bypass {
            self.request_via_bypass(url, &query_params, bypass_cfg)
                .await?
        } else {
            self.request_direct(url, &query_params).await?
        };

        if !reqwest::StatusCode::from_u16(status)
            .map(|s| s.is_success())
            .unwrap_or(false)
        {
            return Err(Error::Api {
                message: text,
                status,
            });
        }

        serde_json::from_str(&text).map_err(|e| {
            tracing::debug!("Failed to parse response from {}: {}", url, e);
            let preview = text
                .char_indices()
                .nth(500)
                .map(|(i, _)| &text[..i])
                .unwrap_or(&text);
            tracing::debug!("Response body: {}", preview);
            e.into()
        })
    }

    async fn request_direct(
        &self,
        url: &str,
        query_params: &[(&str, &str)],
    ) -> Result<(u16, String)> {
        let mut req = self
            .client
            .get(url)
            .header(reqwest::header::USER_AGENT, DEFAULT_USER_AGENT)
            .query(query_params);

        if let (Some(user), Some(key)) = (&self.username, &self.api_key) {
            if self.engine_type == BooruEngineType::Danbooru {
                req = req.basic_auth(user, Some(key));
            }
        }

        let response = req.send().await?;
        let status = response.status().as_u16();
        let text = response.text().await?;
        Ok((status, text))
    }

    async fn request_via_bypass(
        &self,
        url: &str,
        query_params: &[(&str, &str)],
        bypass_cfg: &BypassConfig,
    ) -> Result<(u16, String)> {
        let mut full =
            reqwest::Url::parse_with_params(url, query_params).map_err(|e| Error::Api {
                message: format!("Invalid URL for bypass request: {}", e),
                status: 0,
            })?;

        // FlareSolverr's `request.get` (v3+) does not accept arbitrary headers,
        // so for Danbooru basic-auth we embed credentials in the URL. The
        // underlying browser then forwards them as an Authorization header.
        if self.engine_type == BooruEngineType::Danbooru {
            if let (Some(user), Some(key)) = (&self.username, &self.api_key) {
                if full.set_username(user).is_err() || full.set_password(Some(key)).is_err() {
                    return Err(Error::Api {
                        message: "Cannot embed basic-auth credentials in target URL".to_string(),
                        status: 0,
                    });
                }
            }
        }

        bypass::solve(&self.client, bypass_cfg, full.as_str()).await
    }
}
