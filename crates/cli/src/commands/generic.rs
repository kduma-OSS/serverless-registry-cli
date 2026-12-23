//! `sreg generic publish` and `sreg generic get`.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{bail, Context};
use sreg_core::download::Downloader;
use sreg_core::login::LoginPurpose;
use sreg_core::publish::PublishOptions;
use sreg_core::{Client, Ecosystem, GenericQuery, PackageOptions, Packager};
use sreg_eco_generic::{
    parse_key_value, parse_spec, validate_label, validate_name, validate_version, GenericFileSpec,
    GenericPackager,
};

use crate::cli::{GenericGetArgs, GenericPublishArgs, GlobalArgs};
use crate::commands::dev;
use crate::commands::publish::publish_package;
use crate::context;
use crate::output::Output;

pub async fn publish(
    global: &GlobalArgs,
    out: &Output,
    args: &GenericPublishArgs,
) -> anyhow::Result<()> {
    if !args.passthrough.is_empty() {
        bail!(
            "generic publish runs no packaging tool and takes no arguments after `--`; \
             list the files before `--`"
        );
    }
    let (version, positional_files) = args.positionals()?;
    let files = match &args.spec {
        Some(spec) => {
            let json = std::fs::read_to_string(spec)
                .with_context(|| format!("failed to read {}", spec.display()))?;
            // Paths in the spec are relative to the current directory, like positional files.
            parse_spec(&json, Path::new("")).with_context(|| format!("in {}", spec.display()))?
        }
        None => {
            let labels = parse_labels(&args.labels)?;
            positional_files
                .into_iter()
                .map(|path| GenericFileSpec {
                    path,
                    labels: labels.iter().cloned().collect(),
                })
                .collect()
        }
    };

    let mut meta = match &args.meta_file {
        Some(path) => {
            let json = std::fs::read_to_string(path)
                .with_context(|| format!("failed to read {}", path.display()))?;
            match serde_json::from_str::<serde_json::Value>(&json)
                .with_context(|| format!("{} is not valid JSON", path.display()))?
            {
                serde_json::Value::Object(map) => map,
                _ => bail!("{} must contain a JSON object", path.display()),
            }
        }
        None => serde_json::Map::new(),
    };
    for entry in &args.meta {
        let (key, value) = parse_key_value(entry)?;
        meta.insert(key, serde_json::Value::String(value));
    }

    let packager = GenericPackager {
        name: args.name.clone(),
        files,
        meta,
    };
    // A dev build takes its version from the commit on HEAD of the current directory's
    // repository; the registry is asked whether it knows dev builds before any file is
    // read.
    let dev = match args.dev.options(None)? {
        Some(opts) => Some(dev::prepare(global, &opts, Path::new(".")).await?),
        None => None,
    };
    let version = match (&dev, version) {
        (Some(dev), _) => dev.build.version.clone(),
        (None, Some(version)) => version.to_owned(),
        (None, None) => bail!("no version given"),
    };
    let package = packager.package(&PackageOptions {
        version: Some(version),
        ..PackageOptions::default()
    })?;

    let options = PublishOptions {
        dry_run: args.dry_run,
        tag: None,
        // A dev build is published once, with all its files: the registry refuses to
        // append to one.
        append: Some(dev.is_none() && !args.no_append),
        dev: dev.map(|dev| dev.init),
    };
    publish_package(
        global,
        out,
        &package,
        options,
        &args.oidc,
        args.skip_existing,
    )
    .await
}

/// The `<version>` argument of `sreg generic get`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Requested<'a> {
    /// `latest`.
    Latest,
    /// An exact semver version.
    Exact(&'a str),
    /// A semver range the registry resolves, e.g. `^1.2`, `>=1 <2` or `1.x`.
    Constraint(&'a str),
}

impl<'a> Requested<'a> {
    fn parse(version: &'a str) -> anyhow::Result<Self> {
        if version == "latest" {
            return Ok(Requested::Latest);
        }
        if semver::Version::parse(version).is_ok() {
            // Rejects build metadata, which published versions never carry.
            validate_version(version)?;
            return Ok(Requested::Exact(version));
        }
        let constraint = version.trim();
        if constraint.is_empty() || constraint.len() > 256 || version.chars().any(char::is_control)
        {
            bail!("invalid version `{version}`: expected a version, a constraint such as ^1.2, or `latest`");
        }
        Ok(Requested::Constraint(constraint))
    }

    /// The `<version>` path segment of the feed request.
    fn segment(self) -> &'a str {
        match self {
            Requested::Exact(version) => version,
            Requested::Latest | Requested::Constraint(_) => "latest",
        }
    }

    /// The `version=` query parameter of the feed request.
    fn constraint(self) -> Option<&'a str> {
        match self {
            Requested::Constraint(constraint) => Some(constraint),
            Requested::Latest | Requested::Exact(_) => None,
        }
    }
}

