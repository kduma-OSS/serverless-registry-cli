//! The `sreg` command tree.

use std::path::PathBuf;

use clap::{ArgAction, Args, Parser, Subcommand, ValueEnum};
use sreg_core::Ecosystem;

/// Publish packages to Serverless Registry and configure package managers for it.
#[derive(Parser)]
#[command(name = "sreg", version, about, long_about = None)]
pub struct Cli {
    #[command(flatten)]
    pub global: GlobalArgs,

    #[command(subcommand)]
    pub command: Command,
}

/// Options accepted by every command.
#[derive(Args)]
#[command(next_help_heading = "Global options")]
pub struct GlobalArgs {
    /// Base URL of the registry, e.g. https://packages.example.com; it may carry the
    /// token as https://<login>:<password>@packages.example.com (percent-encoded)
    // Parsed later by `RegistryUrl::parse`, so that errors never echo the credentials.
    #[arg(
        long,
        env = "REGISTRY_URL",
        hide_env_values = true,
        value_name = "URL",
        global = true
    )]
    pub registry: Option<String>,

    /// Registry token ([<source>.]<project>:[<type>.]<secret>)
    #[arg(
        long,
        env = "REGISTRY_TOKEN",
        hide_env_values = true,
        value_name = "TOKEN",
        global = true
    )]
    pub token: Option<String>,

    /// Print machine-readable JSON output only
    #[arg(long, global = true)]
    pub json: bool,

    /// With --login: print the approval page instead of opening it in a browser
    // The variable takes the usual spellings (`1`, `true`, `yes`; `0`, `false` turn it off).
    #[arg(
        long,
        env = "SREG_NO_BROWSER",
        global = true,
        action = ArgAction::SetTrue,
        value_parser = clap::builder::FalseyValueParser::new()
    )]
    pub no_browser: bool,

    /// Increase log verbosity (-v for debug, -vv for trace); logs go to stderr
    #[arg(short, long, action = ArgAction::Count, global = true)]
    pub verbose: u8,
}

#[derive(Subcommand)]
pub enum Command {
    /// Package and publish Composer packages
    #[cfg(feature = "composer")]
    Composer {
        #[command(subcommand)]
        command: ComposerCommand,
    },

    /// Package and publish npm packages
    #[cfg(feature = "npm")]
    Npm {
        #[command(subcommand)]
        command: NpmCommand,
    },

    /// Package and publish cargo crates
    #[cfg(feature = "cargo")]
    Cargo {
        #[command(subcommand)]
        command: CargoCommand,
    },

    /// Package and publish NuGet packages
    #[cfg(feature = "nuget")]
    Nuget {
        #[command(subcommand)]
        command: NugetCommand,
    },

    /// Publish and download generic files
    #[cfg(feature = "generic")]
    Generic {
        #[command(subcommand)]
        command: GenericCommand,
    },

    /// Package and publish Swift packages
    #[cfg(feature = "swift")]
    Swift {
        #[command(subcommand)]
        command: SwiftCommand,
    },

    /// Publish Maven artifacts
    #[cfg(feature = "maven")]
    Maven {
        #[command(subcommand)]
        command: MavenCommand,
    },

    /// Show the identity and grants of the current token
    Whoami,

    /// Yank a version so it is no longer offered for new installs (admin or yank role)
    Yank(VersionArgs),

    /// Undo a yank so the version is offered for new installs again (admin or yank role)
    Unyank(VersionArgs),

    /// Delete a version, or with --all a whole package, from the registry (admin or delete role)
    Delete(DeleteArgs),

    /// Write registry credentials for a package manager or print them for export
    Auth(AuthArgs),

    /// Sign in through the browser and print a short-lived token to export
    Login(LoginArgs),

    /// Print the version `publish --dev` would publish for the commit on HEAD
    DevVersion(DevVersionArgs),

    /// Show the version of sreg and, with --registry, of the registry
    Version,
}

impl Command {
    /// The full name of the command, e.g. `composer publish`.
    pub fn name(&self) -> &'static str {
        match self {
            #[cfg(feature = "composer")]
            Command::Composer {
                command: ComposerCommand::Publish(_),
            } => "composer publish",
            #[cfg(feature = "npm")]
            Command::Npm {
                command: NpmCommand::Publish(_),
            } => "npm publish",
            #[cfg(feature = "cargo")]
            Command::Cargo {
                command: CargoCommand::Publish(_),
            } => "cargo publish",
            #[cfg(feature = "nuget")]
            Command::Nuget {
                command: NugetCommand::Publish(_),
            } => "nuget publish",
            #[cfg(feature = "generic")]
            Command::Generic {
                command: GenericCommand::Publish(_),
            } => "generic publish",
            #[cfg(feature = "generic")]
            Command::Generic {
                command: GenericCommand::Get(_),
            } => "generic get",
            #[cfg(feature = "swift")]
            Command::Swift {
                command: SwiftCommand::Publish(_),
            } => "swift publish",
            #[cfg(feature = "maven")]
            Command::Maven {
                command: MavenCommand::Publish(_),
            } => "maven publish",
            Command::Whoami => "whoami",
            Command::Yank(_) => "yank",
            Command::Unyank(_) => "unyank",
            Command::Delete(_) => "delete",
            Command::Auth(_) => "auth",
            Command::Login(_) => "login",
            Command::DevVersion(_) => "dev-version",
            Command::Version => "version",
        }
    }

    /// Whether the command asks the registry to unyank: `sreg unyank` or `sreg login --unyank`.
    pub fn uses_unyank(&self) -> bool {
        match self {
            Command::Unyank(_) => true,
            Command::Login(args) => !args.unyank.is_empty(),
            _ => false,
        }
    }
}

/// Authentication through GitHub Actions OIDC instead of REGISTRY_TOKEN.
#[derive(Args)]
pub struct OidcArgs {
    /// Authenticate with a GitHub Actions OIDC token instead of REGISTRY_TOKEN
    #[arg(long)]
    pub oidc: bool,

    /// Project the OIDC token is issued for (requires --oidc; by default the registry
    /// finds the project from the repository the token was issued to)
    #[arg(long = "oidc-project", value_name = "PROJECT", requires = "oidc")]
    pub project: Option<String>,

    /// Sign in through the browser and approve this operation, instead of REGISTRY_TOKEN
    #[arg(long, conflicts_with = "oidc")]
    pub login: bool,
}

