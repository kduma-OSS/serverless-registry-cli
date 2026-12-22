//! `sreg oci`: images from OCI layouts and the manual tags of their repositories.

use anyhow::{bail, Context};
use sreg_core::login::{LoginPurpose, PublishScope};
use sreg_core::models::{PackageEntry, SetTagRequest, VersionEntry};
use sreg_core::publish::{PublishOptions, Retag};
use sreg_core::{Client, Ecosystem, Error, PackageOptions, Packager};
use sreg_eco_oci::name::{
    check_syntax, is_digest, untagged_digest, validate_repository, validate_tag, Reference, Target,
};
use sreg_eco_oci::{root_digest, OciPackager};

use crate::cli::{
    GlobalArgs, OciGcArgs, OciPublishArgs, OciTagArgs, OciUntagArgs, OidcArgs, TagHolderArgs,
};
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

pub async fn tag(global: &GlobalArgs, out: &Output, args: &OciTagArgs) -> anyhow::Result<()> {
    let (repo, version) = (&args.repo, &args.version);
    validate_repository(repo)?;
    validate_tag(&args.tag)?;
    check_syntax("version", version)?;
    let known = match &args.digest {
        Some(digest) if is_digest(digest) => Some(digest.clone()),
        Some(digest) => bail!("invalid --digest `{digest}`; expected sha256:<64 hex digits>"),
        // The name of an untagged version is its digest.
        None => untagged_digest(version),
    };

    let (client, digest) = if args.oidc.login {
        // The token of the login cannot list the repository, so look the digest up first.
        let digest = match known {
            Some(digest) => digest,
            None => {
                let package = readable_repository(global, repo).await?.with_context(|| {
                    format!(
                        "cannot look up the digest of {repo} {version}: with --login, pass \
                         --digest <sha256:…>, or set a REGISTRY_TOKEN that may read the repository"
                    )
                })?;
                digest_of(&package, version)?
            }
        };
        let tags = std::slice::from_ref(&args.tag);
        let mut scopes = vec![scope(repo, version)];
        scopes.extend(tag_holders(global, repo, tags, &args.holders).await?);
        scopes.dedup();
        (client(global, &args.oidc, scopes).await?, digest)
    } else {
        let client = client(global, &args.oidc, Vec::new()).await?;
        let digest = match known {
            Some(digest) => digest,
            None => {
                let package = client
                    .package(Ecosystem::Oci, repo)
                    .await
                    .with_context(|| {
                        format!(
                            "cannot look up the digest of {repo} {version}; a token that may only \
                         publish needs --digest <sha256:…>"
                        )
                    })?;
                digest_of(&package, version)?
            }
        };
        (client, digest)
    };

    let request = SetTagRequest {
        version: version.clone(),
        digest,
    };
    let response = client
        .set_tag(repo, &args.tag, &request)
        .await
        .with_context(|| format!("failed to tag {repo} {version} as {}", args.tag))?;
    out.emit(&response, || {
        println!(
            "Tagged {} {} as {} ({}).",
            response.name, response.version, response.tag, response.digest
        );
    })
}

pub async fn untag(global: &GlobalArgs, out: &Output, args: &OciUntagArgs) -> anyhow::Result<()> {
    let repo = &args.repo;
    validate_repository(repo)?;
    validate_tag(&args.tag)?;
    let mut scopes = Vec::new();
    if args.oidc.login {
        let tags = std::slice::from_ref(&args.tag);
        scopes = tag_holders(global, repo, tags, &args.holders).await?;
        if scopes.is_empty() {
            bail!(
                "with --login, the version `{}` points at has to be approved; name it with \
                 --current <VERSION>",
                args.tag
            );
        }
    }
    let client = client(global, &args.oidc, scopes).await?;
    let response = client
        .delete_tag(repo, &args.tag)
        .await
        .with_context(|| format!("failed to remove the tag {} of {repo}", args.tag))?;
    out.emit(&response, || {
        println!("Removed the tag {} of {}.", response.tag, response.name);
    })
}

pub async fn gc(global: &GlobalArgs, out: &Output, args: &OciGcArgs) -> anyhow::Result<()> {
    validate_repository(&args.repo)?;
    let client = context::client_with(global, args.oidc, args.oidc_project.as_deref()).await?;
    let total = client
        .gc(&args.repo, args.dry_run, |sum| {
            if !out.is_json() && sum.cursor.is_some() {
                eprintln!("Scanned {} object(s) so far...", sum.scanned);
            }
        })
        .await
        .with_context(|| format!("failed to scan {}", args.repo))?;
    out.emit(&total, || {
        if total.dry_run {
            println!(
                "Dry run: scanned {} object(s) of {}; {} unreferenced one(s) would be recorded \
                 for collection and {} could be deleted now.",
                total.scanned, total.name, total.candidates, total.deleted
            );
        } else {
            println!(
                "Scanned {} object(s) of {}; recorded {} unreferenced one(s) for collection \
                 and deleted {}.",
                total.scanned, total.name, total.candidates, total.deleted
            );
        }
    })
}

/// The client of a tag change; with `--login`, `scopes` are the versions to approve.
async fn client(
    global: &GlobalArgs,
    oidc: &OidcArgs,
    scopes: Vec<PublishScope>,
) -> anyhow::Result<Client> {
    if oidc.login {
        context::client_with_login(global, &LoginPurpose::Publish { scopes }).await
    } else {
        context::client_with(global, oidc.oidc, oidc.project.as_deref()).await
    }
}

/// The root digest of a version in the registry's view of the repository.
fn digest_of(package: &PackageEntry, version: &str) -> anyhow::Result<String> {
    package
        .versions
        .iter()
        .find(|entry| entry.version == version)
        .and_then(|entry| entry.oci.as_ref())
        .map(|oci| oci.digest.clone())
        .with_context(|| {
            format!(
                "{} has no version {version} this token can see",
                package.name
            )
        })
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
    let holds_one = |entry: &&VersionEntry| {
        let own = entry.oci.as_ref().map(|oci| oci.tags.as_slice());
        own.unwrap_or_default().iter().any(|tag| tags.contains(tag))
    };
    Ok(package
        .versions
        .iter()
        .filter(holds_one)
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
