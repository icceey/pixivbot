pub mod delivery;
pub mod legacy_v0;
pub mod migrate_cli;

#[cfg(test)]
mod tests;

pub use delivery::{MultiDelivery, SingleDelivery};

use anyhow::{Context, Result};
use booru_client::{BooruEngineType, BypassConfig};
use delivery::deserialize_non_empty_delivery;
use eh_client::EhCookies;
use media_publish::ImageUploadConfig;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::path::Path;

#[derive(Debug, Deserialize, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum BotMode {
    #[default]
    Private,
    Public,
}

impl BotMode {
    pub fn is_public(&self) -> bool {
        matches!(self, Self::Public)
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct Config {
    pub telegram: TelegramConfig,
    #[serde(default)]
    pub pixiv: PixivConfig,
    pub database: DatabaseConfig,
    #[serde(default)]
    pub logging: LoggingConfig,
    #[serde(default)]
    pub scheduler: SchedulerConfig,
    #[serde(default)]
    pub content: ContentConfig,
    #[serde(default)]
    pub booru: BooruConfig,
    #[serde(default)]
    pub ehentai: EhentaiConfig,
    #[serde(default)]
    pub telegraph: TelegraphConfig,
    #[serde(default)]
    pub image_upload: ImageUploadConfig,
}

/// Shared Telegraph publishing configuration used across Pixiv, Booru, and EH flows.
#[derive(Debug, Deserialize, Clone, Default)]
pub struct TelegraphConfig {
    /// Telegraph access token for creating and editing Telegraph pages.
    #[serde(default)]
    pub access_token: Option<String>,
    /// Auto-create an ephemeral Telegraph account at startup when no token is configured.
    #[serde(default)]
    pub auto_create_account: bool,
}

impl TelegraphConfig {
    pub fn access_token(&self) -> Option<&str> {
        self.access_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct TelegramConfig {
    pub bot_token: String,
    pub owner_id: Option<i64>,
    #[serde(default)]
    pub bot_mode: BotMode,
    pub api_url: Option<String>,
    /// Whether to require @mention to respond in group chats (default: true).
    #[serde(default = "default_require_mention_in_group")]
    pub require_mention_in_group: bool,
}

fn default_require_mention_in_group() -> bool {
    true
}

#[derive(Debug, Deserialize, Clone)]
pub struct DatabaseConfig {
    pub url: String,
}

#[derive(Debug, Deserialize, Clone)]
pub struct LoggingConfig {
    #[serde(default = "default_logging_level")]
    pub level: String,
    #[serde(default = "default_logging_dir")]
    pub dir: String,
}

fn default_logging_level() -> String {
    "info".to_string()
}

fn default_logging_dir() -> String {
    "data/logs".to_string()
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: default_logging_level(),
            dir: default_logging_dir(),
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct SchedulerConfig {
    /// Tick interval in seconds (how often to check for pending tasks).
    #[serde(default = "default_tick_interval_sec")]
    pub tick_interval_sec: u64,
    /// Cache directory path (default: "data/cache").
    #[serde(default = "default_cache_dir")]
    pub cache_dir: String,
    /// Cache retention period in days (default: 7 days).
    #[serde(default = "default_cache_retention_days")]
    pub cache_retention_days: u64,
    /// Maximum retry count for failed pushes (default: 3, <=0 means no retry).
    #[serde(default = "default_max_retry_count")]
    pub max_retry_count: i32,
    /// Extra retry attempts per export / async publish batch (default: 10, 0 disables retries).
    #[serde(default = "default_export_max_retry_count")]
    pub export_max_retry_count: u8,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            tick_interval_sec: default_tick_interval_sec(),
            cache_dir: default_cache_dir(),
            cache_retention_days: default_cache_retention_days(),
            max_retry_count: default_max_retry_count(),
            export_max_retry_count: default_export_max_retry_count(),
        }
    }
}

fn default_tick_interval_sec() -> u64 {
    30
}

fn default_cache_dir() -> String {
    "data/cache".to_string()
}

fn default_cache_retention_days() -> u64 {
    7
}

fn default_max_retry_count() -> i32 {
    3
}

fn default_export_max_retry_count() -> u8 {
    10
}

/// Preview image size option for Pixiv photo/album delivery.
#[derive(Debug, Deserialize, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ImageSize {
    Original,
    #[default]
    Large,
    Medium,
    #[serde(alias = "squaremedium")]
    SquareMedium,
}

impl ImageSize {
    /// Convert to pixiv_client::ImageSize.
    pub fn to_pixiv_image_size(self) -> pixiv_client::ImageSize {
        match self {
            ImageSize::Original => pixiv_client::ImageSize::Original,
            ImageSize::Large => pixiv_client::ImageSize::Large,
            ImageSize::Medium => pixiv_client::ImageSize::Medium,
            ImageSize::SquareMedium => pixiv_client::ImageSize::SquareMedium,
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct ContentConfig {
    #[serde(default = "default_sensitive_tags")]
    pub sensitive_tags: Vec<String>,
}

fn default_sensitive_tags() -> Vec<String> {
    vec!["R-18".to_string(), "R-18G".to_string(), "NSFW".to_string()]
}

impl Default for ContentConfig {
    fn default() -> Self {
        Self {
            sensitive_tags: default_sensitive_tags(),
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct PixivConfig {
    #[serde(default = "default_pixiv_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub image_size: ImageSize,
    #[serde(
        default = "default_pixiv_single",
        deserialize_with = "deserialize_non_empty_delivery"
    )]
    pub default_single: Vec<SingleDelivery>,
    #[serde(
        default = "default_pixiv_multi",
        deserialize_with = "deserialize_non_empty_delivery"
    )]
    pub default_multi: Vec<MultiDelivery>,
    #[serde(default = "default_pixiv_min_interval_sec")]
    pub min_interval_sec: u64,
    #[serde(default = "default_pixiv_max_interval_sec")]
    pub max_interval_sec: u64,
    #[serde(default = "default_pixiv_ranking_execution_time")]
    pub ranking_execution_time: String,
    #[serde(default = "default_pixiv_author_name_update_time")]
    pub author_name_update_time: String,
    #[serde(default = "default_pixiv_tag_window_days")]
    pub tag_window_days: u16,
    #[serde(default = "default_pixiv_tag_scan_target_hours")]
    pub tag_scan_target_hours: u16,
    #[serde(default = "default_pixiv_tag_scan_pages")]
    pub tag_scan_pages: u32,
    #[serde(default = "default_pixiv_tag_scan_min_interval_minutes")]
    pub tag_scan_min_interval_minutes: u16,
    #[serde(default = "default_pixiv_tag_scan_max_interval_minutes")]
    pub tag_scan_max_interval_minutes: u16,
}

impl Default for PixivConfig {
    fn default() -> Self {
        Self {
            enabled: default_pixiv_enabled(),
            refresh_token: None,
            image_size: ImageSize::default(),
            default_single: default_pixiv_single(),
            default_multi: default_pixiv_multi(),
            min_interval_sec: default_pixiv_min_interval_sec(),
            max_interval_sec: default_pixiv_max_interval_sec(),
            ranking_execution_time: default_pixiv_ranking_execution_time(),
            author_name_update_time: default_pixiv_author_name_update_time(),
            tag_window_days: default_pixiv_tag_window_days(),
            tag_scan_target_hours: default_pixiv_tag_scan_target_hours(),
            tag_scan_pages: default_pixiv_tag_scan_pages(),
            tag_scan_min_interval_minutes: default_pixiv_tag_scan_min_interval_minutes(),
            tag_scan_max_interval_minutes: default_pixiv_tag_scan_max_interval_minutes(),
        }
    }
}

impl PixivConfig {
    pub fn is_enabled(&self) -> bool {
        self.enabled
            && self
                .refresh_token
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
    }
}

fn default_pixiv_enabled() -> bool {
    true
}

fn default_pixiv_single() -> Vec<SingleDelivery> {
    vec![SingleDelivery::Photo]
}

fn default_pixiv_multi() -> Vec<MultiDelivery> {
    vec![MultiDelivery::Album]
}

fn default_pixiv_min_interval_sec() -> u64 {
    2 * 60 * 60
}

fn default_pixiv_max_interval_sec() -> u64 {
    3 * 60 * 60
}

fn default_pixiv_ranking_execution_time() -> String {
    "19:00".to_string()
}

fn default_pixiv_author_name_update_time() -> String {
    "21:00".to_string()
}

fn default_pixiv_tag_window_days() -> u16 {
    7
}

fn default_pixiv_tag_scan_target_hours() -> u16 {
    12
}

fn default_pixiv_tag_scan_pages() -> u32 {
    3
}

fn default_pixiv_tag_scan_min_interval_minutes() -> u16 {
    5
}

fn default_pixiv_tag_scan_max_interval_minutes() -> u16 {
    24 * 60
}

#[derive(Debug, Deserialize, Clone)]
pub struct BooruConfig {
    #[serde(
        default = "default_booru_single",
        deserialize_with = "deserialize_non_empty_delivery"
    )]
    pub default_single: Vec<SingleDelivery>,
    #[serde(default)]
    pub sites: Vec<BooruSiteConfig>,
    #[serde(default = "default_grace_window_hours")]
    pub grace_window_hours: u64,
    #[serde(default = "default_ranking_top_n")]
    pub ranking_top_n: u32,
    #[serde(default = "default_ranking_pushed_cap")]
    pub ranking_pushed_cap: usize,
    #[serde(default = "default_hot_posts_cap")]
    pub hot_posts_cap: usize,
}

impl Default for BooruConfig {
    fn default() -> Self {
        Self {
            default_single: default_booru_single(),
            sites: Vec::new(),
            grace_window_hours: default_grace_window_hours(),
            ranking_top_n: default_ranking_top_n(),
            ranking_pushed_cap: default_ranking_pushed_cap(),
            hot_posts_cap: default_hot_posts_cap(),
        }
    }
}

fn default_booru_single() -> Vec<SingleDelivery> {
    vec![SingleDelivery::Photo]
}

fn default_grace_window_hours() -> u64 {
    48
}

fn default_ranking_top_n() -> u32 {
    20
}

fn default_ranking_pushed_cap() -> usize {
    500
}

fn default_hot_posts_cap() -> usize {
    500
}

#[derive(Debug, Deserialize, Clone)]
pub struct BooruSiteConfig {
    pub name: String,
    pub engine_type: BooruEngineType,
    pub base_url: String,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default = "default_booru_min_interval_sec")]
    pub min_interval_sec: u64,
    #[serde(default = "default_booru_max_interval_sec")]
    pub max_interval_sec: u64,
    #[serde(default = "default_booru_page_limit")]
    pub page_limit: u32,
    #[serde(default)]
    pub bypass: Option<BooruBypassConfig>,
}

