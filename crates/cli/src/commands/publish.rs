//! The `publish` commands: package, then `init`, upload and `commit`.

use serde::Serialize;
use sreg_core::login::{LoginPurpose, PublishScope};
use sreg_core::models::PublishCommitResponse;
use sreg_core::publish::{publish_with, PublishEvent, PublishOptions, PublishOutcome};
use sreg_core::{Client, Ecosystem, Error, Package};
#[cfg(any(
    feature = "composer",
    feature = "npm",
    feature = "cargo",
    feature = "nuget",
    feature = "swift",
    feature = "maven"
))]
use sreg_core::{PackageOptions, Packager};

#[cfg(any(
    feature = "composer",
    feature = "npm",
    feature = "cargo",
    feature = "nuget",
    feature = "swift",
    feature = "maven"
))]
use crate::cli::PublishArgs;
use crate::cli::{GlobalArgs, OidcArgs};
use crate::commands::renewal;
use crate::context;
use crate::output::{table, Output};

/// Packages the project in `path` with `packager` and publishes it.
#[cfg(any(
    feature = "composer",
    feature = "npm",
    feature = "cargo",
    feature = "nuget",
    feature = "swift",
    feature = "maven"
))]
pub async fn run_packager(
    global: &GlobalArgs,
    out: &Output,
    packager: &dyn Packager,
    args: &PublishArgs,
    path: &std::path::Path,
    tag: Option<String>,
    extra_args: &[std::ffi::OsString],
) -> anyhow::Result<()> {
    use anyhow::Context;

    let eco = packager.ecosystem();
    let extra_args = extra_args
        .iter()
        .map(|arg| {
            arg.to_str().map(str::to_owned).ok_or_else(|| {
                anyhow::anyhow!("the argument {arg:?} after `--` is not valid UTF-8")
            })
        })
        .collect::<anyhow::Result<Vec<String>>>()?;
    let opts = PackageOptions {
        path: path.to_path_buf(),
        version: args.version.clone(),
        tag_prefix: args.tag_prefix.clone(),
        tag: tag.clone(),
        extra_args,
    };
    let package = packager.package(&opts).with_context(|| {
        let dir = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        format!("failed to package the {eco} project in {}", dir.display())
    })?;
    // Notes go to stderr, so that `--json` output stays a single document.
    for note in &package.notes {
        eprintln!("note: {note}");
    }
    let options = PublishOptions {
        dry_run: args.dry_run,
        tag,
        ..PublishOptions::default()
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

/// Publishes the archive at `archive`, built earlier, with `packager`.
///
/// The archive is described from the manifest inside it and uploaded as it is; no
/// packaging tool runs and no git checkout is needed.
#[cfg(any(
    feature = "composer",
    feature = "npm",
    feature = "cargo",
    feature = "nuget"
))]
pub async fn run_archive(
    global: &GlobalArgs,
    out: &Output,
    packager: &dyn Packager,
    args: &PublishArgs,
    archive: &std::path::Path,
    tag: Option<String>,
) -> anyhow::Result<()> {
    use anyhow::Context;

    let eco = packager.ecosystem();
    let opts = sreg_core::ArchiveOptions {
        path: archive.to_path_buf(),
        version: args.version.clone(),
    };
    let package = packager
        .package_archive(&opts)
        .with_context(|| format!("failed to read the {eco} archive {}", archive.display()))?;
    for note in &package.notes {
        eprintln!("note: {note}");
    }
    let options = PublishOptions {
        dry_run: args.dry_run,
        tag,
        ..PublishOptions::default()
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

/// Publishes an already built `package`.
///
/// The token is resolved only now, after packaging, so that a short-lived OIDC token
/// is as fresh as possible when the upload starts. With `skip_existing`, a version (or,
/// when appending, a file) that is already published is reported as skipped and the
/// command succeeds instead of exiting with code 2.
#[cfg(any(
    feature = "composer",
    feature = "npm",
    feature = "cargo",
    feature = "nuget",
    feature = "generic",
    feature = "swift",
    feature = "maven"
))]
pub async fn publish_package(
    global: &GlobalArgs,
    out: &Output,
    package: &Package,
    options: PublishOptions,
    oidc: &OidcArgs,
    skip_existing: bool,
) -> anyhow::Result<()> {
    let client = client(global, oidc, vec![scope_of(package)]).await?;
    let report = publish(&client, out, package, options, skip_existing).await?;
    out.emit(&report, || report.print())
}

/// The scope a login needs to publish `package`.
pub fn scope_of(package: &Package) -> PublishScope {
    PublishScope {
        eco: package.eco,
        package: package.name.clone(),
        version: package.version.clone(),
    }
}

