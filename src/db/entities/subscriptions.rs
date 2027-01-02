use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

use crate::db::types::{
    BooruFilter, DeliveryPreference, EhFilter, PixivTagFilter, SubscriptionFilter,
    SubscriptionState, TagFilter,
};

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Deserialize, Serialize)]
#[sea_orm(table_name = "subscriptions")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub chat_id: i64,
    pub task_id: i32,
    #[serde(default)]
    pub filter_tags: TagFilter,
    #[serde(default)]
    pub filter_config: Option<SubscriptionFilter>,
    #[serde(default)]
    pub delivery: DeliveryPreference,
    pub latest_data: Option<SubscriptionState>,
    pub created_at: DateTime,
}

impl Model {
    pub fn pixiv_tag_filter(&self) -> Option<&PixivTagFilter> {
        match &self.filter_config {
            Some(SubscriptionFilter::PixivTag(filter)) => Some(filter),
            _ => None,
        }
    }

    pub fn booru_filter(&self) -> Option<&BooruFilter> {
        match &self.filter_config {
            Some(SubscriptionFilter::Booru(filter)) => Some(filter),
            _ => None,
        }
    }

    pub fn eh_filter(&self) -> Option<&EhFilter> {
        match &self.filter_config {
            Some(SubscriptionFilter::Ehentai(filter)) => Some(filter),
            _ => None,
        }
    }
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::chats::Entity",
        from = "Column::ChatId",
        to = "super::chats::Column::Id"
    )]
    Chat,
    #[sea_orm(
        belongs_to = "super::tasks::Entity",
        from = "Column::TaskId",
        to = "super::tasks::Column::Id"
    )]
    Task,
}

impl Related<super::chats::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Chat.def()
    }
}

impl Related<super::tasks::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Task.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