/// Per-site FlareSolverr configuration.
#[derive(Debug, Deserialize, Clone)]
#[serde(tag = "mode", rename_all = "lowercase")]
pub enum BooruBypassConfig {
    Flaresolverr {
        endpoint: String,
        #[serde(default = "default_flare_max_timeout_ms")]
        max_timeout_ms: u32,
        #[serde(default)]
        session: Option<String>,
    },
}

impl BooruBypassConfig {
    pub fn to_client_config(&self) -> BypassConfig {
        match self {
            BooruBypassConfig::Flaresolverr {
                endpoint,
                max_timeout_ms,
                session,
            } => {
                let mut cfg = BypassConfig::new(endpoint).with_max_timeout_ms(*max_timeout_ms);
                if let Some(s) = session {
                    cfg = cfg.with_session(s);
                }
                cfg
            }
        }
    }
}

fn default_flare_max_timeout_ms() -> u32 {
    60_000
}

fn default_booru_min_interval_sec() -> u64 {
    30 * 60
}

fn default_booru_max_interval_sec() -> u64 {
    60 * 60
}

fn default_booru_page_limit() -> u32 {
    20
}

// ── E-Hentai / ExHentai config ──────────────────────────────────────────

#[derive(Debug, Deserialize, Clone)]
pub struct EhentaiConfig {
    /// Whether the E-Hentai / ExHentai feature is enabled (default: true).
    #[serde(default = "default_eh_enabled")]
    pub enabled: bool,
    /// "e-hentai" or "exhentai" (default: "e-hentai").
    #[serde(default = "default_eh_site")]
    pub site: String,
    #[serde(default)]
    pub ipb_member_id: Option<String>,
    #[serde(default)]
    pub ipb_pass_hash: Option<String>,
    #[serde(default)]
    pub igneous: Option<String>,
    /// Resolution for subscription downloads: `780x`, `980x`, `1280x`, or `original`.
    #[serde(
        default = "default_eh_subscription_resolution",
        deserialize_with = "deserialize_eh_archive_resolution"
    )]
    pub subscription_resolution: String,
    /// Resolution for direct downloads: `780x`, `980x`, `1280x`, or `original`.
    #[serde(
        default = "default_eh_download_resolution",
        deserialize_with = "deserialize_eh_archive_resolution"
    )]
    pub download_resolution: String,
    /// Default delivery modes for single-page galleries (default: `["photo"]`).
    #[serde(
        default = "default_eh_single",
        deserialize_with = "deserialize_non_empty_delivery"
    )]
    pub default_single: Vec<SingleDelivery>,
    /// Default delivery modes for multi-page galleries (default: `["zip"]`).
    #[serde(
        default = "default_eh_multi",
        deserialize_with = "deserialize_non_empty_delivery"
    )]
    pub default_multi: Vec<MultiDelivery>,
    #[serde(default = "default_eh_min_interval_sec")]
    pub min_interval_sec: u64,
    #[serde(default = "default_eh_max_interval_sec")]
    pub max_interval_sec: u64,
    #[serde(default = "default_eh_max_push_per_tick")]
    pub max_push_per_tick: usize,
    #[serde(default = "default_eh_max_retry_count")]
    pub max_retry_count: u8,
    #[serde(default = "default_eh_scan_window_hours")]
    pub scan_window_hours: u64,
    #[serde(default = "default_eh_download_rate_limit_gb")]
    pub download_rate_limit_gb: u64,
    #[serde(default = "default_eh_download_rate_window_hours")]
    pub download_rate_window_hours: u64,
    #[serde(default = "default_eh_max_archive_size_mb")]
    pub max_archive_size_mb: u64,
    #[serde(default = "default_eh_max_archive_gp_cost")]
    pub max_archive_gp_cost: u64,
    #[serde(default = "default_eh_gp_rate_limit")]
    pub gp_rate_limit: u64,
    #[serde(default = "default_eh_gp_rate_window_hours")]
    pub gp_rate_window_hours: u64,
    #[serde(default = "default_eh_download_poll_interval_sec")]
    pub download_poll_interval_sec: u64,
    #[serde(
        default = "default_eh_archive_download_concurrency",
        deserialize_with = "deserialize_nonzero_usize"
    )]
    pub archive_download_concurrency: usize,
    #[serde(default = "default_eh_background_download_enabled")]
    pub background_download_enabled: bool,
    #[serde(default = "default_eh_background_download_concurrency")]
    pub background_download_concurrency: usize,
    #[serde(default = "default_eh_background_download_max_attempts")]
    pub background_download_max_attempts: u8,
    #[serde(default = "default_eh_pushed_cap")]
    pub pushed_cap: usize,
    #[serde(default = "default_eh_publish_concurrency")]
    pub publish_concurrency: usize,
    #[serde(default = "default_eh_publish_timeout_sec")]
    pub publish_timeout_sec: u64,
}

