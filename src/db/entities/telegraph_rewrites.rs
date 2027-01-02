use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Deserialize, Serialize)]
#[sea_orm(table_name = "telegraph_rewrites")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub payload_json: String,
    pub rewrite_after: i64,
    pub started_at: Option<i64>,
    pub next_retry_at: Option<i64>,
    pub retry_count: i32,
    pub error: Option<String>,
    pub rewritten_at: Option<i64>,
    pub created_at: i64,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
