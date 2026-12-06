mod zip;

#[cfg(test)]
pub(super) use zip::{
    ipfs3_zip_archive_is_compatible, ipfs3_zip_entry_cids, parse_ipfs3_zip_extract_result,
};

use super::s3::{
    default_multipart_image_threshold_mb, default_multipart_part_size_mb, default_s3_path_style,
    default_s3_request_timeout_sec, deserialize_multipart_part_size_mb, image_uses_multipart,
    multipart_part_size_bytes, parse_complete_multipart_upload_result,
    validate_complete_multipart_target,
};
use super::s3_multipart::{
    abort_upload_state as abort_multipart_upload_state, fingerprint_fields, put_object_stream,
    retry_put_object, sha256_hex, upload_multipart, zip_put_extension_is_explicitly_unsupported,
    CapabilityState, CompletionEvidence, CreateExtension, HeadRecovery, MultipartCapability,
    MultipartOperation, MultipartOutcome, MultipartUploadRequest, ProviderKind,
    IPFS3_DECOMPRESS_TAGGING,
};
use super::{
    detect_content_type, image_object_key, multipart_uploader_identity, required_config,
    validate_http_url, ImageUploadInput, ImageUploader, ZipArchiveUploadInput,
};
use crate::error::{Error, Result, UploadStateError};
use crate::telegraph::TelegraphImageUrlPair;
use async_trait::async_trait;
use reqwest::header::{HeaderName, HeaderValue};
use s3::creds::Credentials;
use s3::{Bucket, Region};
use serde::Deserialize;
use std::num::NonZeroU64;
use std::time::Duration;

#[derive(Debug, Clone, Deserialize)]
pub struct IpfS3UploaderConfig {
    #[serde(default)]
    pub endpoint_url: Option<String>,
    #[serde(default)]
    pub bucket: Option<String>,
    #[serde(default)]
    pub region: Option<String>,
    #[serde(default)]
    pub access_key_id: Option<String>,
    #[serde(default)]
    pub secret_access_key: Option<String>,
    #[serde(default)]
    pub gateway_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_gateway_url: Option<String>,
    #[serde(default = "default_ipfs_preview_rewrite_delay_sec")]
    pub preview_rewrite_delay_sec: u64,
    #[serde(default)]
    pub key_prefix: String,
    #[serde(default = "default_s3_path_style")]
    pub path_style: bool,
    #[serde(default = "default_s3_request_timeout_sec")]
    pub request_timeout_sec: NonZeroU64,
    #[serde(default = "default_multipart_image_threshold_mb")]
    pub multipart_image_threshold_mb: u64,
    #[serde(
        default = "default_multipart_part_size_mb",
        deserialize_with = "deserialize_multipart_part_size_mb"
    )]
    pub multipart_part_size_mb: u64,
    #[serde(default)]
    pub warm_public_gateway_after_upload: bool,
    #[serde(default = "default_ipfs3_zip_extract_enabled")]
    pub zip_extract_enabled: bool,
}

pub(super) fn default_ipfs_preview_rewrite_delay_sec() -> u64 {
    600
}

fn default_ipfs3_zip_extract_enabled() -> bool {
    true
}