impl Default for EhentaiConfig {
    fn default() -> Self {
        Self {
            enabled: default_eh_enabled(),
            site: default_eh_site(),
            ipb_member_id: None,
            ipb_pass_hash: None,
            igneous: None,
            subscription_resolution: default_eh_subscription_resolution(),
            download_resolution: default_eh_download_resolution(),
            default_single: default_eh_single(),
            default_multi: default_eh_multi(),
            min_interval_sec: default_eh_min_interval_sec(),
            max_interval_sec: default_eh_max_interval_sec(),
            max_push_per_tick: default_eh_max_push_per_tick(),
            max_retry_count: default_eh_max_retry_count(),
            scan_window_hours: default_eh_scan_window_hours(),
            download_rate_limit_gb: default_eh_download_rate_limit_gb(),
            download_rate_window_hours: default_eh_download_rate_window_hours(),
            max_archive_size_mb: default_eh_max_archive_size_mb(),
            max_archive_gp_cost: default_eh_max_archive_gp_cost(),
            gp_rate_limit: default_eh_gp_rate_limit(),
            gp_rate_window_hours: default_eh_gp_rate_window_hours(),
            download_poll_interval_sec: default_eh_download_poll_interval_sec(),
            archive_download_concurrency: default_eh_archive_download_concurrency(),
            background_download_enabled: default_eh_background_download_enabled(),
            background_download_concurrency: default_eh_background_download_concurrency(),
            background_download_max_attempts: default_eh_background_download_max_attempts(),
            pushed_cap: default_eh_pushed_cap(),
            publish_concurrency: default_eh_publish_concurrency(),
            publish_timeout_sec: default_eh_publish_timeout_sec(),
        }
    }
}

