use crate::db::repo::Repo;
use anyhow::{bail, ensure, Context, Result};
use media_publish::{
    ImageUploadInput, IpfS3PreviewRewriteConfig, TelegraphGalleryPageResult, TelegraphPublisher,
    TelegraphRewriteData,
};
use std::path::PathBuf;
use tracing::warn;

const TELEGRAPH_UPLOAD_BATCH_SIZE: usize = 5;

/// Marker attached to errors from the image-upload phase (before any Telegraph page is created)
/// so callers like `CollectionEngine` can retry upload failures without retrying page creation.
#[derive(Debug, Clone, Copy)]
pub(crate) enum TelegraphPublishStage {
    ImageUpload,
}

impl std::fmt::Display for TelegraphPublishStage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ImageUpload => f.write_str("Image upload failed before Telegraph page creation"),
        }
    }
}

/// Upload local image files in batches of 5 and create a Telegraph gallery page.
///
/// When `rewrite_config` is `Some`, creates the page strictly using preview gateway URLs via
/// `create_gallery_page_with_url_pairs_strict` so callers can enqueue a delayed gateway rewrite.
/// Otherwise creates the page strictly using public URLs via `create_gallery_page_strict`.
pub async fn publish_images_to_telegraph(
    publisher: &TelegraphPublisher,
    rewrite_config: Option<&IpfS3PreviewRewriteConfig>,
    title: &str,
    files: &[(PathBuf, String)],
) -> Result<TelegraphGalleryPageResult> {
    ensure!(!files.is_empty(), "No images to publish to Telegraph");

    let mut all_url_pairs = Vec::with_capacity(files.len());
    for batch in files.chunks(TELEGRAPH_UPLOAD_BATCH_SIZE) {
        let mut image_data = Vec::with_capacity(batch.len());
        for (path, filename) in batch {
            let bytes = tokio::fs::read(path)
                .await
                .with_context(|| format!("Failed to read image {filename}"))?;
            image_data.push((filename.clone(), bytes));
        }
        let inputs: Vec<_> = image_data
            .iter()
            .map(|(filename, bytes)| ImageUploadInput {
                filename: filename.as_str(),
                bytes: bytes.as_slice(),
                resume_context: None,
            })
            .collect();
        let url_pairs = publisher
            .image_uploader
            .upload_images_with_url_pairs(&inputs)
            .await
            .context(TelegraphPublishStage::ImageUpload)?;
        if url_pairs.len() != batch.len() {
            bail!(
                "Image uploader returned {} URL pairs for {} images",
                url_pairs.len(),
                batch.len()
            );
        }
        all_url_pairs.extend(url_pairs);
    }

    if let Some(cfg) = rewrite_config {
        publisher
            .client
            .create_gallery_page_with_url_pairs_strict(
                title,
                &all_url_pairs,
                Some(cfg.preview_gateway_url.as_str()),
                Some(cfg.public_gateway_url.as_str()),
            )
            .await
            .context("Failed to create Telegraph gallery page")
    } else {
        let public_urls: Vec<String> = all_url_pairs
            .into_iter()
            .map(|pair| pair.public_url)
            .collect();
        let first_page_url = publisher
            .client
            .create_gallery_page_strict(title, &public_urls)
            .await
            .context("Failed to create Telegraph gallery page")?;
        Ok(TelegraphGalleryPageResult {
            first_page_url,
            rewrite_data: None,
        })
    }
}

/// Persist a delayed gateway rewrite job if both `rewrite_data` and `rewrite_config` are present.
///
/// Logs a warning on persistence errors rather than failing an already-sent Telegram message.
pub async fn enqueue_rewrite_if_needed(
    repo: &Repo,
    rewrite_data: Option<TelegraphRewriteData>,
    rewrite_config: Option<&IpfS3PreviewRewriteConfig>,
) {
    let (Some(data), Some(cfg)) = (rewrite_data, rewrite_config) else {
        return;
    };
    let payload_json = match serde_json::to_string(&data) {
        Ok(json) => json,
        Err(e) => {
            warn!("Failed to serialize Telegraph rewrite payload: {e:#}");
            return;
        }
    };
    if let Err(e) = repo
        .enqueue_telegraph_rewrite(payload_json, cfg.delay_sec)
        .await
    {
        warn!("Failed to enqueue Telegraph gateway rewrite: {e:#}");
    }
}
