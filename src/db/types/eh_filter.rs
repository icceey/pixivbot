use eh_client::EhGallery;
use serde::{Deserialize, Serialize};

/// Pure filter criteria for e-hentai subscriptions (rating and page count).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EhFilter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_rating: Option<f64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub min_rating_strict: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_pages: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_pages: Option<u32>,
}

impl EhFilter {
    pub fn is_empty(&self) -> bool {
        self.min_rating.is_none() && self.min_pages.is_none() && self.max_pages.is_none()
    }

    /// Task-value filter-key signature using value-encoding (not just presence).
    ///
    /// Format: `r{rating}` for inclusive ratings or `rgt{rating}` for strict
    /// ratings, followed by `p{min_pages}P{max_pages}` (fixed order).
    /// Returns `""` when no filter is set.
    ///
    /// The order is fixed and persisted in `task_value`, so existing rows depend
    /// on it. Do not reorder.
    pub fn task_value_signature(&self) -> String {
        let mut sig = String::new();
        if let Some(r) = self.min_rating {
            if self.min_rating_strict {
                sig.push_str(&format!("rgt{r}"));
            } else {
                sig.push_str(&format!("r{r}"));
            }
        }
        if let Some(p) = self.min_pages {
            sig.push_str(&format!("p{p}"));
        }
        if let Some(p) = self.max_pages {
            sig.push_str(&format!("P{p}"));
        }
        sig
    }

    /// Check if a gallery matches all filter criteria.
    pub fn matches(&self, gallery: &EhGallery) -> bool {
        if let Some(min_rating) = self.min_rating {
            let rating_misses = if self.min_rating_strict {
                gallery.rating <= min_rating
            } else {
                gallery.rating < min_rating
            };
            if rating_misses {
                return false;
            }
        }
        if let Some(min_pages) = self.min_pages {
            if gallery.filecount < min_pages {
                return false;
            }
        }
        if let Some(max_pages) = self.max_pages {
            if gallery.filecount > max_pages {
                return false;
            }
        }
        true
    }

    /// Aggregate multiple filters into the loosest one (most permissive).
    ///
    /// Takes the minimum `min_rating`, minimum `min_pages`, and maximum `max_pages`.
    pub fn aggregate(filters: &[Option<&EhFilter>]) -> EhFilter {
        if filters.is_empty() || filters.iter().any(|f| f.is_none()) {
            return EhFilter::default();
        }

        let filters: Vec<&EhFilter> = filters.iter().filter_map(|f| *f).collect();

        let min_rating = if filters.iter().all(|f| f.min_rating.is_some()) {
            filters.iter().filter_map(|f| f.min_rating).reduce(f64::min)
        } else {
            None
        };
        let min_rating_strict = min_rating.is_some_and(|minimum| {
            filters
                .iter()
                .filter(|filter| filter.min_rating == Some(minimum))
                .all(|filter| filter.min_rating_strict)
        });

        let min_pages = if filters.iter().all(|f| f.min_pages.is_some()) {
            filters.iter().filter_map(|f| f.min_pages).min()
        } else {
            None
        };

        let max_pages = if filters.iter().all(|f| f.max_pages.is_some()) {
            filters.iter().filter_map(|f| f.max_pages).max()
        } else {
            None
        };

        EhFilter {
            min_rating,
            min_rating_strict,
            min_pages,
            max_pages,
        }
    }

    pub fn format_for_display(&self) -> String {
        let mut parts = Vec::new();
        if let Some(rating) = self.min_rating {
            let operator = if self.min_rating_strict { ">" } else { "≥" };
            parts.push(format!("评分{operator}{rating}"));
        }
        if let Some(pages) = self.min_pages {
            parts.push(format!("页数≥{pages}"));
        }
        if let Some(pages) = self.max_pages {
            parts.push(format!("页数≤{pages}"));
        }
        parts.join(" · ")
    }
}