impl EhentaiConfig {
    /// Build EhCookies from config values.
    pub fn to_cookies(&self) -> EhCookies {
        EhCookies {
            ipb_member_id: self.ipb_member_id.clone(),
            ipb_pass_hash: self.ipb_pass_hash.clone(),
            igneous: self.igneous.clone(),
            nw: true,
        }
    }

    /// Check if exhentai mode is enabled with all required cookies.
    pub fn is_exhentai_ready(&self) -> bool {
        self.site == "exhentai" && self.to_cookies().is_exhentai_capable()
    }

    /// Check if the feature is enabled (explicit flag + supported site).
    pub fn is_enabled(&self) -> bool {
        self.enabled && matches!(self.site.as_str(), "exhentai" | "e-hentai")
    }

    /// Whether default multi-page delivery includes ZIP archive sending.
    pub fn default_sends_archive(&self) -> bool {
        self.default_multi.contains(&MultiDelivery::Zip)
    }

    /// Whether default multi-page delivery includes Telegraph publishing.
    pub fn default_uploads_telegraph(&self) -> bool {
        self.default_multi.contains(&MultiDelivery::Telegraph)
    }

    /// Download rate limit in bytes.
    pub fn download_rate_limit_bytes(&self) -> u64 {
        self.download_rate_limit_gb * 1024 * 1024 * 1024
    }