/// The dev build flags of the `publish` commands: publish a build of the commit on HEAD
/// under a version sreg computes, `<base>-alpha.0.<channel>.<number>.g<sha>`.
#[cfg(any(
    feature = "composer",
    feature = "npm",
    feature = "cargo",
    feature = "nuget",
    feature = "generic",
    feature = "swift",
    feature = "maven"
))]
#[derive(Args)]
pub struct DevArgs {
    /// Publish a dev build of the commit on HEAD: the version is computed as
    /// <base>-alpha.0.<channel>.<number>.g<sha> (print it with `sreg dev-version`);
    /// needs a registry with Worker 0.7.0 or newer
    #[arg(long, help_heading = "Dev builds")]
    pub dev: bool,

    /// Dev channel of the build; implies --dev (default: from GITHUB_REF or the current
    /// branch: the branch name, `pr-<N>` for a pull request, `b-<slug>-<hash>` for a
    /// branch name that is not a channel name)
    #[arg(long, help_heading = "Dev builds", value_name = "CHANNEL")]
    pub channel: Option<String>,

    /// Base version of the dev build, MAJOR.MINOR.PATCH (default: 0.0.0 for a pull
    /// request, otherwise the next patch after the highest release tag reachable from
    /// HEAD, or 0.0.1 without one); needed in a shallow clone
    #[arg(long, help_heading = "Dev builds", value_name = "X.Y.Z")]
    pub dev_base: Option<String>,

    /// Build number of the dev build: decimal, at most 15 digits (default: the commit
    /// time of HEAD in UTC as YYYYMMDDHHMMSS)
    #[arg(long, help_heading = "Dev builds", value_name = "N")]
    pub build_number: Option<String>,
}

#[cfg(any(
    feature = "composer",
    feature = "npm",
    feature = "cargo",
    feature = "nuget",
    feature = "generic",
    feature = "swift",
    feature = "maven"
))]
impl DevArgs {
    /// Whether a dev build is being published: `--dev`, or `--channel`, which implies it.
    pub fn enabled(&self) -> bool {
        self.dev || self.channel.is_some()
    }

    /// The options of the dev build, with the tag prefix of the command; `None` when no
    /// dev build is being published.
    pub fn options(
        &self,
        tag_prefix: Option<&str>,
    ) -> anyhow::Result<Option<sreg_core::dev::DevOptions>> {
        if !self.enabled() {
            if self.dev_base.is_some() || self.build_number.is_some() {
                anyhow::bail!(
                    "--dev-base and --build-number describe a dev build; add --dev (or --channel)"
                );
            }
            return Ok(None);
        }
        Ok(Some(sreg_core::dev::DevOptions {
            channel: self.channel.clone(),
            dev_base: self.dev_base.clone(),
            build_number: self.build_number.clone(),
            tag_prefix: tag_prefix.map(str::to_owned),
        }))
    }
}

/// Prints the version of the dev build of the commit on HEAD, exactly as `publish --dev`
/// with the same flags computes it; it contacts no registry. Builds that need the version
/// before they run (Maven, archives published with --archive) take it from here.
#[derive(Args)]
pub struct DevVersionArgs {
    /// Dev channel of the build (default: from GITHUB_REF or the current branch: the
    /// branch name, `pr-<N>` for a pull request, `b-<slug>-<hash>` for a branch name that
    /// is not a channel name)
    #[arg(long, value_name = "CHANNEL")]
    pub channel: Option<String>,

    /// Base version of the dev build, MAJOR.MINOR.PATCH (default: 0.0.0 for a pull
    /// request, otherwise the next patch after the highest release tag reachable from
    /// HEAD, or 0.0.1 without one); needed in a shallow clone
    #[arg(long, value_name = "X.Y.Z")]
    pub dev_base: Option<String>,

    /// Build number of the dev build: decimal, at most 15 digits (default: the commit
    /// time of HEAD in UTC as YYYYMMDDHHMMSS)
    #[arg(long, value_name = "N")]
    pub build_number: Option<String>,

    /// Release tags are <PREFIX><semver> instead of v<semver>, e.g. `foo/v` for
    /// foo/v1.2.3; the base follows the highest one reachable from HEAD
    #[arg(long, value_name = "PREFIX")]
    pub tag_prefix: Option<String>,
}

/// Options shared by the `publish` commands of composer, npm, cargo, nuget, swift and
/// maven.
#[cfg(any(
    feature = "composer",
    feature = "npm",
    feature = "cargo",
    feature = "nuget",
    feature = "swift",
    feature = "maven"
))]
#[derive(Args)]
pub struct PublishArgs {
    /// Version to publish (composer and swift: instead of the release tag on HEAD, e.g.
    /// v1.2.3 -> 1.2.3; npm, cargo and nuget: written into the manifest before packaging;
    /// maven: selects the version directory). With --archive it only has to agree with
    /// the archive (composer: it is the version when composer.json declares none)
    #[arg(
        long = "version",
        id = "package_version",
        value_name = "VERSION",
        conflicts_with_all = ["dev", "channel", "dev_base", "build_number"]
    )]
    pub version: Option<String>,

    /// Take the version from the tag on HEAD that starts with this prefix, e.g. `foo/v`
    /// for foo/v1.2.3 (default without --version: tags of the form v<semver>). With
    /// --dev: the prefix of the release tags the base of the dev build follows
    #[arg(long, value_name = "PREFIX", conflicts_with = "package_version")]
    pub tag_prefix: Option<String>,

    #[command(flatten)]
    pub dev: DevArgs,

    /// Stop after the registry has accepted the upload declaration (`init`)
    #[arg(long)]
    pub dry_run: bool,

    /// Exit with 0 instead of 2 when the version is already published (409)
    #[arg(long)]
    pub skip_existing: bool,

    #[command(flatten)]
    pub oidc: OidcArgs,
}

#[cfg(feature = "composer")]
#[derive(Subcommand)]
pub enum ComposerCommand {
    /// Archive the project and publish it
    Publish(ComposerPublishArgs),
}

#[cfg(feature = "composer")]
#[derive(Args)]
pub struct ComposerPublishArgs {
    /// Directory of the package to publish
    #[arg(long, value_name = "DIR", default_value = ".")]
    pub path: PathBuf,

    /// Publish this zip, built earlier, byte for byte instead of archiving a directory;
    /// the package and its dependencies are read from the composer.json inside it
    #[arg(
        long,
        value_name = "FILE",
        conflicts_with_all = ["path", "tag_prefix", "passthrough"]
    )]
    pub archive: Option<PathBuf>,

    #[command(flatten)]
    pub publish: PublishArgs,

    /// Composer packaging runs no external tool; arguments after `--` are rejected
    #[arg(last = true, hide = true, value_name = "ARGS")]
    pub passthrough: Vec<std::ffi::OsString>,
}

#[cfg(feature = "npm")]
#[derive(Subcommand)]
pub enum NpmCommand {
    /// Pack the project with `npm pack` and publish it
    Publish(NpmPublishArgs),
}

