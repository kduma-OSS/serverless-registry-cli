//! Dev builds: versions CI publishes for every push or pull request.
//!
//! A dev build version is `<base>-alpha.0.<channel>.<number>.g<sha>`, for example
//! `1.4.3-alpha.0.main.20261223101502.g3f2a1bc`: `base` is `MAJOR.MINOR.PATCH`,
//! `channel` the dev channel, `number` a decimal build number of at most 15 digits and
//! `sha` seven hex characters of the commit. The string alone decides whether a version
//! is a dev build.
//!
//! The rules are the registry's (`src/core/devbuild.ts` in the Worker repository), and
//! both implementations are tested on the same vectors
//! (`tests/fixtures/devbuild.fixtures.json`).

use std::path::Path;

use sha2::{Digest, Sha256};

use crate::error::{Error, Result};
use crate::git::Git;
use crate::models::DevInit;
use crate::process::CommandRunner;

/// Names a channel cannot take.
pub const RESERVED_CHANNELS: [&str; 8] = [
    "latest",
    "next",
    "stable",
    "prerelease",
    "dev",
    "true",
    "false",
    "dependency",
];

/// Longest channel name.
const CHANNEL_LENGTH: usize = 40;

/// Longest slug of a branch name inside a generated channel.
const SLUG_LENGTH: usize = 28;

/// Most digits of a build number.
const NUMBER_DIGITS: usize = 15;

/// Base of the builds of a pull request, so that no version range of a release admits
/// them.
pub const PULL_REQUEST_BASE: &str = "0.0.0";

/// Base of the builds of a branch without a release tag in its history.
pub const FIRST_BASE: &str = "0.0.1";

/// The parts of a dev build version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevVersion {
    /// `MAJOR.MINOR.PATCH`.
    pub base: String,
    /// The dev channel.
    pub channel: String,
    /// The build number: decimal, at most 15 digits, no leading zeros.
    pub number: String,
    /// Seven lower-case hex characters of the commit, without the `g`.
    pub sha: String,
}

/// Whether a string is a channel name: `^[a-z][a-z0-9-]{0,39}$`, not ending in `-` and
/// not one of [`RESERVED_CHANNELS`].
pub fn is_valid_channel(channel: &str) -> bool {
    let bytes = channel.as_bytes();
    bytes.first().is_some_and(u8::is_ascii_lowercase)
        && bytes.len() <= CHANNEL_LENGTH
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
        && bytes.last() != Some(&b'-')
        && !RESERVED_CHANNELS.contains(&channel)
}

/// Checks a channel name given by the user, explaining what a channel is when it is not
/// one.
pub fn validate_channel(channel: &str) -> Result<()> {
    if is_valid_channel(channel) {
        return Ok(());
    }
    let reason = if RESERVED_CHANNELS.contains(&channel) {
        "it is a reserved name".to_owned()
    } else {
        format!(
            "a dev channel starts with a lower-case letter, continues with a-z, 0-9 and `-`, \
             does not end with `-` and has at most {CHANNEL_LENGTH} characters"
        )
    };
    Err(Error::InvalidInput(format!(
        "invalid dev channel `{channel}`: {reason} (e.g. `main`, `pr-123`)"
    )))
}

/// Whether a string is a decimal number without leading zeros (`0`, or digits not
/// starting with `0`).
fn is_number(text: &str) -> bool {
    !text.is_empty()
        && text.bytes().all(|b| b.is_ascii_digit())
        && (text == "0" || !text.starts_with('0'))
}

/// Whether a string is a build number: decimal, at most 15 digits, no leading zeros.
pub fn is_valid_build_number(number: &str) -> bool {
    is_number(number) && number.len() <= NUMBER_DIGITS
}

/// Whether a string is a base: `MAJOR.MINOR.PATCH`, each a decimal number without
/// leading zeros.
pub fn is_valid_base(base: &str) -> bool {
    let parts: Vec<&str> = base.split('.').collect();
    parts.len() == 3 && parts.iter().all(|part| is_number(part))
}