    /// Maximum selected EH archive estimate in bytes, or `None` when the gate is disabled.
    pub fn max_archive_size_bytes(&self) -> Option<u64> {
        if self.max_archive_size_mb == 0 {
            None
        } else {
            Some(self.max_archive_size_mb.saturating_mul(1024 * 1024))
        }
    }

    /// Returns true if a download with the given GP cost is allowed by `max_archive_gp_cost`.
    pub fn allows_archive_gp_cost(&self, cost: &eh_client::parser::DownloadCost) -> bool {
        use eh_client::parser::DownloadCost;
        match cost {
            DownloadCost::Free | DownloadCost::Unlocked => true,
            DownloadCost::Gp(n) => *n <= self.max_archive_gp_cost,
            DownloadCost::Insufficient | DownloadCost::Unavailable | DownloadCost::Unknown => false,
        }
    }

    /// Rolling GP rate window in hours, clamped to a minimum of 1.
    pub fn gp_rate_window_hours_clamped(&self) -> u64 {
        self.gp_rate_window_hours.max(1)
    }

    /// Concurrent Telegram delivery futures, bounded to the supported range.
    pub fn publish_concurrency_clamped(&self) -> usize {
        self.publish_concurrency.clamp(1, 10)
    }
}

fn default_eh_enabled() -> bool {
    true
}

