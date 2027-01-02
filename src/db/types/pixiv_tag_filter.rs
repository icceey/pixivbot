use pixiv_client::Illust;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PixivTagFilter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_bookmarks: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_views: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_bookmark_rate: Option<f64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub min_bookmark_rate_strict: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_pages: Option<i64>,
}

impl PixivTagFilter {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.min_views.is_some_and(|v| v <= 0) {
            return Err("浏览量须为正整数");
        }
        if self.min_bookmarks.is_some_and(|b| b <= 0) {
            return Err("收藏阈值须为正整数");
        }
        if self.min_bookmark_rate.is_some_and(|r| {
            !r.is_finite()
                || !(0.0..=1.0).contains(&r)
                || (self.min_bookmark_rate_strict && r >= 1.0)
        }) {
            return Err("收藏率须为 0 到 1 之间的小数");
        }
        if self.min_views.is_none() && self.min_bookmarks.is_none() {
            return Err("请至少设置浏览量 v 或收藏量 b");
        }
        if self.max_pages.is_some_and(|p| p <= 0) {
            return Err("图片数量须为正整数");
        }
        Ok(())
    }

    pub fn matches(&self, illust: &Illust) -> bool {
        self.min_views
            .is_none_or(|min| min <= 0 || illust.total_view >= min as u64)
            && self
                .min_bookmarks
                .is_none_or(|min| min <= 0 || illust.total_bookmarks >= min as u64)
            && self.min_bookmark_rate.is_none_or(|min| {
                if illust.total_view == 0 {
                    return false;
                }
                let rate = illust.total_bookmarks as f64 / illust.total_view as f64;
                if self.min_bookmark_rate_strict {
                    rate > min
                } else {
                    rate >= min
                }
            })
            && self
                .max_pages
                .is_none_or(|limit| i64::from(illust.page_count) <= limit)
    }

    pub fn format_for_display(&self) -> String {
        let mut parts = Vec::new();
        if let Some(min) = self.min_views {
            parts.push(format!("浏览≥{min}"));
        }
        if let Some(min) = self.min_bookmarks {
            parts.push(format!("收藏≥{min}"));
        }
        if let Some(rate) = self.min_bookmark_rate {
            let operator = if self.min_bookmark_rate_strict {
                ">"
            } else {
                "≥"
            };
            parts.push(format!("收藏率{operator}{}%", format_percent(rate)));
        }
        if let Some(limit) = self.max_pages {
            parts.push(format!("页数≤{limit}"));
        }
        parts.join(" · ")
    }
}

fn format_percent(rate: f64) -> String {
    let raw = format!("{:.4}", rate * 100.0);
    let trimmed = raw.trim_end_matches('0').trim_end_matches('.');
    trimmed.to_string()
}
