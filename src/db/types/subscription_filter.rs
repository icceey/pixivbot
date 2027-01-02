use super::{BooruFilter, EhFilter, PixivTagFilter};
use sea_orm::FromJsonQueryResult;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, FromJsonQueryResult)]
#[serde(tag = "type", content = "filter", rename_all = "snake_case")]
pub enum SubscriptionFilter {
    PixivTag(PixivTagFilter),
    Booru(BooruFilter),
    Ehentai(EhFilter),
}