#[cfg(feature = "npm")]
#[derive(Args)]
pub struct NpmPublishArgs {
    #[command(flatten)]
    pub publish: PublishArgs,

    /// Distribution tag (defaults to `latest`, or `next` for prereleases); not with
    /// --dev: the registry tags a dev build `dev-<channel>` itself
    #[arg(
        long,
        value_name = "TAG",
        conflicts_with_all = ["dev", "channel", "dev_base", "build_number"]
    )]
    pub tag: Option<String>,

    /// Publish this tarball, built earlier, byte for byte instead of running `npm pack`;
    /// the package and its dependencies are read from the package.json inside it
    #[arg(
        long,
        value_name = "FILE",
        conflicts_with_all = ["tag_prefix", "workspace", "npm_args"]
    )]
    pub archive: Option<PathBuf>,

    /// Publish this workspace (a name or a path) of the project in the current
    /// directory: `npm pack -w <WORKSPACE>`
    #[arg(long, value_name = "WORKSPACE")]
    pub workspace: Option<String>,

    /// Extra arguments passed verbatim to `npm pack`
    #[arg(last = true, value_name = "NPM_ARGS")]
    pub npm_args: Vec<std::ffi::OsString>,
}

#[cfg(feature = "cargo")]
#[derive(Subcommand)]
pub enum CargoCommand {
    /// Package the crate with `cargo package` and publish it
    Publish(CargoPublishArgs),
}

#[cfg(feature = "cargo")]
#[derive(Args)]
pub struct CargoPublishArgs {
    #[command(flatten)]
    pub publish: PublishArgs,

    /// Publish this member of the workspace around the current directory:
    /// `cargo package -p <CRATE>` (default: the crate of the current directory, or the
    /// only crate of the workspace)
    #[arg(long, value_name = "CRATE")]
    pub package: Option<String>,

    /// Publish this .crate, built earlier, byte for byte instead of running
    /// `cargo package`; the crate and its dependencies are read from the Cargo.toml
    /// inside it
    #[arg(
        long,
        value_name = "FILE",
        conflicts_with_all = ["tag_prefix", "package", "cargo_args"]
    )]
    pub archive: Option<PathBuf>,

    /// With --archive: index URL of the retired registry the crate was built for, e.g.
    /// sparse+https://old.example.com/cargo/index/. Its dependencies are described as
    /// dependencies of this registry; the archive is not changed
    #[arg(long, value_name = "INDEX_URL", requires = "archive")]
    pub source_registry_index: Option<String>,

    /// Extra arguments passed verbatim to `cargo package`
    #[arg(last = true, value_name = "CARGO_ARGS")]
    pub cargo_args: Vec<std::ffi::OsString>,
}

#[cfg(feature = "nuget")]
#[derive(Subcommand)]
pub enum NugetCommand {
    /// Pack the project with `dotnet pack` and publish it
    Publish(NugetPublishArgs),
}

#[cfg(feature = "nuget")]
#[derive(Args)]
pub struct NugetPublishArgs {
    #[command(flatten)]
    pub publish: PublishArgs,

    /// Project file to pack: `dotnet pack <PROJECT>` (default: the single .csproj in
    /// the current directory; solutions are refused)
    #[arg(long = "project", id = "nuget_project", value_name = "PROJECT")]
    pub project: Option<PathBuf>,

    /// Do not publish the .snupkg symbols package that `dotnet pack` produced
    #[arg(long)]
    pub no_symbols: bool,

    /// Publish this .nupkg, built earlier, byte for byte instead of running
    /// `dotnet pack`; the package and its dependencies are read from the .nuspec inside
    /// it (it is uploaded as <id>.<version>.nupkg in lower case, as the registry
    /// requires; the file itself is not renamed)
    #[arg(
        long,
        value_name = "FILE",
        conflicts_with_all = ["tag_prefix", "nuget_project", "no_symbols", "dotnet_args"]
    )]
    pub archive: Option<PathBuf>,

    /// Extra arguments passed verbatim to `dotnet pack`
    #[arg(last = true, value_name = "DOTNET_ARGS")]
    pub dotnet_args: Vec<std::ffi::OsString>,
}

#[cfg(feature = "swift")]
#[derive(Subcommand)]
pub enum SwiftCommand {
    /// Archive the Swift package and publish it
    Publish(SwiftPublishArgs),
}

#[cfg(feature = "swift")]
#[derive(Args)]
pub struct SwiftPublishArgs {
    /// Directory of the package to publish (with Package.swift)
    #[arg(long, value_name = "DIR", default_value = ".")]
    pub path: PathBuf,

    /// Registry scope to publish under: the package is <SCOPE>.<name in Package.swift>
    #[arg(long, value_name = "SCOPE")]
    pub scope: String,

    /// Source repository URL recorded with the version (default: the URL of the
    /// `origin` git remote, when there is one)
    #[arg(long, value_name = "URL")]
    pub repository_url: Option<String>,

    #[command(flatten)]
    pub publish: PublishArgs,

    /// Extra arguments passed verbatim to `swift package archive-source`
    #[arg(last = true, value_name = "SWIFT_ARGS")]
    pub swift_args: Vec<std::ffi::OsString>,
}

#[cfg(feature = "maven")]
#[derive(Subcommand)]
pub enum MavenCommand {
    /// Publish the artifacts of a Maven build
    Publish(MavenPublishArgs),
}

#[cfg(feature = "maven")]
#[derive(Args)]
pub struct MavenPublishArgs {
    /// Local Maven repository the build deployed to (`mvn deploy
    /// -DaltDeploymentRepository=local::file:./out`, or a Gradle maven-publish
    /// repository with a file:// URL)
    #[arg(long, value_name = "DIR")]
    pub from_dir: PathBuf,

    /// Artifact to publish when the repository holds several: <groupId>:<artifactId>
    #[arg(long, value_name = "GROUP:ARTIFACT")]
    pub coords: Option<String>,

    #[command(flatten)]
    pub publish: PublishArgs,

    /// Maven publishing runs no external tool; arguments after `--` are rejected
    #[arg(last = true, hide = true, value_name = "ARGS")]
    pub passthrough: Vec<std::ffi::OsString>,
}

#[cfg(feature = "generic")]
#[derive(Subcommand)]
pub enum GenericCommand {
    /// Publish files as one version of a generic package
    Publish(GenericPublishArgs),

    /// Download the files of a generic package version
    Get(GenericGetArgs),
}

#[cfg(feature = "generic")]
#[derive(Args)]
pub struct GenericPublishArgs {
    /// Package name: [<group>/]<name>, lower case
    pub name: String,

