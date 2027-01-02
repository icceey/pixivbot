use crate::db::{
    entities::telegraph_rewrites,
    repo::{telegraph_rewrites::TelegraphRewriteRetryOutcome, Repo},
};
use crate::scheduler::helpers::sleep_or_shutdown;
use anyhow::{Context, Result};
use media_publish::{rewrite_ipfs_gateway_nodes, TelegraphClient, TelegraphRewriteData};
use std::sync::Arc;
use tokio::sync::watch;
use tracing::{error, info, warn};

const DEFAULT_STALE_AFTER_SEC: i64 = 600;
const MIN_POLL_INTERVAL_SEC: u64 = 10;

pub struct TelegraphRewriteWorker {
    repo: Arc<Repo>,
    telegraph: Arc<TelegraphClient>,
    poll_interval_sec: u64,
    max_retry_count: u8,
}

impl TelegraphRewriteWorker {
    pub fn new(
        repo: Arc<Repo>,
        telegraph: Arc<TelegraphClient>,
        poll_interval_sec: u64,
        max_retry_count: u8,
    ) -> Self {
        Self {
            repo,
            telegraph,
            poll_interval_sec,
            max_retry_count,
        }
    }

    pub async fn run(self, mut shutdown: watch::Receiver<bool>) {
        let idle_wait =
            tokio::time::Duration::from_secs(self.poll_interval_sec.max(MIN_POLL_INTERVAL_SEC));
        loop {
            if *shutdown.borrow() {
                break;
            }
            match self.tick().await {
                Ok(true) => continue,
                Ok(false) => {}
                Err(error) => error!("TelegraphRewriteWorker tick error: {:#}", error),
            }
            if sleep_or_shutdown(idle_wait, &mut shutdown).await {
                break;
            }
        }
    }

    pub async fn tick(&self) -> Result<bool> {
        let Some(row) = self
            .repo
            .claim_next_due_telegraph_rewrite(DEFAULT_STALE_AFTER_SEC)
            .await?
        else {
            return Ok(false);
        };
        let generation = row
            .started_at
            .context("Claimed telegraph_rewrites row is missing started_at generation")?;

        if let Err(err) = self.process(&row).await {
            error!("Telegraph rewrite {} failed: {:#}", row.id, err);
            match self
                .repo
                .schedule_telegraph_rewrite_retry(
                    row.id,
                    generation,
                    &format!("{err:#}"),
                    self.max_retry_count,
                )
                .await?
            {
                TelegraphRewriteRetryOutcome::RetryScheduled => {}
                TelegraphRewriteRetryOutcome::TerminalFailure => {
                    warn!(
                        "Telegraph rewrite {} permanently failed after {} retries",
                        row.id, self.max_retry_count
                    );
                }
                TelegraphRewriteRetryOutcome::Stale => {
                    warn!(
                        "Ignoring stale retry update for Telegraph rewrite {}",
                        row.id
                    );
                }
            }
            return Ok(true);
        }

        if self
            .repo
            .mark_telegraph_rewrite_done(row.id, generation)
            .await?
        {
            info!("Rewrote Telegraph page URLs for rewrite {}", row.id);
        } else {
            warn!("Ignoring stale completion for Telegraph rewrite {}", row.id);
        }
        Ok(true)
    }

    async fn process(&self, row: &telegraph_rewrites::Model) -> Result<()> {
        let data: TelegraphRewriteData = serde_json::from_str(&row.payload_json)
            .context("Failed to deserialize Telegraph rewrite payload")?;
        for page in &data.pages {
            let content = rewrite_ipfs_gateway_nodes(
                &page.content,
                &data.preview_gateway_url,
                &data.public_gateway_url,
            );
            self.telegraph
                .edit_page(&page.path, &page.title, &content)
                .await
                .with_context(|| format!("Failed to edit Telegraph page {}", page.path))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::repo::tests_helpers::setup_test_db;
    use media_publish::{Node, TelegraphRewritePage};
    use sea_orm::EntityTrait;
    use serde_json::{json, Value};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn worker_rewrites_due_preview_gateway_urls_and_leaves_future_rows_pending() -> Result<()>
    {
        let repo = Arc::new(setup_test_db().await?);
        let server = MockServer::start().await;

        let due_payload = TelegraphRewriteData {
            pages: vec![
                TelegraphRewritePage {
                    path: "Gallery-Page-2".into(),
                    title: "Gallery (continued)".into(),
                    content: vec![Node::img("https://preview.example/ipfs/QmPage2")],
                },
                TelegraphRewritePage {
                    path: "Gallery-Page-1".into(),
                    title: "Gallery".into(),
                    content: vec![
                        Node::img("https://preview.example/ipfs/QmPage1"),
                        Node::link("https://telegra.ph/Gallery-Page-2", "Next Page →"),
                    ],
                },
            ],
            preview_gateway_url: "https://preview.example/ipfs".into(),
            public_gateway_url: "https://ipfs.io/ipfs".into(),
        };
        let due_id = repo
            .enqueue_telegraph_rewrite(serde_json::to_string(&due_payload)?, 0)
            .await?;
        let future_id = repo
            .enqueue_telegraph_rewrite(serde_json::to_string(&due_payload)?, 3600)
            .await?;

        Mock::given(method("POST"))
            .and(path("/editPage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true,
                "result": {"url": "https://telegra.ph/Gallery-Page-1"}
            })))
            .expect(2)
            .mount(&server)
            .await;

        let client = Arc::new(TelegraphClient::new_with_urls(
            "test_token".into(),
            format!("{}/unused-upload", server.uri()),
            server.uri(),
        ));
        let worker = TelegraphRewriteWorker::new(Arc::clone(&repo), client, 30, 3);

        assert!(worker.tick().await?);
        assert!(!worker.tick().await?);

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        let edited_pages: Vec<(String, String, Value)> = requests
            .iter()
            .map(|req| {
                let mut page_path = String::new();
                let mut title = String::new();
                let mut content = Value::Null;
                for (k, v) in url::form_urlencoded::parse(&req.body) {
                    match k.as_ref() {
                        "path" => page_path = v.into_owned(),
                        "title" => title = v.into_owned(),
                        "content" => content = serde_json::from_str(&v).unwrap(),
                        _ => {}
                    }
                }
                (page_path, title, content)
            })
            .collect();

        assert_eq!(edited_pages[0].0, "Gallery-Page-2");
        assert_eq!(edited_pages[0].1, "Gallery (continued)");
        assert_eq!(
            edited_pages[0].2,
            json!([{"tag": "img", "attrs": {"src": "https://ipfs.io/ipfs/QmPage2"}}])
        );

        assert_eq!(edited_pages[1].0, "Gallery-Page-1");
        assert_eq!(edited_pages[1].1, "Gallery");
        assert_eq!(
            edited_pages[1].2,
            json!([
                {"tag": "img", "attrs": {"src": "https://ipfs.io/ipfs/QmPage1"}},
                {"tag": "a", "attrs": {"href": "https://telegra.ph/Gallery-Page-2"}, "children": ["Next Page →"]}
            ])
        );

        let done = telegraph_rewrites::Entity::find_by_id(due_id)
            .one(repo.db())
            .await?
            .unwrap();
        assert!(done.rewritten_at.is_some());
        assert!(done.started_at.is_none());
        assert!(done.error.is_none());

        let future = telegraph_rewrites::Entity::find_by_id(future_id)
            .one(repo.db())
            .await?
            .unwrap();
        assert!(future.rewritten_at.is_none());
        assert!(future.started_at.is_none());
        Ok(())
    }
}