impl Default for IpfS3UploaderConfig {
    fn default() -> Self {
        Self {
            endpoint_url: None,
            bucket: None,
            region: None,
            access_key_id: None,
            secret_access_key: None,
            gateway_url: None,
            preview_gateway_url: None,
            preview_rewrite_delay_sec: default_ipfs_preview_rewrite_delay_sec(),
            key_prefix: String::new(),
            path_style: default_s3_path_style(),
            request_timeout_sec: default_s3_request_timeout_sec(),
            multipart_image_threshold_mb: default_multipart_image_threshold_mb(),
            multipart_part_size_mb: default_multipart_part_size_mb(),
            warm_public_gateway_after_upload: false,
            zip_extract_enabled: default_ipfs3_zip_extract_enabled(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpfS3PreviewRewriteConfig {
    pub preview_gateway_url: String,
    pub public_gateway_url: String,
    pub delay_sec: u64,
}

impl IpfS3UploaderConfig {
    pub(super) fn required(&self) -> Result<ResolvedIpfS3UploaderConfig> {
        Ok(ResolvedIpfS3UploaderConfig {
            endpoint_url: validate_http_url(
                "image_upload.ipfs3.endpoint_url",
                &required_config("image_upload.ipfs3.endpoint_url", &self.endpoint_url)?,
            )?,
            bucket: required_config("image_upload.ipfs3.bucket", &self.bucket)?,
            region: required_config("image_upload.ipfs3.region", &self.region)?,
            access_key_id: required_config(
                "image_upload.ipfs3.access_key_id",
                &self.access_key_id,
            )?,
            secret_access_key: required_config(
                "image_upload.ipfs3.secret_access_key",
                &self.secret_access_key,
            )?,
            gateway_url: validate_http_url(
                "image_upload.ipfs3.gateway_url",
                &required_config("image_upload.ipfs3.gateway_url", &self.gateway_url)?,
            )?
            .trim_end_matches('/')
            .to_string(),
            preview_gateway_url: self
                .preview_gateway_url
                .as_ref()
                .map(|url| validate_http_url("image_upload.ipfs3.preview_gateway_url", url))
                .transpose()?
                .map(|url| url.trim_end_matches('/').to_string()),
            preview_rewrite_delay_sec: self.preview_rewrite_delay_sec,
            key_prefix: self.key_prefix.trim_matches('/').to_string(),
            path_style: self.path_style,
            request_timeout: Duration::from_secs(self.request_timeout_sec.get()),
            multipart_image_threshold_mb: self.multipart_image_threshold_mb,
            multipart_part_size: multipart_part_size_bytes(self.multipart_part_size_mb)?,
            warm_public_gateway_after_upload: self.warm_public_gateway_after_upload,
            zip_extract_enabled: self.zip_extract_enabled,
        })
    }
}

#[derive(Debug, Clone)]
pub(super) struct ResolvedIpfS3UploaderConfig {
    endpoint_url: String,
    bucket: String,
    region: String,
    access_key_id: String,
    secret_access_key: String,
    pub(super) gateway_url: String,
    pub(super) preview_gateway_url: Option<String>,
    pub(super) preview_rewrite_delay_sec: u64,
    key_prefix: String,
    path_style: bool,
    request_timeout: Duration,
    multipart_image_threshold_mb: u64,
    multipart_part_size: u64,
    warm_public_gateway_after_upload: bool,
    zip_extract_enabled: bool,
}

pub(super) fn ipfs3_cid_from_etag(etag: &str) -> Option<String> {
    let cid = etag.trim().trim_matches('"').trim();
    (!cid.is_empty()).then(|| cid.to_string())
}

pub struct IpfS3Uploader {
    pub(super) bucket: Box<Bucket>,
    config: ResolvedIpfS3UploaderConfig,
    gateway_http: reqwest::Client,
    multipart_http: reqwest::Client,
    pub(super) standard_multipart: MultipartCapability,
    pub(super) multipart_zip_extract: MultipartCapability,
    pub(super) single_put_zip_extract: MultipartCapability,
    uploader_identity_sha256: String,
}

impl IpfS3Uploader {
    pub fn from_config(config: &IpfS3UploaderConfig) -> Result<Self> {
        let config = config.required()?;
        let credentials = Credentials::new(
            Some(&config.access_key_id),
            Some(&config.secret_access_key),
            None,
            None,
            None,
        )
        .map_err(|e| Error::Other(format!("invalid ipfS3 credentials: {e}")))?;
        let region = Region::Custom {
            region: config.region.clone(),
            endpoint: config.endpoint_url.clone(),
        };
        let mut bucket = Bucket::new(&config.bucket, region, credentials)
            .and_then(|bucket| bucket.with_request_timeout(config.request_timeout))
            .map_err(|e| Error::Other(format!("failed to build ipfS3 bucket client: {e}")))?;
        if config.path_style {
            bucket = bucket.with_path_style();
        }
        let gateway_http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build()?;
        let multipart_http = reqwest::Client::builder()
            .timeout(config.request_timeout)
            .build()?;
        let uploader_identity_sha256 = multipart_uploader_identity(
            ProviderKind::IpfS3,
            &config.endpoint_url,
            &config.region,
            &config.bucket,
            config.path_style,
        )?;
        Ok(Self {
            bucket,
            config,
            gateway_http,
            multipart_http,
            standard_multipart: MultipartCapability::default(),
            multipart_zip_extract: MultipartCapability::default(),
            single_put_zip_extract: MultipartCapability::default(),
            uploader_identity_sha256,
        })
    }

    fn warm_public_gateway(&self, cid: &str) {
        if !self.config.warm_public_gateway_after_upload {
            return;
        }

        let url = format!("{}/{}", self.config.gateway_url, cid);
        let gateway_http = self.gateway_http.clone();
        tokio::spawn(async move {
            match gateway_http.head(&url).send().await {
                Ok(resp) if !resp.status().is_success() => {
                    tracing::debug!("IPFS gateway warmup returned {} for {}", resp.status(), url);
                }
                Ok(_) => {}
                Err(e) => tracing::debug!("IPFS gateway warmup failed for {}: {}", url, e),
            }
        });
    }

    fn url_pair_for_cid(&self, cid: &str) -> TelegraphImageUrlPair {
        let public_url = format!("{}/{cid}", self.config.gateway_url);
        let preview_url = self
            .config
            .preview_gateway_url
            .as_ref()
            .map(|gateway| format!("{gateway}/{cid}"))
            .unwrap_or_else(|| public_url.clone());
        TelegraphImageUrlPair {
            preview_url,
            public_url,
            cid: Some(cid.to_owned()),
        }
    }

    async fn upload_image_single_put(
        &self,
        key: &str,
        bytes: &[u8],
        content_type: &str,
    ) -> Result<String> {
        let response = retry_put_object(|| {
            self.bucket
                .put_object_with_content_type(key, bytes, content_type)
        })
        .await
        .map_err(|e| Error::Other(format!("ipfS3 put_object failed for key {key}: {e}")))?;
        let status = response.status_code();
        if !(200..300).contains(&status) {
            return Err(Error::Api {
                message: format!("ipfS3 put_object returned {status} for key {key}"),
                status,
            });
        }
        let etag = response.as_str().map_err(|e| {
            Error::Other(format!(
                "ipfS3 put_object for key {key} returned non-UTF-8 ETag: {e}"
            ))
        })?;
        ipfs3_cid_from_etag(etag).ok_or_else(|| {
            Error::Other(format!(
                "ipfS3 put_object for key {key} returned no ETag (CID); \
                 cannot build public URL"
            ))
        })
    }

    fn cid_from_multipart_completion(
        &self,
        object_key: &str,
        evidence: &CompletionEvidence,
    ) -> Result<String> {
        let etag = match evidence {
            CompletionEvidence::Response(response) => {
                let result = parse_complete_multipart_upload_result(response.bytes())?;
                validate_complete_multipart_target(&result, &self.config.bucket, object_key)?;
                result.etag
            }
            CompletionEvidence::RecoveredHead { etag: Some(etag) } => etag.clone(),
            CompletionEvidence::RecoveredHead { etag: None } => {
                return Err(Error::Other(
                    "ipfS3 multipart recovery returned no ETag (CID) evidence".into(),
                ));
            }
        };
        ipfs3_cid_from_etag(&etag).ok_or_else(|| {
            Error::Other("ipfS3 multipart Complete response had no ETag (CID)".into())
        })
    }

    pub async fn upload_images_with_url_pairs(
        &self,
        images: &[ImageUploadInput<'_>],
    ) -> Result<Vec<TelegraphImageUrlPair>> {
        let mut urls = Vec::with_capacity(images.len());
        for (index, image) in images.iter().enumerate() {
            let key = image_object_key(&self.config.key_prefix, index + 1, image);
            let content_type = detect_content_type(image.bytes);
            if !image_uses_multipart(image.bytes.len(), self.config.multipart_image_threshold_mb)
                || self.standard_multipart.state() == CapabilityState::Unsupported
            {
                let cid = self
                    .upload_image_single_put(&key, image.bytes, &content_type)
                    .await?;
                self.warm_public_gateway(&cid);
                urls.push(self.url_pair_for_cid(&cid));
                continue;
            }

            let (manifest_path, logical_object_id) = match image.resume_context {
                Some(context) => (Some(context.manifest_path), context.logical_object_id),
                None => (None, key.as_str()),
            };
            match upload_multipart(
                self.bucket.as_ref(),
                &self.multipart_http,
                MultipartUploadRequest {
                    provider: ProviderKind::IpfS3,
                    uploader_identity_sha256: &self.uploader_identity_sha256,
                    candidate_object_key: key.clone(),
                    logical_object_id,
                    reader: Box::new(std::io::Cursor::new(image.bytes)),
                    object_len: image.bytes.len() as u64,
                    object_sha256: sha256_hex(image.bytes),
                    part_size: self.config.multipart_part_size,
                    content_type: &content_type,
                    manifest_path,
                    create_extension: CreateExtension::None,
                    head_recovery: HeadRecovery::IpfS3ImageByLengthAndEtag,
                },
            )
            .await?
            {
                MultipartOutcome::Unsupported { .. } => {
                    self.standard_multipart.mark_unsupported();
                    let cid = self
                        .upload_image_single_put(&key, image.bytes, &content_type)
                        .await?;
                    self.warm_public_gateway(&cid);
                    urls.push(self.url_pair_for_cid(&cid));
                }
                MultipartOutcome::Completed(completed) => {
                    let cid = self.cid_from_multipart_completion(
                        &completed.object_key,
                        &completed.evidence,
                    )?;
                    let pair = self.url_pair_for_cid(&cid);
                    self.standard_multipart.mark_supported();
                    completed.remove_manifest().await?;
                    self.warm_public_gateway(&cid);
                    urls.push(pair);
                }
            }
        }
        Ok(urls)
    }
}

#[async_trait]
impl ImageUploader for IpfS3Uploader {
    fn supports_zip_archive_upload(&self) -> bool {
        self.config.zip_extract_enabled
    }

    async fn abort_upload_state(
        &self,
        uploads_dir: &std::path::Path,
    ) -> std::result::Result<(), UploadStateError> {
        abort_multipart_upload_state(
            self.bucket.as_ref(),
            ProviderKind::IpfS3,
            &self.uploader_identity_sha256,
            uploads_dir,
        )
        .await
    }

    async fn upload_images(&self, images: &[ImageUploadInput<'_>]) -> Result<Vec<String>> {
        Ok(IpfS3Uploader::upload_images_with_url_pairs(self, images)
            .await?
            .into_iter()
            .map(|pair| pair.preview_url)
            .collect())
    }

    async fn upload_images_with_url_pairs(
        &self,
        images: &[ImageUploadInput<'_>],
    ) -> Result<Vec<TelegraphImageUrlPair>> {
        IpfS3Uploader::upload_images_with_url_pairs(self, images).await
    }

    async fn upload_zip_archive_with_url_pairs(
        &self,
        archive: ZipArchiveUploadInput<'_>,
    ) -> Result<Option<Vec<TelegraphImageUrlPair>>> {
        IpfS3Uploader::upload_zip_archive_with_url_pairs(self, archive).await
    }
}