fn default_eh_site() -> String {
    "e-hentai".to_string()
}

fn default_eh_subscription_resolution() -> String {
    "1280x".to_string()
}

fn default_eh_download_resolution() -> String {
    "1280x".to_string()
}

fn default_eh_single() -> Vec<SingleDelivery> {
    vec![SingleDelivery::Photo]
}

fn default_eh_multi() -> Vec<MultiDelivery> {
    vec![MultiDelivery::Zip]
}

fn deserialize_eh_archive_resolution<'de, D>(
    deserializer: D,
) -> std::result::Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let resolution = String::deserialize(deserializer)?;
    eh_client::client::validate_archive_resolution(&resolution)
        .map_err(serde::de::Error::custom)?;
    Ok(resolution)
}

fn default_eh_min_interval_sec() -> u64 {
    30 * 60
}

fn default_eh_max_interval_sec() -> u64 {
    60 * 60
}

fn default_eh_max_push_per_tick() -> usize {
    3
}

fn default_eh_max_retry_count() -> u8 {
    10
}

fn default_eh_scan_window_hours() -> u64 {
    48
}

fn default_eh_download_rate_limit_gb() -> u64 {
    7
}

fn default_eh_download_rate_window_hours() -> u64 {
    168
}

fn default_eh_max_archive_size_mb() -> u64 {
    300
}

fn default_eh_max_archive_gp_cost() -> u64 {
    0
}

fn default_eh_gp_rate_limit() -> u64 {
    0
}

fn default_eh_gp_rate_window_hours() -> u64 {
    24
}

fn default_eh_download_poll_interval_sec() -> u64 {
    60
}

fn default_eh_archive_download_concurrency() -> usize {
    1
}

fn deserialize_nonzero_usize<'de, D>(deserializer: D) -> std::result::Result<usize, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = usize::deserialize(deserializer)?;
    if value == 0 {
        return Err(serde::de::Error::custom("must be at least 1"));
    }
    Ok(value)
}

fn default_eh_background_download_enabled() -> bool {
    true
}

fn default_eh_background_download_concurrency() -> usize {
    2
}

fn default_eh_background_download_max_attempts() -> u8 {
    6
}

fn default_eh_pushed_cap() -> usize {
    500
}

fn default_eh_publish_timeout_sec() -> u64 {
    600
}

fn default_eh_publish_concurrency() -> usize {
    2
}

#[derive(Debug, Clone)]
struct MapSource(config::Map<String, config::Value>);

impl config::Source for MapSource {
    fn clone_into_box(&self) -> Box<dyn config::Source + Send + Sync> {
        Box::new(self.clone())
    }

    fn collect(
        &self,
    ) -> std::result::Result<config::Map<String, config::Value>, config::ConfigError> {
        Ok(self.0.clone())
    }
}

const ENV_LIST_KEYS: &[&str] = &[
    "pixiv.default_single",
    "pixiv.default_multi",
    "booru.default_single",
    "ehentai.default_single",
    "ehentai.default_multi",
    "content.sensitive_tags",
];

