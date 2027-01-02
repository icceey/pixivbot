use crate::config::delivery::dedup_preserving_order;
use crate::config::{ImageSize, MultiDelivery, SingleDelivery};
use sea_orm::FromJsonQueryResult;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, FromJsonQueryResult)]
pub struct DeliveryPreference {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub single: Option<Vec<SingleDelivery>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multi: Option<Vec<MultiDelivery>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_size: Option<ImageSize>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub add_telegraph: bool,
}

impl DeliveryPreference {
    pub fn is_empty(&self) -> bool {
        self.single.is_none()
            && self.multi.is_none()
            && self.image_size.is_none()
            && !self.add_telegraph
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if self.single.as_ref().is_some_and(Vec::is_empty) {
            return Err("single 投递方式不能为空");
        }
        if self.multi.as_ref().is_some_and(Vec::is_empty) {
            return Err("multi 投递方式不能为空");
        }
        Ok(())
    }

    pub fn normalize(mut self) -> Self {
        if let Some(single) = self.single.take() {
            self.single = Some(dedup_preserving_order(single));
        }
        if let Some(multi) = self.multi.take() {
            self.multi = Some(dedup_preserving_order(multi));
            self.add_telegraph = false;
        }
        self
    }

    pub fn effective_single<'a>(
        &'a self,
        default_single: &'a [SingleDelivery],
    ) -> &'a [SingleDelivery] {
        self.single
            .as_deref()
            .filter(|v| !v.is_empty())
            .unwrap_or(default_single)
    }

    pub fn effective_multi(&self, default_multi: &[MultiDelivery]) -> Vec<MultiDelivery> {
        if let Some(ref multi) = self.multi {
            if !multi.is_empty() {
                return multi.clone();
            }
        }
        let mut out = default_multi.to_vec();
        if self.add_telegraph && !out.contains(&MultiDelivery::Telegraph) {
            out.push(MultiDelivery::Telegraph);
        }
        out
    }

    pub fn effective_image_size(&self, default_image_size: ImageSize) -> ImageSize {
        self.image_size.unwrap_or(default_image_size)
    }

    pub fn format_for_display(&self) -> String {
        let mut parts = Vec::new();
        if let Some(ref single) = self.single {
            if !single.is_empty() {
                let modes: Vec<&str> = single.iter().map(|m| m.as_str()).collect();
                parts.push(format!("单图 {}", modes.join("+")));
            }
        }
        if let Some(ref multi) = self.multi {
            if !multi.is_empty() {
                let modes: Vec<&str> = multi.iter().map(|m| m.as_short_str()).collect();
                parts.push(format!("多图 {}", modes.join("+")));
            }
        } else if self.add_telegraph {
            parts.push("多图 +tg".to_string());
        }
        if let Some(size) = self.image_size {
            parts.push(format!("清晰度 {}", size.as_short_str()));
        }
        parts.join(" · ")
    }
}

/// Resolved per-delivery E-Hentai output modes serialized into
/// `eh_download_queue.delivery_modes` (JSON).
///
/// When `eh_download_queue.delivery_modes` is `NULL` (legacy/in-flight rows),
/// callers fall back to global `send_archive` and `eh_download_queue.telegraph`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EhDeliveryModes {
    /// Surfaces for a 1-image gallery (`photo`, `file`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub single: Vec<SingleDelivery>,
    /// Surfaces for a >=2-image gallery (`album`, `file`, `zip`, `telegraph`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub multi: Vec<MultiDelivery>,
}

impl EhDeliveryModes {
    /// Resolve delivery modes for a gallery given its metadata page count.
    ///
    /// Single-page galleries (`filecount == Some(1)`) use `single` only so they
    /// never trigger redundant ZIP archive delivery or Telegraph uploads.
    /// Multi-page (or unknown-page-count) galleries use `multi`, omitting
    /// `Telegraph` when Telegraph is unavailable.
    pub fn resolve_for_gallery(
        single: &[SingleDelivery],
        multi: &[MultiDelivery],
        filecount: Option<u32>,
        telegraph_available: bool,
    ) -> Self {
        if filecount == Some(1) {
            Self {
                single: dedup_preserving_order(single.to_vec()),
                multi: Vec::new(),
            }
        } else {
            let multi = dedup_preserving_order(
                multi
                    .iter()
                    .copied()
                    .filter(|mode| telegraph_available || *mode != MultiDelivery::Telegraph)
                    .collect(),
            );
            Self {
                single: Vec::new(),
                multi,
            }
        }
    }

    pub fn normalize(mut self) -> Self {
        self.single = dedup_preserving_order(self.single);
        self.multi = dedup_preserving_order(self.multi);
        self
    }

    pub fn needs_archive(&self) -> bool {
        self.multi.contains(&MultiDelivery::Zip)
    }

    pub fn needs_media(&self) -> bool {
        !self.single.is_empty()
            || self.multi.contains(&MultiDelivery::Album)
            || self.multi.contains(&MultiDelivery::File)
    }

    pub fn needs_telegraph(&self) -> bool {
        self.multi.contains(&MultiDelivery::Telegraph)
    }

    /// Order-preserving union of two delivery mode specifications.
    pub fn merged_with(&self, other: &Self) -> Self {
        let mut single = self.single.clone();
        single.extend(other.single.iter().copied());
        let mut multi = self.multi.clone();
        multi.extend(other.multi.iter().copied());
        Self { single, multi }.normalize()
    }

    pub fn without_telegraph(&self) -> Self {
        let mut copy = self.clone();
        copy.multi.retain(|mode| *mode != MultiDelivery::Telegraph);
        copy
    }

    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }

    pub fn from_json(raw: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str::<Self>(raw).map(Self::normalize)
    }
}