/// The client of a publish or tag change; with `--login`, `scopes` are the versions to
/// approve.
///
/// A login or OIDC token may expire before a large upload is committed; the client then gets
/// another one for the same scope. A static token is used as it is.
pub async fn client(
    global: &GlobalArgs,
    oidc: &OidcArgs,
    scopes: Vec<PublishScope>,
) -> anyhow::Result<Client> {
    let global = global.clone();
    if oidc.login {
        let purpose = LoginPurpose::Publish { scopes };
        let registry = context::registry(&global)?;
        let issued = crate::login::acquire(&global, &purpose).await?;
        let project = issued.project;
        let client = Client::new(registry.base, Some(issued.token), context::CLIENT_VERSION)?;
        return Ok(client.with_renewal(move || {
            let (global, purpose, project) = (global.clone(), purpose.clone(), project.clone());
            async move {
                let renewed = renewal::login_token(&global, &purpose, &project).await;
                renewed.map_err(|err| format!("{err:#}"))
            }
        }));
    }
    let project = oidc.project.clone();
    let client = context::client_with(&global, oidc.oidc, project.as_deref()).await?;
    if !oidc.oidc {
        return Ok(client);
    }
    Ok(client.with_renewal(move || {
        let (global, project) = (global.clone(), project.clone());
        async move {
            let renewed = renewal::oidc_token(&global, project.as_deref()).await;
            renewed.map_err(|err| format!("{err:#}"))
        }
    }))
}

/// Publishes `package` and returns what to report; prints only progress.
pub async fn publish(
    client: &Client,
    out: &Output,
    package: &Package,
    options: PublishOptions,
    skip_existing: bool,
) -> anyhow::Result<Report> {
    // An image can be large and is mostly made of parts the registry has, so say what is
    // happening. Progress goes to stderr, like the notes.
    let show_progress = package.eco == Ecosystem::Oci && !out.is_json();
    let mut progress = |event: PublishEvent<'_>| {
        if show_progress {
            eprintln!("{}", describe_event(event));
        }
    };
    let outcome = match publish_with(client, package, options, &mut progress).await {
        Ok(outcome) => outcome,
        Err(err @ (Error::VersionExists | Error::FileExists { .. })) if skip_existing => {
            tracing::debug!(error = %err, "already published; skipping");
            return Ok(Report::skipped(package));
        }
        Err(err) => {
            return Err(anyhow::Error::new(err).context(format!(
                "failed to publish {} {} {}",
                package.eco, package.name, package.version
            )))
        }
    };

    Ok(match outcome {
        PublishOutcome::DryRun { init } => {
            let mut report = DryRunReport::new(package, init.upload_id, init.expires);
            report.present = init.present;
            Report::DryRun(report)
        }
        PublishOutcome::Published { response } => Report::Published(response),
        PublishOutcome::Retagged { tags } => Report::Retagged(RetaggedReport {
            retagged: true,
            eco: package.eco,
            name: package.name.clone(),
            version: package.version.clone(),
            tags: tags.into_iter().map(|tag| tag.tag).collect(),
        }),
    })
}

/// The result of a publish; `--json` prints the variant's own document.
#[derive(Serialize)]
#[serde(untagged)]
pub enum Report {
    DryRun(DryRunReport),
    Published(PublishCommitResponse),
    Retagged(RetaggedReport),
    Skipped(SkippedReport),
}

impl Report {
    /// `package` is already published.
    pub fn skipped(package: &Package) -> Self {
        Report::Skipped(SkippedReport::new(package))
    }

    /// An image or artifact is already published under the name of `package`, with the root
    /// digest `stored` if that is known.
    #[cfg(feature = "oci")]
    pub fn skipped_image(package: &Package, local: String, stored: Option<String>) -> Self {
        Report::Skipped(SkippedReport {
            digests: Some(DigestComparison::new(local, stored)),
            ..SkippedReport::new(package)
        })
    }

    /// Prints the result as text.
    pub fn print(&self) {
        match self {
            Report::DryRun(report) => print_dry_run(report),
            Report::Published(response) => print_published(response),
            Report::Retagged(report) => println!(
                "{} {} {}: the same image is already published; tagged {}",
                report.eco,
                report.name,
                report.version,
                report.tags.join(", ")
            ),
            Report::Skipped(report) => {
                println!(
                    "{} {} {}: version already published, skipping",
                    report.eco, report.name, report.version
                );
                #[cfg(feature = "oci")]
                if let Some(warning) = report.warning() {
                    eprintln!("{warning}");
                }
            }
        }
    }
}

/// `--skip-existing --json` output when the version is already published.
#[derive(Serialize)]
pub struct SkippedReport {
    skipped: bool,
    eco: Ecosystem,
    name: String,
    version: String,
    #[cfg(feature = "oci")]
    #[serde(flatten)]
    digests: Option<DigestComparison>,
}

impl SkippedReport {
    fn new(package: &Package) -> Self {
        SkippedReport {
            skipped: true,
            eco: package.eco,
            name: package.name.clone(),
            version: package.version.clone(),
            #[cfg(feature = "oci")]
            digests: None,
        }
    }