fn is_short_sha(sha: &str) -> bool {
    sha.len() == 7
        && sha
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The parts of a dev build version; `None` for any other string.
pub fn parse_dev_version(version: &str) -> Option<DevVersion> {
    let (base, rest) = version.split_once("-alpha.0.")?;
    if !is_valid_base(base) {
        return None;
    }
    // The channel has no dot, so the three parts are split unambiguously.
    let mut parts = rest.split('.');
    let (channel, number, sha) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let sha = sha.strip_prefix('g')?;
    (is_valid_channel(channel) && is_valid_build_number(number) && is_short_sha(sha)).then(|| {
        DevVersion {
            base: base.to_owned(),
            channel: channel.to_owned(),
            number: number.to_owned(),
            sha: sha.to_owned(),
        }
    })
}

/// Whether a version is a dev build.
pub fn is_dev_version(version: &str) -> bool {
    parse_dev_version(version).is_some()
}

/// The dev build version of the parts; `None` when any part is invalid.
pub fn format_dev_version(parts: &DevVersion) -> Option<String> {
    let version = format!(
        "{}-alpha.0.{}.{}.g{}",
        parts.base, parts.channel, parts.number, parts.sha
    );
    // Comparing the parts refuses a part that only reads as valid together with its
    // neighbours.
    (parse_dev_version(&version).as_ref() == Some(parts)).then_some(version)
}

/// The slug of a branch name: ASCII letters lower-cased, every run of characters outside
/// `a-z0-9` replaced by `-`, trimmed of `-` and cut to [`SLUG_LENGTH`] characters.
fn slugify(branch: &str) -> String {
    let mut slug = String::new();
    let mut pending = false;
    for c in branch.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            if pending && !slug.is_empty() {
                slug.push('-');
            }
            pending = false;
            slug.push(c);
        } else {
            pending = true;
        }
    }
    // The slug is ASCII, so cutting at a byte index never splits a character.
    slug.truncate(SLUG_LENGTH);
    slug.trim_end_matches('-').to_owned()
}

/// The first eight hex characters of the SHA-256 of `text`.
fn hash8(text: &str) -> String {
    hex::encode(&Sha256::digest(text.as_bytes())[..4])
}

/// A branch name that would pass for a generated channel: `pr-<digits>` or `b-…`.
fn looks_generated(branch: &str) -> bool {
    branch.starts_with("b-")
        || branch
            .strip_prefix("pr-")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// The pull request number of `refs/pull/<N>/merge` or `refs/pull/<N>/head`.
fn pull_request_number(git_ref: &str) -> Option<&str> {
    let rest = git_ref.strip_prefix("refs/pull/")?;
    let number = rest
        .strip_suffix("/merge")
        .or_else(|| rest.strip_suffix("/head"))?;
    (is_number(number) && number != "0").then_some(number)
}

/// The channel of the builds of a git ref: `pr-<N>` for a pull request ref; for a branch
/// its name when that is a channel not looking like a generated one (`pr-<N>`, `b-…`),
/// otherwise `b-<slug>-<hash8>`, where the slug keeps ASCII letters (lower-cased) and
/// digits and the hash is of the full ref. `None` for any other ref (a tag) and for a
/// pull request number too long for a channel.
pub fn channel_from_ref(git_ref: &str) -> Option<String> {
    if let Some(number) = pull_request_number(git_ref) {
        let channel = format!("pr-{number}");
        return is_valid_channel(&channel).then_some(channel);
    }
    let branch = git_ref.strip_prefix("refs/heads/")?;
    if branch.is_empty() {
        return None;
    }
    if is_valid_channel(branch) && !looks_generated(branch) {
        return Some(branch.to_owned());
    }
    let slug = slugify(branch);
    let hash = hash8(git_ref);
    Some(if slug.is_empty() {
        format!("b-{hash}")
    } else {
        format!("b-{slug}-{hash}")
    })
}

/// Whether a channel is the channel of a pull request: `pr-<N>`.
pub fn is_pull_request_channel(channel: &str) -> bool {
    channel
        .strip_prefix("pr-")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// The base of the dev builds that follow the release `release`: its next patch
/// (`1.4.2` → `1.4.3`), or [`FIRST_BASE`] when there is no release yet.
pub fn next_patch(release: Option<&semver::Version>) -> String {
    match release {
        Some(release) => format!(
            "{}.{}.{}",
            release.major,
            release.minor,
            release.patch.saturating_add(1)
        ),
        None => FIRST_BASE.to_owned(),
    }
}

/// The build number of a commit: its committer time in UTC as `YYYYMMDDHHMMSS`.
pub fn build_number_from_time(unix_seconds: i64) -> Result<String> {
    let time = time::OffsetDateTime::from_unix_timestamp(unix_seconds)
        .ok()
        .filter(|time| (1000..=9999).contains(&time.year()))
        .ok_or_else(|| {
            Error::InvalidInput(format!(
                "the commit time {unix_seconds} of HEAD cannot be a build number; pass \
                 --build-number"
            ))
        })?;
    Ok(format!(
        "{:04}{:02}{:02}{:02}{:02}{:02}",
        time.year(),
        u8::from(time.month()),
        time.day(),
        time.hour(),
        time.minute(),
        time.second()
    ))
}

/// What the user chose for a dev build; everything else comes from git and the
/// environment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DevOptions {
    /// `--channel`: the dev channel, instead of the one of the ref.
    pub channel: Option<String>,
    /// `--dev-base`: the base (`MAJOR.MINOR.PATCH`), instead of the next patch after
    /// the highest release tag reachable from `HEAD`.
    pub dev_base: Option<String>,
    /// `--build-number`: the build number, instead of the commit time of `HEAD`.
    pub build_number: Option<String>,
    /// `--tag-prefix`: release tags are `<prefix><semver>` instead of `v<semver>`.
    pub tag_prefix: Option<String>,
}

/// What a CI system says about the run, read from the variables GitHub Actions sets.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DevEnv {
    /// `GITHUB_REF`: the ref the workflow runs for (`refs/heads/main`,
    /// `refs/pull/7/merge`).
    pub git_ref: Option<String>,
    /// `GITHUB_SHA`: the commit the workflow runs for.
    pub sha: Option<String>,
    /// `GITHUB_REPOSITORY`: `owner/repo`.
    pub repository: Option<String>,
    /// `GITHUB_RUN_ID`.
    pub run_id: Option<String>,
    /// `GITHUB_RUN_ATTEMPT`.
    pub run_attempt: Option<String>,
}

