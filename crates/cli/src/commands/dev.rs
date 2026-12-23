//! `sreg dev-version`, and what the `publish --dev` commands share: the dev build of the
//! commit on `HEAD` and the check that the registry knows dev builds.

use std::path::Path;

use serde::Serialize;
use sreg_core::dev::{DevBuild, DevEnv, DevOptions};
use sreg_core::SystemRunner;

use crate::cli::DevVersionArgs;
use crate::output::Output;

/// `sreg dev-version --json` output.
#[derive(Serialize)]
struct Report<'a> {
    version: &'a str,
    channel: &'a str,
    base: &'a str,
    number: &'a str,
    sha: &'a str,
}

/// Prints the dev build version of `HEAD` of the repository around the current directory.
/// No registry is contacted.
pub fn run(out: &Output, args: &DevVersionArgs) -> anyhow::Result<()> {
    let opts = DevOptions {
        channel: args.channel.clone(),
        dev_base: args.dev_base.clone(),
        build_number: args.build_number.clone(),
        tag_prefix: args.tag_prefix.clone(),
    };
    let build = DevBuild::resolve(
        &SystemRunner,
        Path::new("."),
        &opts,
        &DevEnv::from_process(),
    )?;
    let report = Report {
        version: &build.version,
        channel: &build.channel,
        base: &build.base,
        number: &build.number,
        sha: &build.sha,
    };
    out.emit(&report, || println!("{}", build.version))
}

/// A dev build about to be published.
#[cfg(any(
    feature = "composer",
    feature = "npm",
    feature = "cargo",
    feature = "nuget",
    feature = "generic",
    feature = "swift",
    feature = "maven"
))]
pub struct DevPublish {
    /// The build: its version is the version to package and publish.
    pub build: DevBuild,
    /// The `dev` field of `publish/init`.
    pub init: sreg_core::models::DevInit,
}

/// Fails unless the registry knows dev builds (Worker 0.7.0 or newer).
///
/// An older Worker would not refuse the `dev` field of `init` or a dev `channel` of the
/// generic feed but ignore it, publishing an ordinary prerelease or answering with the
/// latest release. The version endpoint is anonymous, so no token is resolved here: a
/// short-lived OIDC token is still requested only after packaging.
#[cfg(any(
    feature = "composer",
    feature = "npm",
    feature = "cargo",
    feature = "nuget",
    feature = "generic",
    feature = "swift",
    feature = "maven"
))]
pub async fn require_registry_support(global: &crate::cli::GlobalArgs) -> anyhow::Result<()> {
    let registry = crate::context::registry(global)?;
    crate::context::anonymous_client(registry.base)?
        .require_feature(sreg_core::error::WorkerFeature::DevBuilds)
        .await
        .map_err(|err| match err {
            err @ sreg_core::Error::WorkerTooOld { .. } => anyhow::Error::new(err),
            err => anyhow::Error::new(err)
                .context("failed to check whether the registry supports dev builds"),
        })
}

/// Works out the dev build of `HEAD` of the repository around `dir` and checks that the
/// registry accepts dev builds, before anything is packaged.
#[cfg(any(
    feature = "composer",
    feature = "npm",
    feature = "cargo",
    feature = "nuget",
    feature = "generic",
    feature = "swift",
    feature = "maven"
))]
pub async fn prepare(
    global: &crate::cli::GlobalArgs,
    opts: &DevOptions,
    dir: &Path,
) -> anyhow::Result<DevPublish> {
    let env = DevEnv::from_process();
    let build = DevBuild::resolve(&SystemRunner, dir, opts, &env)?;
    require_registry_support(global).await?;
    // On stderr, like the packagers' notes, so that `--json` output stays one document.
    eprintln!(
        "note: dev build {} (channel {}, commit {})",
        build.version, build.channel, build.sha
    );
    let init = build.init(&env);
    Ok(DevPublish { build, init })
}
