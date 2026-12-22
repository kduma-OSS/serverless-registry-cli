//! `sreg oci`: images from OCI layouts and the manual tags of their repositories.

use anyhow::Context;
use sreg_core::login::PublishScope;
use sreg_core::models::PackageEntry;
use sreg_core::publish::{PublishOptions, Retag};
use sreg_core::{Ecosystem, Error, PackageOptions, Packager};
use sreg_eco_oci::name::{check_syntax, Reference, Target};
use sreg_eco_oci::{root_digest, OciPackager};

use crate::cli::{GlobalArgs, OciPublishArgs, TagHolderArgs};
use crate::commands::publish::publish_scoped;
use crate::context;
use crate::output::Output;

pub async fn publish(
    global: &GlobalArgs,
    out: &Output,
    args: &OciPublishArgs,
) -> anyhow::Result<()> {
    let reference = Reference::parse(&args.target)?;
    let target = Target::resolve(&reference, args.version.as_deref(), &args.tags)?;
    let package = OciPackager::new(&target.repository)
        .tags(target.tags.clone())
        .image(args.image.clone())
        .package(&PackageOptions {
            path: args.source.clone(),
            version: target.version.clone(),
            ..PackageOptions::default()
        })
        .with_context(|| format!("failed to read the image in {}", args.source.display()))?;

    let holders = if args.oidc.login {
        tag_holders(global, &target.repository, &target.tags, &args.holders).await?
    } else {
        Vec::new()
    };
    let options = PublishOptions {
        dry_run: args.dry_run,
        parallel: Some(args.parallel.into()),
        retag: Some(Retag {
            digest: root_digest(&package)?,
            tags: target.tags,
        }),
        ..PublishOptions::default()
    };
    publish_scoped(
        global,
        out,
        &package,
        options,
        &args.oidc,
        args.skip_existing,
        &holders,
    )
    .await
}

fn scope(repository: &str, version: &str) -> PublishScope {
    PublishScope {
        eco: Ecosystem::Oci,
        package: repository.to_owned(),
        version: version.to_owned(),
    }
}

/// The versions `tags` point at now, which a login has to approve besides the new target:
/// those named with `--current`, or else those the configured token can see. The token of
/// the login itself cannot list the repository, and it exists only after the approval.
async fn tag_holders(
    global: &GlobalArgs,
    repository: &str,
    tags: &[String],
    args: &TagHolderArgs,
) -> anyhow::Result<Vec<PublishScope>> {
    if !args.current.is_empty() {
        return args
            .current
            .iter()
            .map(|version| {
                check_syntax("version", version)?;
                Ok(scope(repository, version))
            })
            .collect();
    }
    if tags.is_empty() {
        return Ok(Vec::new());
    }
    let Some(package) = readable_repository(global, repository).await? else {
        eprintln!(
            "note: a tag that already points at another version needs the approval of that \
             version too; name it with --current <VERSION>"
        );
        return Ok(Vec::new());
    };
    Ok(package
        .versions
        .iter()
        .filter(|entry| {
            entry
                .oci
                .as_ref()
                .is_some_and(|oci| oci.tags.iter().any(|tag| tags.contains(tag)))
        })
        .map(|entry| scope(repository, &entry.version))
        .collect())
}

/// The repository as the configured token sees it; `None` without a token, or when the
/// token does not show the repository.
async fn readable_repository(
    global: &GlobalArgs,
    repository: &str,
) -> anyhow::Result<Option<PackageEntry>> {
    let registry = context::registry(global)?;
    if !context::has_token(global, &registry) {
        return Ok(None);
    }
    let client = context::client(global).await?;
    match client.package(Ecosystem::Oci, repository).await {
        Ok(package) => Ok(Some(package)),
        // An expired token, one without a role that lists packages, or no such repository.
        Err(Error::Api {
            status: 401 | 403 | 404,
            ..
        }) => Ok(None),
        Err(err) => Err(err.into()),
    }
}
