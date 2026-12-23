//! `sreg oci publish`: an image, and then the artifacts attached to it.

use std::collections::BTreeSet;

use anyhow::{bail, Context};
use serde::Serialize;
use sreg_core::publish::{PublishOptions, Retag};
use sreg_core::{Client, Ecosystem, Error, Package, PackageOptions};
use sreg_eco_oci::name::{untagged_digest, Target};
use sreg_eco_oci::referrer::cosign_subject;
use sreg_eco_oci::{root_digest, OciImage, OciPackager, Referrer};

use crate::cli::{GlobalArgs, OciPublishArgs};
use crate::commands::oci::{readable_repository, tag_holders};
use crate::commands::oci_source;
use crate::commands::publish::{client, publish as publish_package, scope_of, Report};
use crate::output::Output;

pub async fn publish(
    global: &GlobalArgs,
    out: &Output,
    args: &OciPublishArgs,
) -> anyhow::Result<()> {
    let (target, source) = oci_source::open(out, args).await?;
    let options = PackageOptions {
        path: source.layout.clone(),
        version: target.version.clone(),
        ..PackageOptions::default()
    };
    let image = OciPackager::new(&target.repository)
        .tags(target.tags.clone())
        .image(source.image.clone())
        .referrers(!args.no_referrers)
        .package_image(&options)
        .with_context(|| format!("failed to read the image in {}", source.name))?;
    Publisher { global, out, args }.run(&target, image).await
}

struct Publisher<'a> {
    global: &'a GlobalArgs,
    out: &'a Output,
    args: &'a OciPublishArgs,
}

impl Publisher<'_> {
    fn options(&self) -> PublishOptions {
        PublishOptions {
            dry_run: self.args.dry_run,
            parallel: Some(self.args.parallel.into()),
            ..PublishOptions::default()
        }
    }

    async fn run(&self, target: &Target, image: OciImage) -> anyhow::Result<()> {
        let OciImage {
            package,
            subject,
            referrers,
        } = image;
        // The approval for an image covers what is attached to it, and nothing else does.
        let mut scopes = Vec::new();
        if self.args.oidc.login {
            let tags = &target.tags;
            let holders = tag_holders(self.global, &package.name, tags, &self.args.holders).await?;
            if subject.is_none() {
                scopes.push(scope_of(&package));
            } else if holders.is_empty() {
                bail!(
                    "with --login, a version of the image this artifact is attached to has to be \
                     approved; name it with --current <VERSION>"
                );
            }
            for scope in holders {
                if !scopes.contains(&scope) {
                    scopes.push(scope);
                }
            }
        }
        let client = client(self.global, &self.args.oidc, scopes).await?;

        let local = root_digest(&package)?;
        // Another image is published under this version, and was skipped.
        let mut mismatch = false;
        let image = match subject {
            Some(subject) if !self.args.dry_run => {
                let alone = Referrer { package, subject };
                match self.attach(&client, &alone).await? {
                    Attachment::Published(report) | Attachment::Replaced(report) => report,
                    Attachment::Exists => {
                        Report::skipped_image(&alone.package, local.clone(), Some(local))
                    }
                    Attachment::Skipped { stored } => {
                        Report::skipped_image(&alone.package, local, stored)
                    }
                }
            }
            _ => {
                let options = PublishOptions {
                    retag: Some(Retag {
                        digest: local.clone(),
                        tags: target.tags.clone(),
                    }),
                    ..self.options()
                };
                let skip = self.args.skip_existing;
                match publish_package(&client, self.out, &package, options, skip).await? {
                    Report::Skipped(_) => {
                        let stored = self.stored_digest(&client, &package).await;
                        mismatch = stored.as_ref().is_some_and(|stored| *stored != local);
                        Report::skipped_image(&package, local, stored)
                    }
                    report => report,
                }
            }
        };
        if !self.out.is_json() {
            image.print();
        }

        let mut results = Vec::new();
        let mut errors = Vec::new();
        // Nothing can be attached to an artifact that was not published itself.
        let mut missing = BTreeSet::new();
        for referrer in &referrers {
            let mut result = ReferrerReport::new(referrer)?;
            if mismatch {
                // They belong to the local image, which the registry does not have.
                result.status = "skipped";
                result.message = Some("the published image is another one".into());
            } else if self.args.dry_run {
                // The registry accepts a referrer only once its subject is published.
                result.status = "planned";
            } else if missing.contains(&referrer.subject) {
                result.message = Some("the artifact it is attached to was not published".into());
                missing.insert(result.digest.clone());
            } else {
                match self.attach(&client, referrer).await {
                    Ok(attachment) => {
                        result.status = attachment.status();
                        if let Attachment::Skipped { stored } = attachment {
                            result.digest_mismatch = stored.as_ref().map(|_| true);
                            result.stored_digest = stored;
                        }
                    }
                    Err(err) => {
                        result.message = Some(format!("{err:#}"));
                        missing.insert(result.digest.clone());
                        errors.push(err);
                    }
                }
            }
            if !self.out.is_json() {
                result.print();
            }
            results.push(result);
        }
        let failed = results.iter().filter(|r| r.status == "failed").count();
        if self.out.is_json() {
            self.out.json(&ImageReport {
                image,
                referrers: results,
            })?;
        }
        summarise(errors, failed, referrers.len())
    }

    /// Publishes an attached artifact; that the same one is already there is a success.
    async fn attach(&self, client: &Client, referrer: &Referrer) -> anyhow::Result<Attachment> {
        let package = &referrer.package;
        let publish = || publish_package(client, self.out, package, self.options(), false);
        let err = match publish().await {
            Ok(report) => return Ok(Attachment::Published(report)),
            Err(err) => err,
        };
        if !matches!(err.downcast_ref::<Error>(), Some(Error::VersionExists)) {
            return Err(err);
        }
        // Any other name than one of cosign is made of the digest.
        if cosign_subject(&package.version).is_none() {
            return Ok(Attachment::Exists);
        }
        let stored = self.stored_digest(client, package).await;
        if stored.as_deref() == Some(root_digest(package)?.as_str()) {
            return Ok(Attachment::Exists);
        }
        if self.args.replace_signatures {
            self.delete(client, package).await?;
            let report = publish().await.with_context(|| {
                format!(
                    "the published {} was deleted, but the new one could not be published; run \
                     the command again",
                    package.version
                )
            })?;
            return Ok(Attachment::Replaced(report));
        }
        if self.args.skip_existing {
            return Ok(Attachment::Skipped { stored });
        }
        let detail = match stored {
            Some(digest) => format!("it is another artifact ({digest})"),
            None => "whether it is the same artifact is unknown, because the token cannot list \
                     the repository"
                .to_owned(),
        };
        Err(Error::ArtifactExists {
            name: package.name.clone(),
            version: package.version.clone(),
            detail,
        }
        .into())
    }

    /// The root digest of the published version of the same name, if a token at hand can
    /// see it.
    async fn stored_digest(&self, client: &Client, package: &Package) -> Option<String> {
        // The name of an untagged version is its digest.
        if let Some(digest) = untagged_digest(&package.version) {
            return Some(digest);
        }
        let repository = match client.package(Ecosystem::Oci, &package.name).await {
            Ok(repository) => repository,
            // The token of a login cannot list anything; the configured one may.
            Err(_) => readable_repository(self.global, &package.name)
                .await
                .ok()??,
        };
        let versions = repository.versions.into_iter();
        let same = versions
            .filter(|entry| entry.version == package.version)
            .find_map(|entry| entry.oci);
        same.map(|oci| oci.digest)
    }

    async fn delete(&self, client: &Client, package: &Package) -> anyhow::Result<()> {
        let deleted = client
            .delete_version(Ecosystem::Oci, &package.name, &package.version)
            .await;
        match deleted {
            Ok(_) | Err(Error::Api { status: 404, .. }) => Ok(()),
            Err(err) => {
                let forbidden = matches!(err, Error::Api { status: 403, .. });
                let context = if forbidden {
                    format!(
                        "{} is already published and this token may not delete it; \
                         --replace-signatures needs the `delete` role with a grant for the \
                         repository, or `admin`",
                        package.version
                    )
                } else {
                    format!("failed to delete the published {}", package.version)
                };
                Err(anyhow::Error::new(err).context(context))
            }
        }
    }
}

