//! The publishing sequence: `init`, one `PUT` per file to its presigned URL, `commit`.

use std::collections::{BTreeMap, BTreeSet};
use std::time::SystemTime;

use tokio::task::JoinSet;

use crate::client::Client;
use crate::error::{Error, Result};
use crate::models::{
    FileUpload, PublishCommitResponse, PublishFile, PublishInitRequest, PublishInitResponse,
    SetTagRequest, SetTagResponse,
};
use crate::packager::{Package, PackageFile};
use crate::retry::is_retryable;
use crate::upload::Uploader;

/// `init` is called at most this many times per publish, not counting the restarts after
/// `409 upload_stale`.
pub const MAX_INITS: u32 = 2;

/// How often a publish starts again after `409 upload_stale`.
pub const MAX_STALE_RESTARTS: u32 = 3;

/// How many files are uploaded at the same time by default.
pub const DEFAULT_PARALLEL_UPLOADS: usize = 4;

/// The registry's limit for a request body (`docs/api.md` 1.2).
pub const MAX_REQUEST_BYTES: usize = 4 * 1024 * 1024;

/// Options of a publish.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PublishOptions {
    /// Stop after the registry accepted the declaration (`init`).
    pub dry_run: bool,
    /// npm dist-tag to point at the version.
    pub tag: Option<String>,
    /// Generic only: `Some(true)` adds the files to an already published version,
    /// `Some(false)` requires a new version; `None` omits the field.
    pub append: Option<bool>,
    /// Files uploaded at the same time; `None` means [`DEFAULT_PARALLEL_UPLOADS`].
    pub parallel: Option<usize>,
    /// `oci` only: what to do about the manual tags when the version already exists.
    pub retag: Option<Retag>,
}

/// The manual tags to point at an already published version, as long as it is the same
/// image. The registry compares the digest, so a tag never ends up on another one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Retag {
    /// Root digest of the local image, `sha256:<hex>`.
    pub digest: String,
    /// The manual tags; with none, an existing version is an error as usual.
    pub tags: Vec<String>,
}

/// Result of a publish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublishOutcome {
    /// `--dry-run`: the registry accepted the declaration; nothing was uploaded.
    DryRun {
        /// The `init` response. Its presigned URLs are secrets and must not be printed.
        init: PublishInitResponse,
    },
    /// The version was published.
    Published {
        /// The `commit` response.
        response: PublishCommitResponse,
    },
    /// The version was already published with the same root digest; the requested tags
    /// point at it now ([`PublishOptions::retag`]).
    Retagged {
        /// One answer per tag.
        tags: Vec<SetTagResponse>,
    },
}

/// What a publish is doing, for progress output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishEvent<'a> {
    /// The registry accepted the declaration and the uploads start.
    Uploading {
        /// Files to upload.
        files: usize,
        /// Their size in bytes.
        bytes: u64,
        /// Files the registry already has.
        present: usize,
    },
    /// A file was uploaded.
    Uploaded {
        /// The file.
        file: &'a PackageFile,
        /// Files uploaded so far.
        done: usize,
        /// Files to upload.
        total: usize,
    },
    /// The publish starts again from `init`.
    Restarting {
        /// Why.
        reason: &'a str,
    },
}

/// [`publish_with`] without progress.
pub async fn publish(
    client: &Client,
    package: &Package,
    opts: PublishOptions,
) -> Result<PublishOutcome> {
    publish_with(client, package, opts, &mut |_| {}).await
}