/// Said about a `404` of the public feed: the package may be private, or the registry may
/// have no public access at all (docs/api.md 13).
const NOT_PUBLIC: &str = "the package or version is not public, or does not exist (pass --token, \
     set REGISTRY_TOKEN, or use --oidc or --login to read private packages)";

/// Whether an error chain holds a `404` from the registry.
fn is_not_found(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<sreg_core::Error>(),
            Some(sreg_core::Error::Api { status: 404, .. })
        )
    })
}

pub async fn get(global: &GlobalArgs, out: &Output, args: &GenericGetArgs) -> anyhow::Result<()> {
    validate_name(&args.name)?;
    let requested = Requested::parse(&args.version)?;
    if matches!(requested, Requested::Exact(_)) && args.prerelease {
        bail!("--prerelease only applies to `latest` and version constraints");
    }
    if let Some(channel) = &args.channel {
        if requested != Requested::Latest {
            bail!(
                "--channel selects the newest dev build of a dev channel and cannot be combined \
                 with the version `{}`; leave the version out, or download an exact dev build \
                 by its version",
                args.version
            );
        }
        sreg_core::dev::validate_channel(channel)?;
    }
    let labels = parse_labels(&args.labels)?;
    let query = GenericQuery {
        labels: &labels,
        prerelease: args.prerelease,
        channel: args.channel.as_deref(),
        constraint: requested.constraint(),
        include_yanked: false,
    };
    if args.channel.is_some() {
        // An older registry would ignore the channel and answer with the latest release.
        dev::require_registry_support(global).await?;
    }

    let client = if args.oidc.login {
        let purpose = LoginPurpose::Pull {
            eco: Some(Ecosystem::Generic),
        };
        context::client_with_login(global, &purpose).await?
    } else {
        context::client_or_public(global, args.oidc.oidc, args.oidc.project.as_deref()).await?
    };
    let result = download(&client, out, args, requested, &query).await;
    match result {
        Err(err) if client.token().is_none() && is_not_found(&err) => Err(err.context(NOT_PUBLIC)),
        other => other,
    }
}

/// The downloads of `sreg generic get` with a client chosen by [`get`].
async fn download(
    client: &Client,
    out: &Output,
    args: &GenericGetArgs,
    requested: Requested<'_>,
    query: &GenericQuery<'_>,
) -> anyhow::Result<()> {
    if args.sole {
        return get_sole(client, out, args, requested, query).await;
    }
    let version = client
        .generic_version(&args.name, requested.segment(), query)
        .await?;

    if out.is_json() {
        return out.json(&version);
    }
    if !matches!(requested, Requested::Exact(_)) {
        // On stderr: stdout lists only the downloaded files.
        match &args.channel {
            Some(channel) => eprintln!(
                "Resolved {} channel {channel} to {}",
                version.name, version.version
            ),
            None => eprintln!(
                "Resolved {} {} to {}",
                version.name, args.version, version.version
            ),
        }
    }
    if version.yanked {
        eprintln!("warning: {} {} is yanked", version.name, version.version);
    }
    if version.files.is_empty() {
        bail!(
            "{} {} has no files matching the requested labels",
            version.name,
            version.version
        );
    }

    std::fs::create_dir_all(&args.out)
        .with_context(|| format!("failed to create {}", args.out.display()))?;
    let downloader = Downloader::new(client)?;
    for file in &version.files {
        let path = downloader
            .download(file, &args.out)
            .await
            .with_context(|| format!("failed to download {}", file.name))?;
        println!("{}", path.display());
    }
    Ok(())
}

