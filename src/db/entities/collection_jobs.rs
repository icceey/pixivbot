use crate::config::delivery::dedup_preserving_order;
use crate::config::MultiDelivery;
use sea_orm::FromQueryResult;
use tracing::warn;

#[derive(Debug, Clone, PartialEq, Eq, FromQueryResult)]
pub struct Model {
    pub id: i64,
    pub chat_id: i64,
    pub user_id: i64,
    pub source: String,
    pub telegraph: bool,
    pub outputs: Option<String>,
    pub generation: i64,
    pub delivered: i64,
    pub cursor: Option<String>,
    pub retry_count: i32,
}

impl Model {
    pub fn effective_outputs(&self) -> Vec<MultiDelivery> {
        resolve_collection_outputs(self.id, self.telegraph, self.outputs.as_deref())
    }
}

// Consumed by Milestone 3 `/queue` command.
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq, FromQueryResult)]
pub struct ActiveCollectionJob {
    pub id: i64,
    pub chat_id: i64,
    pub user_id: i64,
    pub source: String,
    pub telegraph: bool,
    pub outputs: Option<String>,
    pub status: String,
    pub delivered: i64,
    pub retry_count: i32,
    pub next_retry_at: Option<i64>,
}

#[allow(dead_code)]
impl ActiveCollectionJob {
    pub fn effective_outputs(&self) -> Vec<MultiDelivery> {
        resolve_collection_outputs(self.id, self.telegraph, self.outputs.as_deref())
    }
}

fn resolve_collection_outputs(
    job_id: i64,
    telegraph: bool,
    outputs: Option<&str>,
) -> Vec<MultiDelivery> {
    if let Some(raw) = outputs {
        match serde_json::from_str::<Vec<MultiDelivery>>(raw) {
            Ok(parsed) => {
                let deduped = dedup_preserving_order(parsed);
                if !deduped.is_empty() {
                    return deduped;
                }
                warn!(
                    "Collection job {} has empty outputs JSON; falling back to legacy telegraph={}",
                    job_id, telegraph
                );
            }
            Err(e) => {
                warn!(
                    "Collection job {} has invalid outputs JSON ({e}); falling back to legacy telegraph={}",
                    job_id, telegraph
                );
            }
        }
    }
    if telegraph {
        vec![MultiDelivery::Telegraph]
    } else {
        vec![MultiDelivery::Zip]
    }
}
