//! Command implementations.

mod admin;
mod auth;
#[cfg(feature = "generic")]
mod generic;
mod login;
mod maven_settings;
mod netrc;
mod nuget_config;
#[cfg(feature = "oci")]
mod oci;
#[cfg(feature = "oci")]
mod oci_publish;
#[cfg(feature = "oci")]
mod oci_source;
#[cfg(any(
    feature = "composer",
    feature = "npm",
    feature = "cargo",
    feature = "nuget",
    feature = "generic",
    feature = "swift",
    feature = "maven",
    feature = "oci"
))]
mod publish;
#[cfg(any(
    feature = "composer",
    feature = "npm",
    feature = "cargo",
    feature = "nuget",
    feature = "generic",
    feature = "swift",
    feature = "maven",
    feature = "oci"
))]
mod renewal;
mod version;
mod whoami;

#[cfg(feature = "cargo")]
use crate::cli::CargoCommand;
#[cfg(feature = "composer")]
use crate::cli::ComposerCommand;
#[cfg(feature = "generic")]
use crate::cli::GenericCommand;
#[cfg(feature = "maven")]
use crate::cli::MavenCommand;
#[cfg(feature = "npm")]
use crate::cli::NpmCommand;
#[cfg(feature = "nuget")]
use crate::cli::NugetCommand;
#[cfg(feature = "oci")]
use crate::cli::OciCommand;
#[cfg(feature = "swift")]
use crate::cli::SwiftCommand;
use crate::cli::{Cli, Command};
use crate::output::Output;

/// Runs the parsed command.
pub async fn run(cli: &Cli) -> anyhow::Result<()> {
    let out = Output::new(cli.global.json);
    let global = &cli.global;
    tracing::debug!(command = cli.command.name(), "running command");
    match &cli.command {
        Command::Whoami => whoami::run(global, &out).await,
        Command::Version => version::run(global, &out).await,
        Command::Auth(args) => auth::run(global, &out, args).await,
        Command::Yank(args) => admin::yank(global, &out, args).await,
        Command::Unyank(args) => admin::unyank(global, &out, args).await,
        Command::Delete(args) => admin::delete(global, &out, args).await,
        Command::Login(args) => login::run(global, &out, args).await,
        #[cfg(feature = "composer")]
        Command::Composer {
            command: ComposerCommand::Publish(args),
        } => {
            let packager = sreg_eco_composer::ComposerPackager::new();
            if let Some(archive) = &args.archive {
                return publish::run_archive(global, &out, &packager, &args.publish, archive, None)
                    .await;
            }
            publish::run_packager(
                global,
                &out,
                &packager,
                &args.publish,
                &args.path,
                None,
                &args.passthrough,
            )
            .await
        }
        #[cfg(feature = "npm")]
        Command::Npm {
            command: NpmCommand::Publish(args),
        } => {
            let packager = sreg_eco_npm::NpmPackager::new().workspace(args.workspace.clone());
            if let Some(archive) = &args.archive {
                if let Some(tag) = &args.tag {
                    sreg_eco_npm::validate_tag(tag)?;
                }
                return publish::run_archive(
                    global,
                    &out,
                    &packager,
                    &args.publish,
                    archive,
                    args.tag.clone(),
                )
                .await;
            }
            publish::run_packager(
                global,
                &out,
                &packager,
                &args.publish,
                std::path::Path::new("."),
                args.tag.clone(),
                &args.npm_args,
            )
            .await
        }
        #[cfg(feature = "cargo")]
        Command::Cargo {
            command: CargoCommand::Publish(args),
        } => {
            let packager = sreg_eco_cargo::CargoPackager::new()
                .package_name(args.package.clone())
                .source_registry_index(args.source_registry_index.clone());
            if let Some(archive) = &args.archive {
                return publish::run_archive(global, &out, &packager, &args.publish, archive, None)
                    .await;
            }
            publish::run_packager(
                global,
                &out,
                &packager,
                &args.publish,
                std::path::Path::new("."),
                None,
                &args.cargo_args,
            )
            .await
        }
        #[cfg(feature = "swift")]
        Command::Swift {
            command: SwiftCommand::Publish(args),
        } => {
            let packager = sreg_eco_swift::SwiftPackager::new()
                .scope(Some(args.scope.clone()))
                .repository_url(args.repository_url.clone());
            publish::run_packager(
                global,
                &out,
                &packager,
                &args.publish,
                &args.path,
                None,
                &args.swift_args,
            )
            .await
        }
        #[cfg(feature = "maven")]
        Command::Maven {
            command: MavenCommand::Publish(args),
        } => {
            let packager = sreg_eco_maven::MavenPackager::new().coords(args.coords.clone());
            publish::run_packager(
                global,
                &out,
                &packager,
                &args.publish,
                &args.from_dir,
                None,
                &args.passthrough,
            )
            .await
        }
        #[cfg(feature = "oci")]
        Command::Oci { command } => match command {
            OciCommand::Publish(args) => oci_publish::publish(global, &out, args).await,
            OciCommand::Tag(args) => oci::tag(global, &out, args).await,
            OciCommand::Untag(args) => oci::untag(global, &out, args).await,
            OciCommand::Gc(args) => oci::gc(global, &out, args).await,
            OciCommand::Prune(args) => oci::prune(global, &out, args).await,
        },
        #[cfg(feature = "generic")]
        Command::Generic {
            command: GenericCommand::Publish(args),
        } => generic::publish(global, &out, args).await,
        #[cfg(feature = "generic")]
        Command::Generic {
            command: GenericCommand::Get(args),
        } => generic::get(global, &out, args).await,
        #[cfg(feature = "nuget")]
        Command::Nuget {
            command: NugetCommand::Publish(args),
        } => {
            let packager = sreg_eco_nuget::NugetPackager::new()
                .project(args.project.clone())
                .symbols(!args.no_symbols);
            if let Some(archive) = &args.archive {
                return publish::run_archive(global, &out, &packager, &args.publish, archive, None)
                    .await;
            }
            publish::run_packager(
                global,
                &out,
                &packager,
                &args.publish,
                std::path::Path::new("."),
                None,
                &args.dotnet_args,
            )
            .await
        }
    }
}