    #[cfg(feature = "oci")]
    fn warning(&self) -> Option<String> {
        let digests = self.digests.as_ref()?;
        let what = format!("{} {}", self.name, self.version);
        match (&digests.stored_digest, digests.digest_mismatch) {
            (Some(stored), Some(true)) => Some(format!(
                "warning: {what} is published with another image: the registry has {stored}, \
                 this one is {}; publish it as a new version",
                digests.local_digest
            )),
            (None, _) => Some(format!(
                "note: whether the published {what} is this image ({}) is unknown, because the \
                 token cannot list the repository",
                digests.local_digest
            )),
            _ => None,
        }
    }
}

/// How the root digest of a skipped image relates to the published one.
#[cfg(feature = "oci")]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DigestComparison {
    local_digest: String,
    /// Absent, like `digest_mismatch`, when the token cannot see the published version.
    #[serde(skip_serializing_if = "Option::is_none")]
    stored_digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    digest_mismatch: Option<bool>,
}

#[cfg(feature = "oci")]
impl DigestComparison {
    fn new(local_digest: String, stored_digest: Option<String>) -> Self {
        DigestComparison {
            digest_mismatch: stored_digest.as_ref().map(|stored| *stored != local_digest),
            local_digest,
            stored_digest,
        }
    }
}

/// `--json` output when the version is already published with the same image and only the
/// manual tags were set.
#[derive(Serialize)]
pub struct RetaggedReport {
    retagged: bool,
    eco: Ecosystem,
    name: String,
    version: String,
    tags: Vec<String>,
}

/// `--dry-run --json` output. The presigned URLs are deliberately left out.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DryRunReport {
    dry_run: bool,
    eco: Ecosystem,
    name: String,
    version: String,
    upload_id: String,
    expires: String,
    files: Vec<DryRunFile>,
    /// `oci` only: the files that would not be uploaded.
    #[serde(skip_serializing_if = "Option::is_none")]
    present: Option<Vec<String>>,
}

#[derive(Serialize)]
struct DryRunFile {
    name: String,
    size: u64,
    sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<String>,
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    labels: std::collections::BTreeMap<String, String>,
}

impl DryRunReport {
    fn new(package: &Package, upload_id: String, expires: String) -> Self {
        DryRunReport {
            dry_run: true,
            eco: package.eco,
            name: package.name.clone(),
            version: package.version.clone(),
            upload_id,
            expires,
            files: package
                .files
                .iter()
                .map(|file| DryRunFile {
                    name: file.name.clone(),
                    size: file.size,
                    sha256: file.sha256.clone(),
                    role: file.role.clone(),
                    labels: file.labels.clone(),
                })
                .collect(),
            present: None,
        }
    }
}

fn print_dry_run(report: &DryRunReport) {
    println!(
        "Dry run: the registry accepted {} {} {}; nothing was uploaded.",
        report.eco, report.name, report.version
    );
    if let Some(present) = &report.present {
        return print_oci_files(report, present);
    }
    let rows: Vec<Vec<String>> = report
        .files
        .iter()
        .map(|file| {
            let labels = file
                .labels
                .iter()
                .map(|(key, value)| format!("{key}={value}"))
                .collect::<Vec<_>>()
                .join(",");
            vec![
                file.name.clone(),
                file.size.to_string(),
                file.sha256.clone(),
                labels,
            ]
        })
        .collect();
    println!("{}", table(&["FILE", "SIZE", "SHA256", "LABELS"], &rows));
}

/// The table of an image: its files are named after their digests and have roles.
fn print_oci_files(report: &DryRunReport, present: &[String]) {
    let rows: Vec<Vec<String>> = report
        .files
        .iter()
        .map(|file| {
            let upload = !present.contains(&file.name);
            vec![
                file.name.clone(),
                file.size.to_string(),
                file.role.clone().unwrap_or_default(),
                if upload { "yes" } else { "no" }.to_owned(),
            ]
        })
        .collect();
    println!("{}", table(&["FILE", "SIZE", "ROLE", "UPLOAD"], &rows));
}

fn describe_event(event: PublishEvent<'_>) -> String {
    match event {
        PublishEvent::Uploading {
            files,
            bytes,
            present,
        } => {
            format!("Uploading {files} file(s), {bytes} bytes; the registry already has {present}.")
        }
        PublishEvent::Uploaded { file, done, total } => format!(
            "  [{done}/{total}] {} ({}, {} bytes)",
            file.name,
            file.role.as_deref().unwrap_or("file"),
            file.size
        ),
        PublishEvent::Restarting { reason } => format!("Starting again: {reason}"),
    }
}

fn print_published(response: &PublishCommitResponse) {
    println!(
        "Published {} {} {}",
        response.eco, response.name, response.version
    );
    println!("{}", response.url);
    // The files of an image are its blobs, which nobody downloads one by one.
    if response.files.len() > 1 && response.eco != Ecosystem::Oci {
        let rows: Vec<Vec<String>> = response
            .files
            .iter()
            .map(|file| {
                let url = file.url.as_deref().unwrap_or("(no download URL)");
                vec![file.name.clone(), url.to_owned()]
            })
            .collect();
        println!("{}", table(&["FILE", "URL"], &rows));
    }
}