impl DevEnv {
    /// Reads the variables of the process; an empty variable counts as unset.
    pub fn from_process() -> Self {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// Reads the variables through `lookup`; an empty variable counts as unset.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let var = |name: &str| {
            lookup(name)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        };
        DevEnv {
            git_ref: var("GITHUB_REF"),
            sha: var("GITHUB_SHA"),
            repository: var("GITHUB_REPOSITORY"),
            run_id: var("GITHUB_RUN_ID"),
            run_attempt: var("GITHUB_RUN_ATTEMPT"),
        }
    }
}

/// A dev build of the commit on `HEAD`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevBuild {
    /// The dev build version, `<base>-alpha.0.<channel>.<number>.g<sha7>`.
    pub version: String,
    /// The dev channel.
    pub channel: String,
    /// `MAJOR.MINOR.PATCH`.
    pub base: String,
    /// The build number.
    pub number: String,
    /// The commit: 40 lower-case hex characters.
    pub sha: String,
    /// The git ref the build belongs to: `GITHUB_REF`, else `refs/heads/<branch>`;
    /// `None` on a detached `HEAD` outside CI.
    pub git_ref: Option<String>,
}

impl DevBuild {
    /// Works out the dev build of `HEAD` of the repository around `dir`.
    ///
    /// - channel: `opts.channel`, else the channel of `env.git_ref`, else the channel of
    ///   the current branch ([`channel_from_ref`]);
    /// - base: `opts.dev_base`, else `0.0.0` for a pull request channel, else the next
    ///   patch after the highest stable release tag reachable from `HEAD` (`0.0.1`
    ///   without one); a shallow clone, whose tags cannot be trusted, is refused;
    /// - number: `opts.build_number`, else the committer time of `HEAD` in UTC;
    /// - sha: `HEAD`, which must be `env.sha` when that is set.
    pub fn resolve<R: CommandRunner + ?Sized>(
        runner: &R,
        dir: &Path,
        opts: &DevOptions,
        env: &DevEnv,
    ) -> Result<DevBuild> {
        if let Some(channel) = &opts.channel {
            validate_channel(channel)?;
        }
        if let Some(base) = &opts.dev_base {
            if !is_valid_base(base) {
                return Err(Error::InvalidInput(format!(
                    "invalid --dev-base `{base}`: expected a stable version MAJOR.MINOR.PATCH, \
                     e.g. 1.4.3"
                )));
            }
        }
        if let Some(number) = &opts.build_number {
            if !is_valid_build_number(number) {
                return Err(Error::InvalidInput(format!(
                    "invalid --build-number `{number}`: expected a decimal number of at most \
                     {NUMBER_DIGITS} digits without leading zeros"
                )));
            }
        }

        let git = Git::new(runner, dir);
        if git.toplevel()?.is_none() {
            return Err(Error::InvalidInput(format!(
                "a dev build is made from a git commit, but `{}` is not inside a git \
                 repository (or git is not installed)",
                dir.display()
            )));
        }
        let sha = git.head_sha()?;
        if let Some(expected) = &env.sha {
            if !expected.eq_ignore_ascii_case(&sha) {
                return Err(Error::InvalidInput(format!(
                    "HEAD is {sha}, but GITHUB_SHA is {expected}: the registry accepts a dev \
                     build only of the commit the workflow runs for; publish from the commit \
                     actions/checkout checks out by default (do not check out another ref \
                     before sreg runs)"
                )));
            }
        }

        let git_ref = match &env.git_ref {
            Some(git_ref) => Some(git_ref.clone()),
            None => git
                .current_branch()?
                .map(|branch| format!("refs/heads/{branch}")),
        };
        let channel =
            match (&opts.channel, &git_ref) {
                (Some(channel), _) => channel.clone(),
                (None, Some(git_ref)) => channel_from_ref(git_ref).ok_or_else(|| {
                    Error::InvalidInput(format!(
                        "the ref `{git_ref}` has no dev channel: dev builds are made of branches \
                     (refs/heads/…) and pull requests (refs/pull/<N>/merge); pass --channel to \
                     name one"
                    ))
                })?,
                (None, None) => return Err(Error::InvalidInput(
                    "HEAD is detached and GITHUB_REF is not set, so there is no branch to take \
                     the dev channel from; pass --channel"
                        .into(),
                )),
            };

        let base = match &opts.dev_base {
            Some(base) => base.clone(),
            None if is_pull_request_channel(&channel) => PULL_REQUEST_BASE.to_owned(),
            None => {
                if git.is_shallow()? {
                    return Err(Error::InvalidInput(
                        "this is a shallow clone, so the release tags reachable from HEAD are \
                         not known and the base of the dev build cannot be computed; fetch the \
                         full history (`fetch-depth: 0` in actions/checkout, or `git fetch \
                         --unshallow --tags`) or pass --dev-base"
                            .into(),
                    ));
                }
                let releases = git.reachable_release_versions(opts.tag_prefix.as_deref())?;
                let highest = releases.iter().max();
                tracing::debug!(release = ?highest.map(ToString::to_string), "highest reachable release");
                next_patch(highest)
            }
        };

        let number = match &opts.build_number {
            Some(number) => number.clone(),
            None => build_number_from_time(git.head_commit_time()?)?,
        };

        let parts = DevVersion {
            base,
            channel,
            number,
            sha: sha[..7].to_owned(),
        };
        let version = format_dev_version(&parts).ok_or_else(|| {
            Error::InvalidInput(format!(
                "cannot form a dev build version from the base `{}`, the channel `{}`, the \
                 build number `{}` and the commit `{}`",
                parts.base, parts.channel, parts.number, parts.sha
            ))
        })?;
        Ok(DevBuild {
            version,
            channel: parts.channel,
            base: parts.base,
            number: parts.number,
            sha,
            git_ref,
        })
    }