/// Publishes `package` through `client`.
///
/// Calls `init`, uploads every file the registry does not have yet (a bounded number at a
/// time) and calls `commit`. A new `init` is made (at most [`MAX_INITS`] in total) when an
/// upload URL expires or is about to expire, or when `commit` reports `409 upload_mismatch`
/// or `400 upload_incomplete`, and, after a pause and at most [`MAX_STALE_RESTARTS`] times,
/// on `409 upload_stale`; files are uploaded again after a new `init`. `commit` is retried
/// on transport errors and `5xx` because it is idempotent, and every request is repeated
/// on `429`. A token that expires on the way is renewed if the client can
/// ([`Client::with_renewal`]), and the same upload is committed: nothing is uploaded again.
///
/// An existing version is [`Error::VersionExists`], unless [`PublishOptions::retag`] has
/// tags: then they are pointed at it, or the error is [`Error::RetagRefused`]. A dry run
/// sets no tags.
pub async fn publish_with(
    client: &Client,
    package: &Package,
    opts: PublishOptions,
    progress: &mut dyn FnMut(PublishEvent<'_>),
) -> Result<PublishOutcome> {
    let retag = opts
        .retag
        .clone()
        .filter(|retag| !opts.dry_run && !retag.tags.is_empty());
    match (
        publish_version(client, package, opts, progress).await,
        retag,
    ) {
        (Err(Error::VersionExists), Some(retag)) => set_tags(client, package, &retag).await,
        (result, _) => result,
    }
}

async fn publish_version(
    client: &Client,
    package: &Package,
    opts: PublishOptions,
    progress: &mut dyn FnMut(PublishEvent<'_>),
) -> Result<PublishOutcome> {
    let request = init_request(package, opts.tag, opts.append)?;
    let uploader = Uploader::new(client.retry_policy())?;
    let parallel = opts.parallel.unwrap_or(DEFAULT_PARALLEL_UPLOADS).max(1);

    let mut inits = 1;
    let mut stale = 0;
    loop {
        let init = client.publish_init(&request).await?;
        tracing::debug!(
            upload_id = %init.upload_id,
            expires = %init.expires,
            files = init.uploads.len(),
            present = init.present.as_ref().map_or(0, Vec::len),
            "publish initialised"
        );
        let uploads = match_uploads(package, &init)?;
        if opts.dry_run {
            return Ok(PublishOutcome::DryRun { init });
        }
        progress(PublishEvent::Uploading {
            files: uploads.len(),
            bytes: uploads.iter().map(|(file, _)| file.size).sum(),
            present: package.files.len() - uploads.len(),
        });

        let not_after = match init.expires_at() {
            Ok(expires) => Some(SystemTime::from(expires)),
            Err(_) => {
                tracing::warn!(expires = %init.expires, "registry returned an invalid expiry");
                None
            }
        };
        match upload_all(&uploader, &uploads, not_after, parallel, progress).await {
            Ok(()) => {}
            Err(Error::UploadExpired) if inits < MAX_INITS => {
                inits += 1;
                progress(PublishEvent::Restarting {
                    reason: "the upload URLs expired",
                });
                continue;
            }
            Err(err) => return Err(err),
        }

        match commit(client, &init.upload_id).await {
            Ok(response) => return Ok(PublishOutcome::Published { response }),
            Err(Error::Api { code, message, .. })
                if (code == "upload_mismatch" || code == "upload_incomplete")
                    && inits < MAX_INITS =>
            {
                inits += 1;
                progress(PublishEvent::Restarting { reason: &message });
            }
            Err(Error::Api { code, message, .. })
                if code == "upload_stale" && stale < MAX_STALE_RESTARTS =>
            {
                stale += 1;
                progress(PublishEvent::Restarting { reason: &message });
                client.retry_policy().wait(stale).await;
            }
            Err(err) => return Err(err),
        }
    }
}

/// Uploads the files, at most `parallel` at a time. The first error stops the others.
async fn upload_all(
    uploader: &Uploader,
    uploads: &[(&PackageFile, &FileUpload)],
    not_after: Option<SystemTime>,
    parallel: usize,
    progress: &mut dyn FnMut(PublishEvent<'_>),
) -> Result<()> {
    let mut waiting = uploads.iter().enumerate();
    // Dropping the set, on an error, aborts what still runs.
    let mut running = JoinSet::new();
    let mut done = 0;
    loop {
        while running.len() < parallel {
            let Some((index, (file, upload))) = waiting.next() else {
                break;
            };
            tracing::debug!(file = %file.name, size = file.size, "uploading");
            let uploader = uploader.clone();
            let upload = (*upload).clone();
            let (path, size) = (file.path.clone(), file.size);
            running.spawn(async move {
                uploader
                    .upload(&upload.put_url, &upload.headers, &path, size, not_after)
                    .await
                    .map(|()| index)
            });
        }
        let Some(joined) = running.join_next().await else {
            return Ok(());
        };
        let index = joined.map_err(std::io::Error::other)??;
        done += 1;
        progress(PublishEvent::Uploaded {
            file: uploads[index].0,
            done,
            total: uploads.len(),
        });
    }
}

/// Points the tags at the published version; the registry refuses when its root digest is
/// not the one of the local image.
async fn set_tags(client: &Client, package: &Package, retag: &Retag) -> Result<PublishOutcome> {
    let request = SetTagRequest {
        version: package.version.clone(),
        digest: retag.digest.clone(),
    };
    let mut tags = Vec::with_capacity(retag.tags.len());
    for tag in &retag.tags {
        match client.set_tag(&package.name, tag, &request).await {
            Ok(response) => tags.push(response),
            Err(Error::Api { code, message, .. }) if code == "tag_conflict" => {
                return Err(Error::RetagRefused {
                    tag: tag.clone(),
                    message,
                })
            }
            Err(err) => return Err(err),
        }
    }
    Ok(PublishOutcome::Retagged { tags })
}

fn init_request(
    package: &Package,
    tag: Option<String>,
    append: Option<bool>,
) -> Result<PublishInitRequest> {
    if package.files.is_empty() {
        return Err(Error::InvalidInput(
            "a version needs at least one file".into(),
        ));
    }
    let mut seen = BTreeSet::new();
    for file in &package.files {
        if !seen.insert(file.name.as_str()) {
            return Err(Error::InvalidInput(format!(
                "duplicate file name `{}`",
                file.name
            )));
        }
    }
    let request = PublishInitRequest {
        eco: package.eco,
        name: package.name.clone(),
        version: package.version.clone(),
        files: package
            .files
            .iter()
            .map(|file| PublishFile {
                name: file.name.clone(),
                size: file.size,
                sha256: file.sha256.clone(),
                role: file.role.clone(),
                labels: file.labels.clone(),
            })
            .collect(),
        manifest: package.manifest.clone(),
        tag,
        append,
    };
    let size = serde_json::to_vec(&request)?.len();
    if size > MAX_REQUEST_BYTES {
        return Err(Error::InvalidInput(format!(
            "the declaration of this version is {size} bytes; the registry accepts at most \
             {MAX_REQUEST_BYTES}"
        )));
    }
    Ok(request)
}

/// Pairs every file the registry does not have yet with its upload instructions; every
/// declared file must be either in `uploads` or in `present`, and nothing else may be.
fn match_uploads<'a>(
    package: &'a Package,
    init: &'a PublishInitResponse,
) -> Result<Vec<(&'a PackageFile, &'a FileUpload)>> {
    let mismatch = || {
        Error::InvalidInput(
            "the registry returned upload instructions that do not match the declared files".into(),
        )
    };
    let listed = init.present.as_deref().unwrap_or_default();
    let present: BTreeSet<&str> = listed.iter().map(String::as_str).collect();
    let by_name: BTreeMap<&str, &FileUpload> = init
        .uploads
        .iter()
        .map(|upload| (upload.name.as_str(), upload))
        .collect();
    if by_name.len() != init.uploads.len()
        || present.len() != listed.len()
        || by_name.len() + present.len() != package.files.len()
    {
        return Err(mismatch());
    }
    // The counts agree, so a file in both lists leaves another one in neither.
    let mut uploads = Vec::with_capacity(by_name.len());
    for file in &package.files {
        match by_name.get(file.name.as_str()) {
            Some(upload) => uploads.push((file, *upload)),
            None if present.contains(file.name.as_str()) => {}
            None => return Err(mismatch()),
        }
    }
    Ok(uploads)
}

async fn commit(client: &Client, upload_id: &str) -> Result<PublishCommitResponse> {
    let retry = client.retry_policy();
    let mut attempt = 1;
    loop {
        match client.publish_commit(upload_id).await {
            Err(err) if is_retryable(&err) && attempt < retry.attempts => {
                tracing::debug!(attempt, error = %err, "commit failed; retrying");
                retry.wait(attempt).await;
                attempt += 1;
            }
            result => return result,
        }
    }
}
