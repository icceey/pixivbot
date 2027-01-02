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
