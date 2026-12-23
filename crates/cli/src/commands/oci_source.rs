//! Where `sreg oci publish` takes an image from: an OCI layout, or another registry, whose
//! image is copied into a temporary layout first.

use std::io::Read;
use std::path::PathBuf;

use anyhow::{bail, Context};
use sreg_core::{Error, Workdir};
use sreg_eco_oci::name::Target;
use sreg_eco_oci::referrer::version_name;
use sreg_eco_oci::remote::{
    docker_config_path, docker_login, CopyEvent, CopyOptions, Credentials, DockerLogin,
    ImageReference, LocalImage, Platform, RemoteRegistry,
};

use crate::cli::{OciFromArgs, OciPublishArgs};
use crate::output::Output;

const USERNAME_ENV: &str = "SREG_FROM_USERNAME";
const PASSWORD_ENV: &str = "SREG_FROM_PASSWORD";

/// Longest password read from standard input.
const MAX_PASSWORD_BYTES: u64 = 64 * 1024;

/// An OCI layout to publish from.
pub struct Source {
    pub layout: PathBuf,
    /// The image in it: a reference name or a digest.
    pub image: Option<String>,
    /// How to call it in messages.
    pub name: String,
    /// Keeps a temporary layout.
    _workdir: Option<Workdir>,
}

/// Opens the source the arguments name; `target` is what it is published as.
pub async fn open(out: &Output, args: &OciPublishArgs, target: &Target) -> anyhow::Result<Source> {
    if let Some(reference) = &args.from.from_registry {
        let reference = ImageReference::parse(reference)?;
        let copied = copy(out, args, target, &reference)
            .await
            .with_context(|| format!("failed to copy {reference}"))?;
        return Ok(Source {
            layout: copied.layout.path().to_path_buf(),
            image: Some(copied.digest),
            name: format!("the copy of {reference}"),
            _workdir: Some(copied.layout),
        });
    }
    let layout = args.source.clone().context("no source to publish")?;
    Ok(Source {
        name: layout.display().to_string(),
        layout,
        image: args.image.clone(),
        _workdir: None,
    })
}

async fn copy(
    out: &Output,
    args: &OciPublishArgs,
    target: &Target,
    reference: &ImageReference,
) -> anyhow::Result<LocalImage> {
    let platform = args.from.platform.as_deref();
    let platform = platform.map(Platform::parse).transpose()?;
    let (credentials, in_helper) = credentials(&args.from, &reference.registry)?;
    let anonymous = credentials.is_none();
    let explain = |err: Error| {
        let refused = matches!(err, Error::SourceRegistry { .. }) && anonymous && in_helper;
        let err = anyhow::Error::new(err);
        if refused {
            return err.context(format!(
                "Docker keeps its login for {} in a credential helper, which sreg does not ask; \
                 if credentials are needed, pass --from-username and --from-password-stdin",
                reference.registry
            ));
        }
        err
    };

    let image = RemoteRegistry::new(reference, credentials, args.from.from_plain_http)?
        .image(&reference.reference, platform.as_ref())
        .await
        .map_err(explain)?;
    // Say that it cannot be published as asked before downloading it.
    version_name(
        target.version.as_deref(),
        &target.tags,
        image.digest(),
        image.subject(),
    )?;
    let options = CopyOptions {
        referrers: !args.no_referrers,
        parallel: args.parallel.into(),
    };
    let show_progress = !out.is_json();
    let copied = image
        .copy(options, &mut |event| {
            if show_progress {
                eprintln!("{}", describe(event));
            }
        })
        .await
        .map_err(explain)?;
    Ok(copied)
}

fn describe(event: CopyEvent<'_>) -> String {
    match event {
        CopyEvent::Downloading {
            blobs,
            bytes,
            referrers,
        } => format!(
            "Downloading {blobs} blob(s), {bytes} bytes; {referrers} artifact(s) are attached to \
             the image."
        ),
        CopyEvent::Downloaded { blob, done, total } => {
            format!("  [{done}/{total}] {} ({} bytes)", blob.digest, blob.size)
        }
    }
}

/// The credentials for the other registry: from the flags, the environment or the Docker
/// configuration, in this order. Also returns whether Docker has some it keeps elsewhere.
fn credentials(args: &OciFromArgs, registry: &str) -> anyhow::Result<(Option<Credentials>, bool)> {
    let from_env = |name| std::env::var(name).ok().filter(|value| !value.is_empty());
    let username = args
        .from_username
        .clone()
        .or_else(|| from_env(USERNAME_ENV));
    let password = if args.from_password_stdin {
        Some(read_password()?)
    } else {
        from_env(PASSWORD_ENV)
    };
    match (username, password) {
        (Some(username), Some(password)) => {
            return Ok((Some(Credentials { username, password }), false))
        }
        (Some(_), None) => bail!(
            "a user name for {registry} needs a password: pass --from-password-stdin or set \
             {PASSWORD_ENV}"
        ),
        (None, Some(_)) => bail!(
            "a password for {registry} needs a user name: pass --from-username or set \
             {USERNAME_ENV}"
        ),
        (None, None) => {}
    }
    let Some(path) = docker_config_path() else {
        return Ok((None, false));
    };
    match docker_login(&path, registry) {
        Ok(DockerLogin::Found(credentials)) => Ok((Some(credentials), false)),
        Ok(DockerLogin::InHelper) => Ok((None, true)),
        Ok(DockerLogin::None) => Ok((None, false)),
        Err(err) => {
            eprintln!("note: {err}; reading {registry} without credentials");
            Ok((None, false))
        }
    }
}

fn read_password() -> anyhow::Result<String> {
    let mut password = String::new();
    std::io::stdin()
        .take(MAX_PASSWORD_BYTES)
        .read_to_string(&mut password)
        .context("cannot read the password from standard input")?;
    let password = password.trim_end_matches(['\r', '\n']);
    if password.is_empty() {
        bail!("--from-password-stdin: standard input is empty");
    }
    Ok(password.to_owned())
}