    /// Version to publish (semver, e.g. 1.2.0 or 1.3.0-rc.1). Leave it out with --dev,
    /// which computes the version: every argument after the name is then a file
    // With --dev clap still fills this slot with the first file; `positionals` puts it
    // back in front of `files`.
    #[arg(
        id = "package_version",
        value_name = "VERSION",
        required_unless_present_any = ["dev", "channel"]
    )]
    pub version: Option<String>,

    /// Files to publish; each one is published under its file name
    #[arg(
        value_name = "FILE",
        required_unless_present_any = ["spec", "dev", "channel"],
        conflicts_with = "spec"
    )]
    pub files: Vec<PathBuf>,

    /// Label applied to every file, e.g. os=linux (repeatable)
    #[arg(long = "label", value_name = "KEY=VALUE", conflicts_with = "spec")]
    pub labels: Vec<String>,

    /// Metadata entry of the version, as a string (repeatable)
    #[arg(long = "meta", value_name = "KEY=VALUE")]
    pub meta: Vec<String>,

    /// JSON object with the metadata of the version; --meta entries override its keys
    #[arg(long, value_name = "FILE")]
    pub meta_file: Option<PathBuf>,

    /// JSON file listing the files with their own labels:
    /// [{"path": "...", "labels": {"os": "linux"}}, ...]
    #[arg(long, value_name = "FILE")]
    pub spec: Option<PathBuf>,

    /// Require a new version instead of adding the files to an already published one
    /// (by default files are appended within the registry's append window)
    #[arg(long)]
    pub no_append: bool,

    /// Stop after the registry has accepted the upload declaration (`init`)
    #[arg(long)]
    pub dry_run: bool,

    /// Exit with 0 instead of 2 when the version is already published (409)
    #[arg(long)]
    pub skip_existing: bool,

    /// Generic publishing runs no external tool; arguments after `--` are rejected
    #[arg(last = true, hide = true, value_name = "ARGS")]
    pub passthrough: Vec<std::ffi::OsString>,

    #[command(flatten)]
    pub oidc: OidcArgs,

    #[command(flatten)]
    pub dev: DevArgs,
}

#[cfg(feature = "generic")]
impl GenericPublishArgs {
    /// The version and the files given as positional arguments.
    ///
    /// Without `--dev` they are `<VERSION> [FILE]...`. With `--dev` (or `--channel`)
    /// there is no version argument, so every positional argument is a file, also the
    /// one clap parsed into the version slot; the version is `None`. A version given
    /// out of habit is refused instead of being looked up as a file.
    pub fn positionals(&self) -> anyhow::Result<(Option<&str>, Vec<PathBuf>)> {
        if !self.dev.enabled() {
            return Ok((self.version.as_deref(), self.files.clone()));
        }
        let mut files = Vec::with_capacity(self.files.len() + 1);
        if let Some(first) = &self.version {
            let path = PathBuf::from(first);
            if semver::Version::parse(first).is_ok() && !path.exists() {
                anyhow::bail!(
                    "--dev computes the version, but the version {first} was given as well; \
                     leave it out: sreg generic publish {} --dev <FILE>...",
                    self.name
                );
            }
            files.push(path);
        }
        files.extend(self.files.iter().cloned());
        if self.spec.is_some() {
            if !files.is_empty() {
                anyhow::bail!("files are listed either as arguments or in --spec, not both");
            }
        } else if files.is_empty() {
            anyhow::bail!("no files to publish: list them as arguments or pass --spec");
        }
        Ok((None, files))
    }
}

/// Downloads the files of a generic package version. Without a token (no --token, an unset or
/// empty REGISTRY_TOKEN, no --oidc or --login) it reads the registry's public feed.
#[cfg(feature = "generic")]
#[derive(Args)]
pub struct GenericGetArgs {
    /// Package name: [<group>/]<name>
    pub name: String,

    /// Version to download: an exact version, a constraint resolved by the registry
    /// (e.g. ^1.2, ">=1 <2", 1.x) or `latest`
    #[arg(
        id = "package_version",
        value_name = "VERSION",
        default_value = "latest"
    )]
    pub version: String,

    /// Only files with this label, e.g. os=linux (repeatable; all must match)
    #[arg(long = "label", value_name = "KEY=VALUE")]
    pub labels: Vec<String>,

    /// Directory to write the files to; with --sole also the path of the file (an
    /// existing directory or a path ending in / stays a directory)
    #[arg(long, value_name = "PATH", default_value = ".")]
    pub out: PathBuf,

    /// With `latest` or a constraint: consider prerelease versions too
    #[arg(long)]
    pub prerelease: bool,

    /// Download the newest dev build of this dev channel (e.g. main, pr-123) instead of
    /// the latest release; only with `latest`. Needs a registry with Worker 0.7.0 or newer
    #[arg(long, value_name = "CHANNEL", conflicts_with = "prerelease")]
    pub channel: Option<String>,

    /// Fail unless the label filter selects exactly one file, and download that file
    #[arg(long)]
    pub sole: bool,

    #[command(flatten)]
    pub oidc: OidcArgs,
}

#[derive(Args)]
pub struct VersionArgs {
    /// Ecosystem of the package
    #[arg(value_enum)]
    pub eco: PackageEcosystemArg,

    /// Package name
    pub name: String,

    /// Version
    pub version: String,

    #[command(flatten)]
    pub oidc: OidcArgs,
}

#[derive(Args)]
pub struct DeleteArgs {
    /// Ecosystem of the package
    #[arg(value_enum)]
    pub eco: PackageEcosystemArg,

    /// Package name
    pub name: String,

    /// Version to delete
    #[arg(required_unless_present = "all", conflicts_with = "all")]
    pub version: Option<String>,

    /// Delete the whole package with every version
    #[arg(long)]
    pub all: bool,

    /// Do not ask for confirmation
    #[arg(long, short = 'y')]
    pub yes: bool,

    #[command(flatten)]
    pub oidc: OidcArgs,
}

#[derive(Args)]
pub struct AuthArgs {
    /// Package manager to configure
    #[arg(value_enum)]
    pub eco: EcosystemArg,

    /// Build the token from a GitHub Actions OIDC token instead of REGISTRY_TOKEN
    #[arg(long)]
    pub oidc: bool,

    /// Project the OIDC token is issued for (by default the registry finds the project
    /// from the repository the token was issued to)
    #[arg(long, value_name = "PROJECT", requires = "oidc")]
    pub project: Option<String>,

    /// Sign in through the browser and get a short-lived pull token, instead of
    /// REGISTRY_TOKEN
    #[arg(long, conflicts_with = "oidc")]
    pub login: bool,