    /// The `dev` field of `publish/init` for this build, with what `env` says about the
    /// CI run. Values the registry would refuse (they are informational) are left out.
    pub fn init(&self, env: &DevEnv) -> DevInit {
        let digits = |value: &String| {
            (1..=20).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_digit())
        };
        let git_ref = self.git_ref.clone().filter(|git_ref| {
            git_ref.starts_with("refs/")
                && git_ref.len() <= 255
                && git_ref.bytes().all(|b| (0x20..0x7f).contains(&b))
        });
        let repository = env.repository.clone().filter(|repository| {
            let part = |part: &str| {
                !part.is_empty()
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            };
            repository.len() <= 140
                && repository
                    .split_once('/')
                    .is_some_and(|(owner, repo)| part(owner) && part(repo))
        });
        DevInit {
            channel: self.channel.clone(),
            sha: self.sha.clone(),
            git_ref,
            repository,
            run_id: env.run_id.clone().filter(digits),
            run_attempt: env.run_attempt.clone().filter(digits),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::*;
    use crate::process::{CommandOutput, SystemRunner};
    use crate::test_env::EnvGuard;

    #[derive(Deserialize)]
    struct Fixtures {
        channels: Vec<ChannelVector>,
        versions: Vec<VersionVector>,
        refs: Vec<RefVector>,
    }

    #[derive(Deserialize)]
    struct ChannelVector {
        channel: String,
        valid: bool,
    }

    #[derive(Deserialize)]
    struct VersionVector {
        version: String,
        parsed: Option<ParsedVector>,
    }

    #[derive(Deserialize)]
    struct ParsedVector {
        base: String,
        channel: String,
        number: String,
        sha: String,
    }

    #[derive(Deserialize)]
    struct RefVector {
        #[serde(rename = "ref")]
        git_ref: String,
        channel: Option<String>,
    }

    /// The vectors shared with the Worker (`test/core/devbuild.fixtures.json` there).
    fn fixtures() -> Fixtures {
        serde_json::from_str(include_str!("../tests/fixtures/devbuild.fixtures.json")).unwrap()
    }

    #[test]
    fn channels_match_the_shared_vectors() {
        let fixtures = fixtures();
        assert!(fixtures.channels.len() > 20);
        for vector in &fixtures.channels {
            assert_eq!(
                is_valid_channel(&vector.channel),
                vector.valid,
                "channel {:?}",
                vector.channel
            );
            assert_eq!(validate_channel(&vector.channel).is_ok(), vector.valid);
        }
    }

    #[test]
    fn versions_match_the_shared_vectors() {
        let fixtures = fixtures();
        assert!(fixtures.versions.len() > 20);
        for vector in &fixtures.versions {
            let expected = vector.parsed.as_ref().map(|parsed| DevVersion {
                base: parsed.base.clone(),
                channel: parsed.channel.clone(),
                number: parsed.number.clone(),
                sha: parsed.sha.clone(),
            });
            let parsed = parse_dev_version(&vector.version);
            assert_eq!(parsed, expected, "version {:?}", vector.version);
            assert_eq!(is_dev_version(&vector.version), expected.is_some());
            if let Some(parts) = &parsed {
                assert_eq!(
                    format_dev_version(parts).as_deref(),
                    Some(vector.version.as_str())
                );
                // A dev build is a valid semver prerelease.
                assert!(semver::Version::parse(&vector.version).is_ok());
            }
        }
    }

    #[test]
    fn refs_match_the_shared_vectors() {
        let fixtures = fixtures();
        assert!(fixtures.refs.len() > 20);
        for vector in &fixtures.refs {
            let channel = channel_from_ref(&vector.git_ref);
            assert_eq!(channel, vector.channel, "ref {:?}", vector.git_ref);
            if let Some(channel) = &channel {
                assert!(is_valid_channel(channel), "{channel}");
            }
        }
    }

    #[test]
    fn format_refuses_invalid_parts() {
        let parts = |base: &str, channel: &str, number: &str, sha: &str| DevVersion {
            base: base.into(),
            channel: channel.into(),
            number: number.into(),
            sha: sha.into(),
        };
        assert_eq!(
            format_dev_version(&parts("1.4.3", "main", "20261223101502", "3f2a1bc")).as_deref(),
            Some("1.4.3-alpha.0.main.20261223101502.g3f2a1bc")
        );
        assert_eq!(
            format_dev_version(&parts("1.4", "main", "1", "3f2a1bc")),
            None
        );
        assert_eq!(
            format_dev_version(&parts("1.4.3", "latest", "1", "3f2a1bc")),
            None
        );
        assert_eq!(
            format_dev_version(&parts("1.4.3", "main", "01", "3f2a1bc")),
            None
        );
        assert_eq!(
            format_dev_version(&parts("1.4.3", "main", "1", "3F2A1BC")),
            None
        );
        assert_eq!(
            format_dev_version(&parts("1.4.3", "main", "1", "3f2a1bc0")),
            None
        );
        // Parts that only read as valid together with their neighbours.
        assert_eq!(
            format_dev_version(&parts("1.4.3-alpha.0.x.1.g1234567", "main", "1", "3f2a1bc")),
            None
        );
        assert_eq!(
            format_dev_version(&parts("1.4.3", "main.1", "1", "3f2a1bc")),
            None
        );
    }

    #[test]
    fn next_patch_follows_the_release() {
        let version = |text: &str| semver::Version::parse(text).unwrap();
        assert_eq!(next_patch(Some(&version("1.4.2"))), "1.4.3");
        assert_eq!(next_patch(Some(&version("0.0.0"))), "0.0.1");
        assert_eq!(next_patch(Some(&version("2.0.9"))), "2.0.10");
        assert_eq!(next_patch(None), "0.0.1");
    }

    #[test]
    fn build_numbers_are_the_commit_time_in_utc() {
        assert_eq!(
            build_number_from_time(1_798_020_902).unwrap(),
            "20261223101502"
        );
        assert_eq!(build_number_from_time(0).unwrap(), "19700101000000");
        assert!(is_valid_build_number(
            &build_number_from_time(1_798_020_902).unwrap()
        ));
        assert!(build_number_from_time(i64::MAX).is_err());
        assert!(is_valid_build_number("0"));
        assert!(is_valid_build_number("999999999999999"));
        assert!(!is_valid_build_number("1000000000000000"));
        assert!(!is_valid_build_number("007"));
        assert!(!is_valid_build_number(""));
        assert!(!is_valid_build_number("-1"));
    }

    #[test]
    fn the_environment_is_read_from_the_github_variables() {
        let _guard = EnvGuard::set(&[
            ("GITHUB_REF", Some("refs/pull/7/merge")),
            ("GITHUB_SHA", Some("")),
            ("GITHUB_REPOSITORY", Some("acme/sdk")),
            ("GITHUB_RUN_ID", Some("123")),
            ("GITHUB_RUN_ATTEMPT", None),
        ]);
        assert_eq!(
            DevEnv::from_process(),
            DevEnv {
                git_ref: Some("refs/pull/7/merge".into()),
                sha: None,
                repository: Some("acme/sdk".into()),
                run_id: Some("123".into()),
                run_attempt: None,
            }
        );
    }

    /// A temporary repository driven by the real `git`. Nothing here reads the
    /// `GITHUB_*` variables of the process: the environment is passed as a [`DevEnv`].
    struct TempRepo(tempfile::TempDir);

    impl TempRepo {
        fn new() -> Self {
            let repo = TempRepo(tempfile::tempdir().unwrap());
            repo.git(&["init", "-q", "-b", "main"]);
            repo
        }

        fn path(&self) -> &Path {
            self.0.path()
        }

        fn git(&self, args: &[&str]) {
            let status = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
                .args(args)
                .current_dir(self.path())
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env("GIT_COMMITTER_DATE", "2026-12-23T10:15:02Z")
                .env("GIT_AUTHOR_DATE", "2026-12-20T08:00:00Z")
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        }

        fn commit(&self, message: &str) {
            self.git(&["commit", "-q", "--allow-empty", "-m", message]);
        }

        fn sha(&self) -> String {
            Git::new(&SystemRunner, self.path()).head_sha().unwrap()
        }

        fn resolve(&self, opts: &DevOptions, env: &DevEnv) -> Result<DevBuild> {
            DevBuild::resolve(&SystemRunner, self.path(), opts, env)
        }
    }

    fn github(git_ref: &str) -> DevEnv {
        DevEnv {
            git_ref: Some(git_ref.into()),
            ..DevEnv::default()
        }
    }

    #[test]
    fn a_branch_build_follows_the_highest_reachable_release() {
        let repo = TempRepo::new();
        repo.commit("one");
        repo.git(&["tag", "v1.4.2"]);
        repo.git(&["tag", "v1.3.9"]);
        repo.git(&["tag", "sdk/v0.2.0"]);
        repo.commit("two");
        // A prerelease tag and a release on another branch do not count.
        repo.git(&["tag", "v1.5.0-rc.1"]);
        repo.git(&["checkout", "-q", "-b", "side"]);
        repo.commit("three");
        repo.git(&["tag", "v2.0.0"]);
        repo.git(&["checkout", "-q", "main"]);

        let build = repo
            .resolve(&DevOptions::default(), &DevEnv::default())
            .unwrap();
        let sha = repo.sha();
        assert_eq!(
            build,
            DevBuild {
                version: format!("1.4.3-alpha.0.main.20261223101502.g{}", &sha[..7]),
                channel: "main".into(),
                base: "1.4.3".into(),
                number: "20261223101502".into(),
                sha: sha.clone(),
                git_ref: Some("refs/heads/main".into()),
            }
        );
        assert_eq!(parse_dev_version(&build.version).unwrap().channel, "main");

        let with_prefix = DevOptions {
            tag_prefix: Some("sdk/v".into()),
            ..DevOptions::default()
        };
        assert_eq!(
            repo.resolve(&with_prefix, &DevEnv::default()).unwrap().base,
            "0.2.1"
        );
        let unknown_prefix = DevOptions {
            tag_prefix: Some("api/v".into()),
            ..DevOptions::default()
        };
        assert_eq!(
            repo.resolve(&unknown_prefix, &DevEnv::default())
                .unwrap()
                .base,
            "0.0.1"
        );

        repo.git(&["checkout", "-q", "side"]);
        let side = repo
            .resolve(&DevOptions::default(), &DevEnv::default())
            .unwrap();
        assert_eq!(side.base, "2.0.1");
        assert_eq!(side.channel, "side");
    }

    #[test]
    fn a_repository_without_release_tags_starts_at_0_0_1() {
        let repo = TempRepo::new();
        repo.commit("one");
        repo.git(&["tag", "nightly"]);
        repo.git(&["tag", "v1.0.0-beta.1"]);
        let build = repo
            .resolve(&DevOptions::default(), &DevEnv::default())
            .unwrap();
        assert_eq!(build.base, "0.0.1");
        assert!(build.version.starts_with("0.0.1-alpha.0.main."));
    }

    #[test]
    fn a_pull_request_build_has_the_base_0_0_0() {
        let repo = TempRepo::new();
        repo.commit("one");
        repo.git(&["tag", "v1.4.2"]);
        let build = repo
            .resolve(&DevOptions::default(), &github("refs/pull/123/merge"))
            .unwrap();
        assert_eq!(build.channel, "pr-123");
        assert_eq!(build.base, "0.0.0");
        assert_eq!(build.git_ref.as_deref(), Some("refs/pull/123/merge"));
        assert!(build
            .version
            .starts_with("0.0.0-alpha.0.pr-123.20261223101502.g"));

        // An explicit pull request channel behaves the same.
        let explicit = DevOptions {
            channel: Some("pr-9".into()),
            ..DevOptions::default()
        };
        assert_eq!(
            repo.resolve(&explicit, &DevEnv::default()).unwrap().base,
            "0.0.0"
        );
    }

    #[test]
    fn options_override_what_git_and_the_environment_say() {
        let repo = TempRepo::new();
        repo.commit("one");
        repo.git(&["tag", "v1.4.2"]);
        repo.git(&["checkout", "-q", "-b", "feature/login"]);

        // Without anything: the branch.
        let build = repo
            .resolve(&DevOptions::default(), &DevEnv::default())
            .unwrap();
        assert_eq!(build.channel, "b-feature-login-3de6205b");
        assert_eq!(build.git_ref.as_deref(), Some("refs/heads/feature/login"));

        // GITHUB_REF wins over the branch.
        let build = repo
            .resolve(&DevOptions::default(), &github("refs/heads/develop"))
            .unwrap();
        assert_eq!(build.channel, "develop");
        assert_eq!(build.git_ref.as_deref(), Some("refs/heads/develop"));

        // --channel wins over GITHUB_REF, which is still the ref of the build.
        let opts = DevOptions {
            channel: Some("nightly".into()),
            dev_base: Some("3.0.0".into()),
            build_number: Some("42".into()),
            tag_prefix: None,
        };
        let build = repo.resolve(&opts, &github("refs/heads/develop")).unwrap();
        let sha = repo.sha();
        assert_eq!(
            build.version,
            format!("3.0.0-alpha.0.nightly.42.g{}", &sha[..7])
        );
        assert_eq!(build.git_ref.as_deref(), Some("refs/heads/develop"));

        // --dev-base also overrides the base of a pull request.
        let opts = DevOptions {
            dev_base: Some("3.0.0".into()),
            ..DevOptions::default()
        };
        let build = repo.resolve(&opts, &github("refs/pull/5/head")).unwrap();
        assert_eq!(
            (build.channel.as_str(), build.base.as_str()),
            ("pr-5", "3.0.0")
        );
    }

    #[test]
    fn invalid_options_are_refused() {
        let repo = TempRepo::new();
        repo.commit("one");
        let refused = |opts: DevOptions, needle: &str| {
            let err = repo.resolve(&opts, &DevEnv::default()).unwrap_err();
            assert!(err.to_string().contains(needle), "{err}");
        };
        for channel in ["Main", "latest", "a.b", "x-", ""] {
            refused(
                DevOptions {
                    channel: Some(channel.into()),
                    ..DevOptions::default()
                },
                "invalid dev channel",
            );
        }
        for base in ["1.2", "1.2.3-beta.1", "v1.2.3", "1.2.03", "1.2.3+b"] {
            refused(
                DevOptions {
                    dev_base: Some(base.into()),
                    ..DevOptions::default()
                },
                "invalid --dev-base",
            );
        }
        for number in ["01", "1000000000000000", "x", "-1", ""] {
            refused(
                DevOptions {
                    build_number: Some(number.into()),
                    ..DevOptions::default()
                },
                "invalid --build-number",
            );
        }
    }

    #[test]
    fn a_detached_head_needs_a_ref_or_a_channel() {
        let repo = TempRepo::new();
        repo.commit("one");
        repo.git(&["checkout", "-q", "--detach"]);
        let err = repo
            .resolve(&DevOptions::default(), &DevEnv::default())
            .unwrap_err();
        assert!(err.to_string().contains("HEAD is detached"), "{err}");
        assert!(err.to_string().contains("--channel"), "{err}");

        let build = repo
            .resolve(&DevOptions::default(), &github("refs/heads/main"))
            .unwrap();
        assert_eq!(build.channel, "main");

        let explicit = DevOptions {
            channel: Some("main".into()),
            ..DevOptions::default()
        };
        let build = repo.resolve(&explicit, &DevEnv::default()).unwrap();
        assert_eq!(build.channel, "main");
        assert_eq!(build.git_ref, None);
    }

    #[test]
    fn a_ref_without_a_channel_is_refused() {
        let repo = TempRepo::new();
        repo.commit("one");
        let err = repo
            .resolve(&DevOptions::default(), &github("refs/tags/v1.0.0"))
            .unwrap_err();
        assert!(err.to_string().contains("has no dev channel"), "{err}");
    }

    #[test]
    fn head_must_be_the_commit_of_the_workflow() {
        let repo = TempRepo::new();
        repo.commit("one");
        let sha = repo.sha();
        let env = |sha: &str| DevEnv {
            sha: Some(sha.into()),
            ..DevEnv::default()
        };
        assert!(repo.resolve(&DevOptions::default(), &env(&sha)).is_ok());
        let other = "0123456789abcdef0123456789abcdef01234567";
        let err = repo
            .resolve(&DevOptions::default(), &env(other))
            .unwrap_err();
        assert!(err.to_string().contains("GITHUB_SHA"), "{err}");
        assert!(err.to_string().contains(other), "{err}");
    }

    #[test]
    fn a_shallow_clone_needs_the_full_history_or_a_base() {
        let origin = TempRepo::new();
        origin.commit("one");
        origin.git(&["tag", "v1.4.2"]);
        origin.commit("two");
        let clone = tempfile::tempdir().unwrap();
        let url = format!("file://{}", origin.path().display());
        origin.git(&[
            "clone",
            "-q",
            "--depth",
            "1",
            &url,
            clone.path().to_str().unwrap(),
        ]);
        let resolve = |opts: &DevOptions, env: &DevEnv| {
            DevBuild::resolve(&SystemRunner, clone.path(), opts, env)
        };

        let err = resolve(&DevOptions::default(), &DevEnv::default()).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("shallow clone"), "{message}");
        assert!(message.contains("fetch-depth: 0"), "{message}");
        assert!(message.contains("--dev-base"), "{message}");

        let with_base = DevOptions {
            dev_base: Some("1.4.3".into()),
            ..DevOptions::default()
        };
        assert_eq!(
            resolve(&with_base, &DevEnv::default()).unwrap().base,
            "1.4.3"
        );
        // A pull request build needs no tags.
        assert_eq!(
            resolve(&DevOptions::default(), &github("refs/pull/3/merge"))
                .unwrap()
                .base,
            "0.0.0"
        );
    }