fn normalize_env_list_keys(env_map: &mut config::Map<String, config::Value>) {
    for &key in ENV_LIST_KEYS {
        let Some(val) = env_map.get_mut(key) else {
            continue;
        };
        let config::ValueKind::String(raw) = &val.kind else {
            continue;
        };
        let origin = val.origin().map(ToOwned::to_owned);
        let items = if raw.trim().is_empty() {
            Vec::new()
        } else {
            raw.split(',')
                .map(|part| {
                    config::Value::new(
                        origin.as_ref(),
                        config::ValueKind::String(part.trim().to_string()),
                    )
                })
                .collect()
        };
        *val = config::Value::new(origin.as_ref(), config::ValueKind::Array(items));
    }
}

impl Config {
    pub fn load() -> Result<(Self, Vec<String>)> {
        Self::load_from(Some(Path::new("config.toml")), None)
    }

    pub(crate) fn load_from(
        file_path: Option<&Path>,
        env_override: Option<HashMap<String, String>>,
    ) -> Result<(Self, Vec<String>)> {
        use config::Source;

        let mut builder = config::Config::builder();
        if let Some(path) = file_path {
            builder = builder.add_source(config::File::from(path).required(false));
        }
        let mut env_map = config::Environment::with_prefix("PIX")
            .separator("__")
            .source(env_override)
            .collect()
            .context("Failed to collect PIX__* environment variables")?;
        normalize_env_list_keys(&mut env_map);
        builder = builder.add_source(MapSource(env_map));

        let raw = builder.build().context("Failed to build configuration")?;
        let mut root = raw
            .cache
            .into_table()
            .context("Configuration root must be a table")?;

        let warnings = legacy_v0::translate_config_map(&mut root)?;

        let config: Self = config::Config::builder()
            .add_source(MapSource(root))
            .build()
            .context("Failed to rebuild translated configuration")?
            .try_deserialize()
            .context("Failed to deserialize configuration")?;

        config.validate()?;
        Ok((config, warnings))
    }

    fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            !self.pixiv.default_single.is_empty(),
            "pixiv.default_single must not be empty"
        );
        anyhow::ensure!(
            !self.pixiv.default_multi.is_empty(),
            "pixiv.default_multi must not be empty"
        );
        anyhow::ensure!(
            self.pixiv.tag_window_days > 0,
            "pixiv.tag_window_days must be positive"
        );
        anyhow::ensure!(
            self.pixiv.tag_scan_target_hours > 0
                && self.pixiv.tag_scan_pages > 0
                && self.pixiv.tag_scan_min_interval_minutes > 0
                && self.pixiv.tag_scan_max_interval_minutes
                    >= self.pixiv.tag_scan_min_interval_minutes,
            "Pixiv tag scan target, page budget and minimum interval must be positive; maximum interval must be >= minimum"
        );

        anyhow::ensure!(
            !self.booru.default_single.is_empty(),
            "booru.default_single must not be empty"
        );
        let mut seen_sites = HashSet::new();
        for site in &self.booru.sites {
            anyhow::ensure!(!site.name.is_empty(), "booru site name must not be empty");
            anyhow::ensure!(
                !site
                    .name
                    .chars()
                    .any(|c| c.is_whitespace() || matches!(c, ':' | '=')),
                "booru site name '{}' must not contain whitespace, ':', or '='",
                site.name
            );
            anyhow::ensure!(
                seen_sites.insert(site.name.to_lowercase()),
                "duplicate booru site name '{}' (case-insensitive)",
                site.name
            );
        }

        anyhow::ensure!(
            !self.ehentai.default_single.is_empty(),
            "ehentai.default_single must not be empty"
        );
        anyhow::ensure!(
            !self.ehentai.default_multi.is_empty(),
            "ehentai.default_multi must not be empty"
        );

        Ok(())
    }

    pub fn log_level(&self) -> tracing::Level {
        match self.logging.level.to_lowercase().as_str() {
            "error" => tracing::Level::ERROR,
            "warn" => tracing::Level::WARN,
            "info" => tracing::Level::INFO,
            "debug" => tracing::Level::DEBUG,
            "trace" => tracing::Level::TRACE,
            _ => tracing::Level::INFO,
        }
    }
}