    /// Write the credentials to this file (auth.json, .npmrc, credentials.toml,
    /// nuget.config, .netrc or settings.xml) instead of printing them; an existing file
    /// is updated in place
    #[arg(long, value_name = "FILE")]
    pub write: Option<PathBuf>,

    /// Name of the registry in cargo's configuration, of the NuGet source and the id of
    /// the Maven server (cargo, nuget and maven)
    #[arg(long, value_name = "NAME", default_value = "sreg")]
    pub registry_name: String,
}

#[derive(Args)]
pub struct LoginArgs {
    /// Ask for a publish token for this package version (repeatable), written
    /// <ecosystem>:<package>@<version>, e.g. composer:acme/sdk@1.4.0 or npm:@acme/sdk@2.0.0;
    /// without it the token is for downloading
    #[arg(long = "publish", value_name = "ECO:PACKAGE@VERSION")]
    pub publish: Vec<String>,

    /// Ask for an admin token that may yank this package version (repeatable), written
    /// <ecosystem>:<package>@<version>; cannot be combined with --publish, --unyank,
    /// --delete or --delete-package
    #[arg(
        long = "yank",
        value_name = "ECO:PACKAGE@VERSION",
        conflicts_with_all = ["publish", "unyank", "delete", "delete_package"]
    )]
    pub yank: Vec<String>,

    /// Ask for an admin token that may unyank this package version (repeatable), written
    /// <ecosystem>:<package>@<version>; cannot be combined with --publish, --yank, --delete
    /// or --delete-package
    #[arg(
        long = "unyank",
        value_name = "ECO:PACKAGE@VERSION",
        conflicts_with_all = ["publish", "yank", "delete", "delete_package"]
    )]
    pub unyank: Vec<String>,

    /// Ask for an admin token that may delete this package version (repeatable), written
    /// <ecosystem>:<package>@<version>; cannot be combined with --publish, --yank or --unyank
    #[arg(
        long = "delete",
        value_name = "ECO:PACKAGE@VERSION",
        conflicts_with_all = ["publish", "yank", "unyank"]
    )]
    pub delete: Vec<String>,

    /// Ask for an admin token that may delete this whole package with every version
    /// (repeatable), written <ecosystem>:<package>; cannot be combined with --publish,
    /// --yank or --unyank
    #[arg(
        long = "delete-package",
        value_name = "ECO:PACKAGE",
        conflicts_with_all = ["publish", "yank", "unyank"]
    )]
    pub delete_package: Vec<String>,
}

/// Ecosystem selector for positional arguments.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum EcosystemArg {
    Composer,
    Npm,
    Cargo,
    Nuget,
    Swift,
    Maven,
}

impl From<EcosystemArg> for Ecosystem {
    fn from(eco: EcosystemArg) -> Self {
        match eco {
            EcosystemArg::Composer => Ecosystem::Composer,
            EcosystemArg::Npm => Ecosystem::Npm,
            EcosystemArg::Cargo => Ecosystem::Cargo,
            EcosystemArg::Nuget => Ecosystem::Nuget,
            EcosystemArg::Swift => Ecosystem::Swift,
            EcosystemArg::Maven => Ecosystem::Maven,
        }
    }
}

/// Ecosystem selector for the administrative commands; unlike [`EcosystemArg`] it includes
/// generic files, which have versions to yank and delete but no package manager to configure.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum PackageEcosystemArg {
    Composer,
    Npm,
    Cargo,
    Nuget,
    Generic,
    Swift,
    Maven,
}

