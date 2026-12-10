//! S3-compatible multipart upload to Cloudflare R2 (`ohmsm-history`).

use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use clap::Args;
use object_store::aws::AmazonS3Builder;
use object_store::path::Path as ObjectPath;
use object_store::{Attribute, Attributes, ObjectStore, PutMultipartOptions, WriteMultipart};
use tokio::io::AsyncReadExt;
use tracing::info;

const MULTIPART_CHUNK_BYTES: usize = 10 * 1024 * 1024;
const READ_BUF_BYTES: usize = 1024 * 1024;

#[derive(Args, Debug, Clone, Default)]
pub struct R2UploadArgs {
    /// S3-compatible R2 endpoint URL (e.g. https://<account_id>.r2.cloudflarestorage.com)
    #[arg(long, env = "R2_ENDPOINT")]
    pub r2_endpoint: Option<String>,

    /// Target R2 bucket name (e.g. ohmsm-history); when set on `build`, enables upload
    #[arg(long, env = "R2_BUCKET")]
    pub r2_bucket: Option<String>,

    /// Target object key in the R2 bucket
    #[arg(long, env = "R2_KEY", default_value = "power-history.pmtiles")]
    pub r2_key: String,

    /// R2 S3 API access key ID
    #[arg(long, env = "R2_ACCESS_KEY_ID")]
    pub r2_access_key_id: Option<String>,

    /// R2 S3 API secret access key
    #[arg(long, env = "R2_SECRET_ACCESS_KEY")]
    pub r2_secret_access_key: Option<String>,
}

#[derive(Debug, Clone)]
pub struct R2Config {
    pub endpoint: String,
    pub bucket: String,
    pub key: String,
    pub access_key_id: String,
    pub secret_access_key: String,
}

impl R2UploadArgs {
    /// Validate and resolve optional R2 upload settings. Returns `Ok(None)` when no
    /// R2 bucket/endpoint is configured, or errors immediately if partially configured.
    pub fn resolve_optional(&self) -> Result<Option<R2Config>> {
        let any_set = self.r2_bucket.is_some()
            || self.r2_endpoint.is_some()
            || self.r2_access_key_id.is_some()
            || self.r2_secret_access_key.is_some();
        if !any_set {
            return Ok(None);
        }
        self.resolve_required().map(Some)
    }

    pub fn resolve_required(&self) -> Result<R2Config> {
        let endpoint = non_empty(&self.r2_endpoint, "R2_ENDPOINT / --r2-endpoint")?;
        let bucket = non_empty(&self.r2_bucket, "R2_BUCKET / --r2-bucket")?;
        let access_key_id = non_empty(
            &self.r2_access_key_id,
            "R2_ACCESS_KEY_ID / --r2-access-key-id",
        )?;
        let secret_access_key = non_empty(
            &self.r2_secret_access_key,
            "R2_SECRET_ACCESS_KEY / --r2-secret-access-key",
        )?;
        let key = self.r2_key.trim().trim_start_matches('/').to_owned();
        if key.is_empty() {
            bail!("R2_KEY / --r2-key must not be empty");
        }
        Ok(R2Config {
            endpoint,
            bucket,
            key,
            access_key_id,
            secret_access_key,
        })
    }
}

fn non_empty(val: &Option<String>, label: &str) -> Result<String> {
    match val.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(v) => Ok(v.to_owned()),
        None => bail!("missing required R2 upload setting: {label}"),
    }
}

/// Stream a PMTiles file to Cloudflare R2 via S3 multipart upload (constant RAM).
pub async fn upload_pmtiles(file_path: &Path, cfg: &R2Config) -> Result<()> {
    let t0 = Instant::now();
    let size_bytes = tokio::fs::metadata(file_path)
        .await
        .with_context(|| format!("reading metadata for {}", file_path.display()))?
        .len();
    info!(
        file = %file_path.display(),
        size_mb = format!("{:.2}", size_bytes as f64 / (1024.0 * 1024.0)),
        bucket = %cfg.bucket,
        key = %cfg.key,
        endpoint = %cfg.endpoint,
        "Uploading PMTiles archive to R2"
    );

    let store = AmazonS3Builder::new()
        .with_endpoint(&cfg.endpoint)
        .with_bucket_name(&cfg.bucket)
        .with_region("auto")
        .with_access_key_id(&cfg.access_key_id)
        .with_secret_access_key(&cfg.secret_access_key)
        .build()
        .context("building R2 S3 client")?;

    let location = ObjectPath::from(cfg.key.as_str());
    let opts = PutMultipartOptions::from(Attributes::from_iter([(
        Attribute::ContentType,
        "application/vnd.pmtiles",
    )]));
    let upload = store
        .put_multipart_opts(&location, opts)
        .await
        .with_context(|| format!("starting multipart upload to {}/{}", cfg.bucket, cfg.key))?;

    let mut writer = WriteMultipart::new_with_chunk_size(upload, MULTIPART_CHUNK_BYTES);
    let mut file = tokio::fs::File::open(file_path)
        .await
        .with_context(|| format!("opening {}", file_path.display()))?;
    let mut buf = vec![0u8; READ_BUF_BYTES];

    loop {
        let n = file
            .read(&mut buf)
            .await
            .with_context(|| format!("reading {}", file_path.display()))?;
        if n == 0 {
            break;
        }
        writer.write(&buf[..n]);
        writer
            .wait_for_capacity(4)
            .await
            .context("uploading multipart chunk to R2")?;
    }

    writer
        .finish()
        .await
        .with_context(|| format!("finalizing multipart upload to {}/{}", cfg.bucket, cfg.key))?;

    info!(
        bucket = %cfg.bucket,
        key = %cfg.key,
        size_mb = format!("{:.2}", size_bytes as f64 / (1024.0 * 1024.0)),
        elapsed_s = t0.elapsed().as_secs(),
        "Completed R2 upload"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_optional_returns_none_when_unset_and_errors_when_partial() {
        let empty = R2UploadArgs {
            r2_key: "power-history.pmtiles".into(),
            ..Default::default()
        };
        assert!(empty.resolve_optional().unwrap().is_none());

        let partial = R2UploadArgs {
            r2_bucket: Some("ohmsm-history".into()),
            r2_key: "power-history.pmtiles".into(),
            ..Default::default()
        };
        assert!(partial.resolve_optional().is_err());

        let full = R2UploadArgs {
            r2_endpoint: Some("https://acct.r2.cloudflarestorage.com".into()),
            r2_bucket: Some("ohmsm-history".into()),
            r2_key: "/power-history.pmtiles".into(),
            r2_access_key_id: Some("key".into()),
            r2_secret_access_key: Some("secret".into()),
        };
        let cfg = full.resolve_optional().unwrap().unwrap();
        assert_eq!(cfg.key, "power-history.pmtiles");
        assert_eq!(cfg.bucket, "ohmsm-history");
    }
}