/// `sreg generic get --sole`: the registry picks the single file the labels select.
///
/// The redirect of `/-/download` names the version and the file; their size and digest
/// come from the feed entry of that version, so the download is verified like any other.
async fn get_sole(
    client: &Client,
    out: &Output,
    args: &GenericGetArgs,
    requested: Requested<'_>,
    query: &GenericQuery<'_>,
) -> anyhow::Result<()> {
    let url = client.generic_sole_url(&args.name, requested.segment(), query)?;
    let downloader = Downloader::new(client)?;
    let sole = downloader.resolve_sole(url).await?;

    let mut version = client
        .generic_version(
            &args.name,
            &sole.version,
            &GenericQuery {
                labels: query.labels,
                include_yanked: true,
                ..GenericQuery::default()
            },
        )
        .await?;
    let file = version
        .files
        .iter()
        .find(|file| file.name == sole.name)
        .cloned()
        .with_context(|| {
            format!(
                "the registry resolved {} {} but does not list it",
                sole.version, sole.name
            )
        })?;

    if out.is_json() {
        version.files = vec![file];
        return out.json(&version);
    }
    // On stderr: stdout lists only the downloaded file.
    match &args.channel {
        Some(channel) => eprintln!(
            "Resolved {} channel {channel} to {} {}",
            version.name, version.version, file.name
        ),
        None => eprintln!(
            "Resolved {} {} to {} {}",
            version.name, args.version, version.version, file.name
        ),
    }
    if version.yanked {
        eprintln!("warning: {} {} is yanked", version.name, version.version);
    }

    let destination = if is_directory(&args.out) {
        std::fs::create_dir_all(&args.out)
            .with_context(|| format!("failed to create {}", args.out.display()))?;
        args.out.join(&file.name)
    } else {
        if let Some(parent) = args
            .out
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        args.out.clone()
    };
    // Download through the file's registry URL rather than `sole.location`: an expired
    // presigned URL then gets renewed like any other download (docs/api.md 7.4).
    downloader
        .download_to(&file, &destination)
        .await
        .with_context(|| format!("failed to download {}", file.name))?;
    println!("{}", destination.display());
    Ok(())
}

/// Whether `--out` names a directory: an existing one, or a path ending in a separator.
fn is_directory(path: &Path) -> bool {
    path.is_dir()
        || path
            .as_os_str()
            .to_string_lossy()
            .ends_with(['/', std::path::MAIN_SEPARATOR])
}

/// Parses `--label key=value` arguments; a key may appear only once.
fn parse_labels(values: &[String]) -> anyhow::Result<Vec<(String, String)>> {
    let mut labels = BTreeMap::new();
    for value in values {
        let (key, label) = parse_key_value(value)?;
        validate_label(&key, &label)?;
        if labels.insert(key.clone(), label).is_some() {
            bail!("label `{key}` is given more than once");
        }
    }
    Ok(labels.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_that_are_not_exact_are_constraints() {
        assert_eq!(Requested::parse("latest").unwrap(), Requested::Latest);
        assert_eq!(
            Requested::parse("1.2.3-rc.1").unwrap(),
            Requested::Exact("1.2.3-rc.1")
        );
        for constraint in ["^1.2", ">=1 <2", "1.x", "~1.2.3", "1", "v1.2.3"] {
            assert_eq!(
                Requested::parse(constraint).unwrap(),
                Requested::Constraint(constraint),
                "{constraint}"
            );
        }
        assert!(Requested::parse("1.2.3+build").is_err());
        assert!(Requested::parse(" ").is_err());
        assert!(Requested::parse("1.x\n").is_err());
        assert_eq!(Requested::parse("^1.2").unwrap().segment(), "latest");
        assert_eq!(Requested::parse("1.0.0").unwrap().segment(), "1.0.0");
    }

    #[test]
    fn labels_are_parsed_once_per_key() {
        let labels = parse_labels(&["os=linux".into(), "arch=x86_64".into()]).unwrap();
        assert_eq!(
            labels,
            [
                ("arch".to_owned(), "x86_64".to_owned()),
                ("os".to_owned(), "linux".to_owned())
            ]
        );
        assert!(parse_labels(&["os=linux".into(), "os=macos".into()]).is_err());
        assert!(parse_labels(&["os:x=linux".into()]).is_err());
    }
}