impl From<PackageEcosystemArg> for Ecosystem {
    fn from(eco: PackageEcosystemArg) -> Self {
        match eco {
            PackageEcosystemArg::Composer => Ecosystem::Composer,
            PackageEcosystemArg::Npm => Ecosystem::Npm,
            PackageEcosystemArg::Cargo => Ecosystem::Cargo,
            PackageEcosystemArg::Nuget => Ecosystem::Nuget,
            PackageEcosystemArg::Generic => Ecosystem::Generic,
            PackageEcosystemArg::Swift => Ecosystem::Swift,
            PackageEcosystemArg::Maven => Ecosystem::Maven,
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn command_tree_is_valid() {
        Cli::command().debug_assert();
    }

    #[cfg(feature = "composer")]
    #[test]
    fn composer_publish_accepts_version() {
        let cli =
            Cli::try_parse_from(["sreg", "composer", "publish", "--version", "1.2.3"]).unwrap();
        let Command::Composer {
            command: ComposerCommand::Publish(args),
        } = cli.command
        else {
            panic!("expected composer publish");
        };
        assert_eq!(args.publish.version.as_deref(), Some("1.2.3"));
        assert_eq!(args.path, PathBuf::from("."));
    }

    #[cfg(all(
        feature = "composer",
        feature = "npm",
        feature = "cargo",
        feature = "nuget"
    ))]
    #[test]
    fn every_publish_command_accepts_the_common_flags() {
        for eco in ["composer", "npm", "cargo", "nuget"] {
            let cli = Cli::try_parse_from([
                "sreg",
                eco,
                "publish",
                "--version",
                "2.0.0",
                "--dry-run",
                "--oidc",
                "--oidc-project",
                "ci-acme",
            ])
            .unwrap();
            assert_eq!(cli.command.name(), format!("{eco} publish"));
            // The OIDC project is --oidc-project; --project names the .csproj of nuget.
            let project =
                Cli::try_parse_from(["sreg", eco, "publish", "--oidc", "--project", "ci-acme"]);
            assert_eq!(project.is_ok(), eco == "nuget", "{eco}");
        }
        assert!(Cli::try_parse_from(["sreg", "cargo", "publish", "--tag", "next"]).is_err());
        // Only composer packs a directory itself; the others work in the current
        // directory and select the package with their own flags.
        assert!(Cli::try_parse_from(["sreg", "composer", "publish", "--path", "pkg"]).is_ok());
        for eco in ["npm", "cargo", "nuget"] {
            assert!(Cli::try_parse_from(["sreg", eco, "publish", "--path", "pkg"]).is_err());
        }
    }

    #[cfg(feature = "composer")]
    #[test]
    fn tag_prefix_conflicts_with_version() {
        let cli =
            Cli::try_parse_from(["sreg", "composer", "publish", "--tag-prefix", "sdk/v"]).unwrap();
        let Command::Composer {
            command: ComposerCommand::Publish(args),
        } = cli.command
        else {
            panic!("expected composer publish");
        };
        assert_eq!(args.publish.tag_prefix.as_deref(), Some("sdk/v"));
        assert!(Cli::try_parse_from([
            "sreg",
            "composer",
            "publish",
            "--tag-prefix",
            "sdk/v",
            "--version",
            "1.0.0"
        ])
        .is_err());
    }

    #[cfg(feature = "cargo")]
    #[test]
    fn cargo_publish_passes_trailing_arguments() {
        let cli =
            Cli::try_parse_from(["sreg", "cargo", "publish", "--", "--features", "x"]).unwrap();
        let Command::Cargo {
            command: CargoCommand::Publish(args),
        } = cli.command
        else {
            panic!("expected cargo publish");
        };
        assert_eq!(args.cargo_args, ["--features", "x"]);
        assert_eq!(args.package, None);

        let cli =
            Cli::try_parse_from(["sreg", "cargo", "publish", "--package", "acme-core"]).unwrap();
        let Command::Cargo {
            command: CargoCommand::Publish(args),
        } = cli.command
        else {
            panic!("expected cargo publish");
        };
        assert_eq!(args.package.as_deref(), Some("acme-core"));
    }

    #[cfg(all(feature = "npm", feature = "nuget"))]
    #[test]
    fn npm_and_nuget_publish_pass_trailing_arguments() {
        let cli =
            Cli::try_parse_from(["sreg", "npm", "publish", "--", "--workspace", "a"]).unwrap();
        let Command::Npm {
            command: NpmCommand::Publish(args),
        } = cli.command
        else {
            panic!("expected npm publish");
        };
        assert_eq!(args.npm_args, ["--workspace", "a"]);
        assert_eq!(args.workspace, None);

        let cli = Cli::try_parse_from([
            "sreg",
            "npm",
            "publish",
            "--workspace",
            "packages/sdk",
            "--tag",
            "beta",
        ])
        .unwrap();
        let Command::Npm {
            command: NpmCommand::Publish(args),
        } = cli.command
        else {
            panic!("expected npm publish");
        };
        assert_eq!(args.workspace.as_deref(), Some("packages/sdk"));
        assert_eq!(args.tag.as_deref(), Some("beta"));

        let cli = Cli::try_parse_from([
            "sreg",
            "nuget",
            "publish",
            "--version",
            "1.0.0",
            "--",
            "-c",
            "Release",
        ])
        .unwrap();
        let Command::Nuget {
            command: NugetCommand::Publish(args),
        } = cli.command
        else {
            panic!("expected nuget publish");
        };
        assert_eq!(args.dotnet_args, ["-c", "Release"]);
        assert_eq!(args.project, None);
        assert!(!args.no_symbols);

        let cli = Cli::try_parse_from([
            "sreg",
            "nuget",
            "publish",
            "--project",
            "src/Acme.Sdk/Acme.Sdk.csproj",
            "--no-symbols",
            "--oidc",
            "--oidc-project",
            "ci-acme",
        ])
        .unwrap();
        let Command::Nuget {
            command: NugetCommand::Publish(args),
        } = cli.command
        else {
            panic!("expected nuget publish");
        };
        assert_eq!(
            args.project,
            Some(PathBuf::from("src/Acme.Sdk/Acme.Sdk.csproj"))
        );
        assert!(args.no_symbols);
        assert_eq!(args.publish.oidc.project.as_deref(), Some("ci-acme"));
        assert!(Cli::try_parse_from(["sreg", "nuget", "publish", "--tag", "next"]).is_err());
    }

    #[cfg(feature = "generic")]
    #[test]
    fn generic_publish_keeps_files_and_trailing_arguments_apart() {
        let cli = Cli::try_parse_from([
            "sreg", "generic", "publish", "cli", "1.0.0", "a.zip", "b.zip", "--", "--x",
        ])
        .unwrap();
        let Command::Generic {
            command: GenericCommand::Publish(args),
        } = cli.command
        else {
            panic!("expected generic publish");
        };
        assert_eq!(args.files, [PathBuf::from("a.zip"), PathBuf::from("b.zip")]);
        assert_eq!(args.passthrough, ["--x"]);
    }

    #[test]
    fn global_flags_are_accepted_after_subcommands() {
        let cli = Cli::try_parse_from([
            "sreg",
            "whoami",
            "--registry",
            "https://packages.example.com",
            "--json",
            "-vv",
        ])
        .unwrap();
        assert_eq!(cli.command.name(), "whoami");
        assert!(cli.global.json);
        assert_eq!(cli.global.verbose, 2);
        assert_eq!(
            cli.global.registry.as_deref(),
            Some("https://packages.example.com")
        );
    }

    #[cfg(feature = "generic")]
    #[test]
    fn generic_publish_takes_files_or_a_spec() {
        let cli = Cli::try_parse_from([
            "sreg",
            "generic",
            "publish",
            "tools/cli",
            "1.0.0",
            "a.zip",
            "b.zip",
            "--label",
            "os=linux",
            "--meta",
            "commit=abc",
        ])
        .unwrap();
        let Command::Generic {
            command: GenericCommand::Publish(args),
        } = cli.command
        else {
            panic!("expected generic publish");
        };
        assert_eq!(args.version.as_deref(), Some("1.0.0"));
        assert_eq!(args.files, [PathBuf::from("a.zip"), PathBuf::from("b.zip")]);
        let (version, files) = args.positionals().unwrap();
        assert_eq!(version, Some("1.0.0"));
        assert_eq!(files, [PathBuf::from("a.zip"), PathBuf::from("b.zip")]);
        assert_eq!(args.labels, ["os=linux"]);
        assert!(!args.no_append);

        assert!(Cli::try_parse_from(["sreg", "generic", "publish", "cli", "1.0.0"]).is_err());
        assert!(Cli::try_parse_from([
            "sreg", "generic", "publish", "cli", "1.0.0", "a.zip", "--spec", "s.json"
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "sreg", "generic", "publish", "cli", "1.0.0", "--spec", "s.json", "--label", "a=b"
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "sreg", "generic", "publish", "cli", "1.0.0", "--spec", "s.json"
        ])
        .is_ok());
    }

    #[cfg(feature = "generic")]
    fn generic_publish(args: &[&str]) -> Result<GenericPublishArgs, clap::Error> {
        let cli = Cli::try_parse_from([&["sreg", "generic", "publish"], args].concat())?;
        match cli.command {
            Command::Generic {
                command: GenericCommand::Publish(args),
            } => Ok(args),
            _ => panic!("expected generic publish"),
        }
    }

    #[cfg(feature = "generic")]
    #[test]
    fn generic_publish_dev_takes_no_version() {
        let paths = |names: &[&str]| names.iter().map(PathBuf::from).collect::<Vec<_>>();
        // Wherever the flag stands, every argument after the name is a file.
        for args in [
            &["cli", "--dev", "a.zip", "b.zip"][..],
            &["cli", "a.zip", "--dev", "b.zip"],
            &["cli", "a.zip", "b.zip", "--dev"],
            &["--dev", "cli", "a.zip", "b.zip"],
            &["cli", "--channel", "main", "a.zip", "b.zip"],
        ] {
            let parsed = generic_publish(args).unwrap();
            assert!(parsed.dev.enabled(), "{args:?}");
            let (version, files) = parsed.positionals().unwrap();
            assert_eq!(version, None, "{args:?}");
            assert_eq!(files, paths(&["a.zip", "b.zip"]), "{args:?}");
        }
        let one = generic_publish(&["cli", "--dev", "a.zip"]).unwrap();
        assert_eq!(one.positionals().unwrap().1, paths(&["a.zip"]));
        let spec = generic_publish(&["cli", "--dev", "--spec", "s.json"]).unwrap();
        assert_eq!(spec.positionals().unwrap(), (None, Vec::new()));

        // A version given out of habit is not looked up as a file.
        let habit = generic_publish(&["cli", "1.2.3", "a.zip", "--dev"]).unwrap();
        let err = habit.positionals().unwrap_err().to_string();
        assert!(err.contains("--dev computes the version"), "{err}");
        let none = generic_publish(&["cli", "--dev"]).unwrap();
        assert!(none.positionals().is_err());
        let both = generic_publish(&["cli", "--dev", "a.zip", "--spec", "s.json"]).unwrap();
        assert!(both.positionals().is_err());

        // Without --dev nothing changes: the version is required.
        assert!(generic_publish(&["cli"]).is_err());
        assert!(generic_publish(&["cli", "--spec", "s.json"]).is_err());
        let plain = generic_publish(&["cli", "1.2.3", "a.zip"]).unwrap();
        assert!(!plain.dev.enabled());
        assert!(plain.dev.options(None).unwrap().is_none());
        assert_eq!(
            plain.positionals().unwrap(),
            (Some("1.2.3"), paths(&["a.zip"]))
        );
        // The other dev flags describe a dev build and do not start one.
        let stray = generic_publish(&["cli", "1.2.3", "a.zip", "--dev-base", "1.0.0"]).unwrap();
        assert!(stray.dev.options(None).is_err());
    }

    #[cfg(feature = "generic")]
    #[test]
    fn generic_get_channel_conflicts_with_prerelease() {
        let cli =
            Cli::try_parse_from(["sreg", "generic", "get", "cli", "--channel", "main"]).unwrap();
        let Command::Generic {
            command: GenericCommand::Get(args),
        } = cli.command
        else {
            panic!("expected generic get");
        };
        assert_eq!(args.channel.as_deref(), Some("main"));
        assert_eq!(args.version, "latest");
        assert!(Cli::try_parse_from([
            "sreg",
            "generic",
            "get",
            "cli",
            "--channel",
            "main",
            "--prerelease"
        ])
        .is_err());
    }

    #[cfg(all(
        feature = "npm",
        feature = "cargo",
        feature = "nuget",
        feature = "swift",
        feature = "maven"
    ))]
    #[test]
    fn dev_flags_are_shared_by_the_publish_commands() {
        let commands: [&[&str]; 5] = [
            &["npm", "publish"],
            &["cargo", "publish"],
            &["nuget", "publish"],
            &["swift", "publish", "--scope", "acme"],
            &["maven", "publish", "--from-dir", "out"],
        ];
        for command in commands {
            let parse = |extra: &[&str]| Cli::try_parse_from([&["sreg"], command, extra].concat());
            assert!(parse(&["--dev"]).is_ok(), "{command:?}");
            assert!(parse(&["--channel", "main"]).is_ok(), "{command:?}");
            assert!(
                parse(&[
                    "--dev",
                    "--channel",
                    "main",
                    "--dev-base",
                    "1.4.3",
                    "--build-number",
                    "7",
                    "--tag-prefix",
                    "sdk/v",
                    "--dry-run",
                ])
                .is_ok(),
                "{command:?}"
            );
            for dev in [
                &["--dev"][..],
                &["--channel", "main"],
                &["--dev-base", "1.4.3"],
                &["--build-number", "7"],
            ] {
                let args = [dev, &["--version", "1.2.3"]].concat();
                assert!(parse(&args).is_err(), "{command:?} {dev:?}");
            }
        }
        assert!(Cli::try_parse_from(["sreg", "npm", "publish", "--dev", "--tag", "beta"]).is_err());
        assert!(
            Cli::try_parse_from(["sreg", "npm", "publish", "--channel", "main", "--tag", "x"])
                .is_err()
        );
    }

    #[cfg(feature = "npm")]
    #[test]
    fn dev_options_carry_the_flags_and_the_tag_prefix() {
        let cli = Cli::try_parse_from([
            "sreg",
            "npm",
            "publish",
            "--channel",
            "nightly",
            "--dev-base",
            "2.0.0",
            "--build-number",
            "42",
            "--tag-prefix",
            "sdk/v",
        ])
        .unwrap();
        let Command::Npm {
            command: NpmCommand::Publish(args),
        } = cli.command
        else {
            panic!("expected npm publish");
        };
        // --channel implies --dev.
        assert!(!args.publish.dev.dev);
        assert!(args.publish.dev.enabled());
        let options = args
            .publish
            .dev
            .options(args.publish.tag_prefix.as_deref())
            .unwrap()
            .unwrap();
        assert_eq!(
            options,
            sreg_core::dev::DevOptions {
                channel: Some("nightly".into()),
                dev_base: Some("2.0.0".into()),
                build_number: Some("42".into()),
                tag_prefix: Some("sdk/v".into()),
            }
        );

        let cli = Cli::try_parse_from(["sreg", "npm", "publish", "--build-number", "42"]).unwrap();
        let Command::Npm {
            command: NpmCommand::Publish(args),
        } = cli.command
        else {
            panic!("expected npm publish");
        };
        assert!(args.publish.dev.options(None).is_err());
    }

    #[test]
    fn dev_version_parses_its_flags() {
        let cli = Cli::try_parse_from([
            "sreg",
            "dev-version",
            "--channel",
            "main",
            "--dev-base",
            "1.4.3",
            "--build-number",
            "7",
            "--tag-prefix",
            "sdk/v",
            "--json",
        ])
        .unwrap();
        assert_eq!(cli.command.name(), "dev-version");
        assert!(cli.global.json);
        let Command::DevVersion(args) = cli.command else {
            panic!("expected dev-version");
        };
        assert_eq!(args.channel.as_deref(), Some("main"));
        assert_eq!(args.dev_base.as_deref(), Some("1.4.3"));
        assert_eq!(args.build_number.as_deref(), Some("7"));
        assert_eq!(args.tag_prefix.as_deref(), Some("sdk/v"));
        assert!(Cli::try_parse_from(["sreg", "dev-version"]).is_ok());
        assert!(Cli::try_parse_from(["sreg", "dev-version", "--dev"]).is_err());
    }

    #[cfg(feature = "generic")]
    #[test]
    fn generic_get_defaults_to_latest_in_the_current_directory() {
        let cli = Cli::try_parse_from(["sreg", "generic", "get", "tools/cli"]).unwrap();
        let Command::Generic {
            command: GenericCommand::Get(args),
        } = cli.command
        else {
            panic!("expected generic get");
        };
        assert_eq!(args.version, "latest");
        assert_eq!(args.out, PathBuf::from("."));
    }

    #[cfg(all(feature = "swift", feature = "maven"))]
    #[test]
    fn swift_and_maven_publish_parse_their_flags() {
        let cli = Cli::try_parse_from([
            "sreg",
            "swift",
            "publish",
            "--path",
            "pkg",
            "--scope",
            "acme",
            "--version",
            "1.0.0",
            "--",
            "--verbose",
        ])
        .unwrap();
        assert_eq!(cli.command.name(), "swift publish");
        let Command::Swift {
            command: SwiftCommand::Publish(args),
        } = cli.command
        else {
            panic!("expected swift publish");
        };
        assert_eq!(args.scope, "acme");
        assert_eq!(args.repository_url, None);
        assert_eq!(args.swift_args, ["--verbose"]);
        // The scope is not in Package.swift, so it is required.
        assert!(Cli::try_parse_from(["sreg", "swift", "publish", "--version", "1.0.0"]).is_err());
        let cli = Cli::try_parse_from([
            "sreg",
            "swift",
            "publish",
            "--scope",
            "acme",
            "--repository-url",
            "https://github.com/acme/kit",
        ])
        .unwrap();
        let Command::Swift {
            command: SwiftCommand::Publish(args),
        } = cli.command
        else {
            panic!("expected swift publish");
        };
        assert_eq!(
            args.repository_url.as_deref(),
            Some("https://github.com/acme/kit")
        );

        let cli = Cli::try_parse_from([
            "sreg",
            "maven",
            "publish",
            "--from-dir",
            "target/repo",
            "--coords",
            "com.acme:sdk",
            "--tag-prefix",
            "sdk/v",
        ])
        .unwrap();
        let Command::Maven {
            command: MavenCommand::Publish(args),
        } = cli.command
        else {
            panic!("expected maven publish");
        };
        assert_eq!(args.from_dir, PathBuf::from("target/repo"));
        assert_eq!(args.coords.as_deref(), Some("com.acme:sdk"));
        assert_eq!(args.publish.tag_prefix.as_deref(), Some("sdk/v"));
        assert!(args.passthrough.is_empty());
        assert!(Cli::try_parse_from(["sreg", "maven", "publish"]).is_err());
        for eco in ["swift", "maven"] {
            assert!(Cli::try_parse_from(["sreg", "auth", eco, "--write", "x"]).is_ok());
        }
    }

    #[test]
    fn yank_parses_positional_arguments() {
        let cli = Cli::try_parse_from(["sreg", "yank", "npm", "@acme/sdk", "2.3.1"]).unwrap();
        let Command::Yank(args) = cli.command else {
            panic!("expected yank");
        };
        assert_eq!(Ecosystem::from(args.eco), Ecosystem::Npm);
        assert_eq!(args.name, "@acme/sdk");
        assert_eq!(args.version, "2.3.1");
    }

    #[test]
    fn unyank_parses_positional_arguments_and_needs_the_exact_version() {
        let cli = Cli::try_parse_from(["sreg", "unyank", "npm", "@acme/sdk", "2.3.1"]).unwrap();
        assert_eq!(cli.command.name(), "unyank");
        assert!(cli.command.uses_unyank());
        let Command::Unyank(args) = cli.command else {
            panic!("expected unyank");
        };
        assert_eq!(Ecosystem::from(args.eco), Ecosystem::Npm);
        assert_eq!(args.name, "@acme/sdk");
        assert_eq!(args.version, "2.3.1");
        assert!(Cli::try_parse_from(["sreg", "unyank", "npm", "@acme/sdk"]).is_err());
    }

    #[test]
    fn login_unyank_is_exclusive_and_detected() {
        let cli = Cli::try_parse_from(["sreg", "login", "--unyank", "npm:a@1.0.0"]).unwrap();
        assert!(cli.command.uses_unyank());
        let cli = Cli::try_parse_from(["sreg", "login", "--yank", "npm:a@1.0.0"]).unwrap();
        assert!(!cli.command.uses_unyank());
        for other in [
            ["--yank", "npm:a@1.0.0"],
            ["--publish", "npm:a@1.0.0"],
            ["--delete", "npm:a@1.0.0"],
            ["--delete-package", "npm:a"],
        ] {
            let mut args = vec!["sreg", "login", "--unyank", "npm:a@1.0.0"];
            args.extend(other);
            assert!(Cli::try_parse_from(args).is_err(), "{other:?}");
        }
    }

    #[test]
    fn delete_requires_a_version_or_all() {
        assert!(Cli::try_parse_from(["sreg", "delete", "npm", "@acme/sdk"]).is_err());
        assert!(
            Cli::try_parse_from(["sreg", "delete", "npm", "@acme/sdk", "1.0.0", "--all"]).is_err()
        );
        let cli =
            Cli::try_parse_from(["sreg", "delete", "npm", "@acme/sdk", "--all", "--yes"]).unwrap();
        let Command::Delete(args) = cli.command else {
            panic!("expected delete");
        };
        assert!(args.all && args.yes);
        assert_eq!(args.version, None);
    }

    #[test]
    fn administrative_commands_accept_generic_packages() {
        let cli = Cli::try_parse_from(["sreg", "yank", "generic", "tools", "1.0.0"]).unwrap();
        let Command::Yank(args) = cli.command else {
            panic!("expected yank");
        };
        assert_eq!(Ecosystem::from(args.eco), Ecosystem::Generic);
    }

    #[test]
    fn version_is_a_subcommand() {
        let cli = Cli::try_parse_from(["sreg", "version"]).unwrap();
        assert_eq!(cli.command.name(), "version");
    }

    #[test]
    fn project_requires_oidc() {
        assert!(Cli::try_parse_from(["sreg", "auth", "composer", "--project", "p"]).is_err());
        // Without a project the registry resolves it from the token.
        assert!(Cli::try_parse_from(["sreg", "auth", "composer", "--oidc"]).is_ok());
        assert!(
            Cli::try_parse_from(["sreg", "auth", "composer", "--oidc", "--project", "p"]).is_ok()
        );
    }
}
