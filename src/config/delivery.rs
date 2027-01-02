use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SingleDelivery {
    Photo,
    File,
}

impl SingleDelivery {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Photo => "photo",
            Self::File => "file",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MultiDelivery {
    Album,
    File,
    Zip,
    Telegraph,
}

impl MultiDelivery {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Album => "album",
            Self::File => "file",
            Self::Zip => "zip",
            Self::Telegraph => "telegraph",
        }
    }

    pub const fn as_short_str(self) -> &'static str {
        match self {
            Self::Album => "album",
            Self::File => "file",
            Self::Zip => "zip",
            Self::Telegraph => "tg",
        }
    }

    pub fn from_config_str(value: &str) -> Option<Self> {
        match value {
            "album" => Some(Self::Album),
            "file" => Some(Self::File),
            "zip" => Some(Self::Zip),
            "telegraph" => Some(Self::Telegraph),
            _ => None,
        }
    }
}

pub fn dedup_preserving_order<T: Eq + Copy>(items: Vec<T>) -> Vec<T> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

pub(crate) fn deserialize_non_empty_delivery<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Eq + Copy,
{
    let items = Vec::<T>::deserialize(deserializer)?;
    let deduped = dedup_preserving_order(items);
    if deduped.is_empty() {
        return Err(serde::de::Error::custom(
            "delivery list must contain at least one delivery method",
        ));
    }
    Ok(deduped)
}