    /// Answers every `git` call with a failure, as outside a repository.
    struct NoRepo;

    impl CommandRunner for NoRepo {
        fn run(&self, _program: &str, _args: &[&str], _cwd: &Path) -> Result<CommandOutput> {
            Ok(CommandOutput::failure(128, "fatal: not a git repository"))
        }
    }

    #[test]
    fn a_dev_build_needs_a_git_repository() {
        let err = DevBuild::resolve(
            &NoRepo,
            Path::new("."),
            &DevOptions::default(),
            &DevEnv::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("not inside a git"), "{err}");
    }

    #[test]
    fn the_init_field_carries_the_run_and_drops_what_the_registry_refuses() {
        let build = DevBuild {
            version: "1.4.3-alpha.0.main.20261223101502.g3f2a1bc".into(),
            channel: "main".into(),
            base: "1.4.3".into(),
            number: "20261223101502".into(),
            sha: "3f2a1bc0d5e6f708192a3b4c5d6e7f8091a2b3c4".into(),
            git_ref: Some("refs/heads/main".into()),
        };
        let env = DevEnv {
            git_ref: Some("refs/heads/main".into()),
            sha: None,
            repository: Some("acme/sdk".into()),
            run_id: Some("12345678901".into()),
            run_attempt: Some("1".into()),
        };
        assert_eq!(
            build.init(&env),
            DevInit {
                channel: "main".into(),
                sha: "3f2a1bc0d5e6f708192a3b4c5d6e7f8091a2b3c4".into(),
                git_ref: Some("refs/heads/main".into()),
                repository: Some("acme/sdk".into()),
                run_id: Some("12345678901".into()),
                run_attempt: Some("1".into()),
            }
        );

        let odd = DevEnv {
            repository: Some("not a repository".into()),
            run_id: Some("run-7".into()),
            run_attempt: Some("123456789012345678901".into()),
            ..DevEnv::default()
        };
        let odd_build = DevBuild {
            git_ref: Some("refs/heads/zażółć".into()),
            ..build.clone()
        };
        assert_eq!(
            odd_build.init(&odd),
            DevInit {
                channel: "main".into(),
                sha: build.sha.clone(),
                git_ref: None,
                repository: None,
                run_id: None,
                run_attempt: None,
            }
        );
    }
}