/// What became of an attached artifact.
enum Attachment {
    Published(Report),
    /// It was deleted and published again.
    Replaced(Report),
    /// The same artifact is already published.
    Exists,
    /// `--skip-existing`: another artifact is published under its cosign name, or may be when
    /// the token cannot see its digest.
    Skipped {
        stored: Option<String>,
    },
}

impl Attachment {
    fn status(&self) -> &'static str {
        match self {
            Attachment::Published(_) => "published",
            Attachment::Replaced(_) => "replaced",
            Attachment::Exists => "exists",
            Attachment::Skipped { .. } => "skipped",
        }
    }
}

/// The `--json` output: that of the image, with its referrers if it has any.
#[derive(Serialize)]
struct ImageReport {
    #[serde(flatten)]
    image: Report,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    referrers: Vec<ReferrerReport>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReferrerReport {
    version: String,
    digest: String,
    subject: String,
    /// `published`, `exists`, `replaced`, `skipped`, `failed` or, in a dry run, `planned`.
    status: &'static str,
    /// With `skipped`: the digest of the other artifact published under this name, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    stored_digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    digest_mismatch: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
}

impl ReferrerReport {
    fn new(referrer: &Referrer) -> anyhow::Result<Self> {
        Ok(ReferrerReport {
            version: referrer.package.version.clone(),
            digest: root_digest(&referrer.package)?,
            subject: referrer.subject.clone(),
            status: "failed",
            stored_digest: None,
            digest_mismatch: None,
            message: None,
        })
    }

    fn print(&self) {
        let ReferrerReport {
            version, subject, ..
        } = self;
        match self.status {
            "published" => println!("Attached {version} to {subject}"),
            "replaced" => println!("Replaced {version}, attached to {subject}"),
            "exists" => println!("{version} is already attached to {subject}"),
            "skipped" => match (&self.stored_digest, &self.message) {
                (Some(stored), _) => println!(
                    "{version} is already published with other content ({stored}); skipping it"
                ),
                (None, Some(message)) => println!("{version} is not attached: {message}"),
                (None, None) => println!(
                    "{version} is already published, possibly with other content; skipping it"
                ),
            },
            "planned" => println!("Would then attach {version} to {subject}"),
            _ => eprintln!(
                "Could not attach {version} to {subject}: {}",
                self.message.as_deref().unwrap_or_default()
            ),
        }
    }
}

/// The error of the command when attached artifacts failed. It has the exit code of an
/// existing version only when that is all that went wrong.
fn summarise(errors: Vec<anyhow::Error>, failed: usize, total: usize) -> anyhow::Result<()> {
    if errors.is_empty() {
        return Ok(());
    }
    let context = format!(
        "the image is published, but {failed} of the {total} artifact(s) attached to it failed"
    );
    let exists = |err: &anyhow::Error| {
        matches!(
            err.downcast_ref::<Error>(),
            Some(Error::ArtifactExists { .. })
        )
    };
    let first = errors.iter().position(|err| !exists(err)).unwrap_or(0);
    match errors.into_iter().nth(first) {
        Some(err) => Err(err.context(context)),
        None => Ok(()),
    }
}
