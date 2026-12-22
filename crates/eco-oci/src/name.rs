//! Names of repositories, versions and tags (`docs/api.md` 5.2, 6.4 and 14.2;
//! `docs/spec.md`, "OCI module"). The registry applies the same rules; checking them here
//! gives a clear message before anything is read or sent.

use sreg_core::Error;

use crate::referrer::{cosign_subject, is_reserved};

/// Longest repository name.
const MAX_REPOSITORY_LENGTH: usize = 214;

/// Longest tag or version name.
const MAX_TAG_LENGTH: usize = 128;

const UNTAGGED_PREFIX: &str = "untagged-sha256-";

fn invalid(message: String) -> Error {
    Error::InvalidInput(message)
}

/// `<repo>[:<tag>]` as typed on the command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reference {
    /// Repository name.
    pub repository: String,
    /// What follows the `:`, if anything.
    pub tag: Option<String>,
}

impl Reference {
    /// Parses `<repo>[:<tag>]` and checks the repository name.
    pub fn parse(text: &str) -> Result<Self, Error> {
        if text.contains('@') {
            return Err(invalid(format!(
                "invalid target `{text}`: expected <repo>[:<tag>], without a digest"
            )));
        }
        // A `/` after the last `:` means that the `:` belongs to a host and port.
        let (repository, tag) = match text.rsplit_once(':') {
            Some((repository, tag)) if !tag.contains('/') => (repository, Some(tag)),
            _ => (text, None),
        };
        validate_repository(repository)?;
        if tag == Some("") {
            return Err(invalid(format!(
                "invalid target `{text}`: the tag after `:` is empty"
            )));
        }
        Ok(Reference {
            repository: repository.to_owned(),
            tag: tag.map(str::to_owned),
        })
    }
}

/// What an image is published as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// Repository name.
    pub repository: String,
    /// The version name; `None` for an untagged version, which is named after the digest of
    /// the image.
    pub version: Option<String>,
    /// Manual tags to point at the version, without duplicates.
    pub tags: Vec<String>,
}

impl Target {
    /// Combines `<repo>[:<tag>]` with `--version` and `--tag`.
    ///
    /// A semver-like tag after the `:` is the version, the name of an automatic tag is
    /// refused, and any other name is a manual tag; the name of a cosign artifact is a
    /// version, too. Without a version the image becomes an untagged version. That neither a
    /// version nor a tag is given is not an error here, because an artifact attached to an
    /// image has neither ([`version_name`](crate::referrer::version_name)).
    pub fn resolve(
        reference: &Reference,
        version: Option<&str>,
        tags: &[String],
    ) -> Result<Self, Error> {
        let mut version = version.map(str::to_owned);
        let mut names: Vec<&str> = Vec::new();
        if let Some(tag) = reference.tag.as_deref() {
            if is_automatic_tag(tag) {
                return Err(invalid(format!(
                    "`{tag}` is an automatic tag: the registry computes it from the published \
                     versions, so it cannot be set; publish to `{}` with --version <VERSION>, \
                     for example --version 1.4.2",
                    reference.repository
                )));
            }
            if !is_semver_like(tag) && cosign_subject(tag).is_none() {
                names.push(tag);
            } else if version.as_deref().is_some_and(|version| version != tag) {
                return Err(invalid(format!(
                    "`:{tag}` and --version {} name different versions",
                    version.unwrap_or_default()
                )));
            } else {
                version = Some(tag.to_owned());
            }
        }
        if let Some(version) = &version {
            validate_version(version)?;
        }

        names.extend(tags.iter().map(String::as_str));
        let mut unique: Vec<String> = Vec::new();
        for tag in names {
            validate_tag(tag)?;
            if version.as_deref() == Some(tag) {
                return Err(invalid(format!(
                    "`{tag}` cannot be both the version and a tag of it"
                )));
            }
            if !unique.iter().any(|known| known == tag) {
                unique.push(tag.to_owned());
            }
        }
        Ok(Target {
            repository: reference.repository.clone(),
            version,
            tags: unique,
        })
    }
}

/// Checks a repository name: `/`-separated segments of `[a-z0-9]+` joined by `.`, `_` or
/// dashes, at most 214 characters. `__` is not a separator.
pub fn validate_repository(name: &str) -> Result<(), Error> {
    if name.len() <= MAX_REPOSITORY_LENGTH && name.split('/').all(is_repository_segment) {
        return Ok(());
    }
    Err(invalid(format!(
        "invalid repository name `{name}`; expected lower-case segments separated by `/`, of \
         letters and digits joined by `.`, `_` or `-` (not `__`), at most \
         {MAX_REPOSITORY_LENGTH} characters, without the host of the registry"
    )))
}

fn is_repository_segment(segment: &str) -> bool {
    let alphanumeric = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    // Between two alphanumeric runs there is nothing (inside a run), `.`, `_` or dashes.
    segment.starts_with(alphanumeric)
        && segment.ends_with(alphanumeric)
        && segment
            .split(alphanumeric)
            .all(|gap| matches!(gap, "" | "." | "_") || gap.bytes().all(|b| b == b'-'))
}

/// Checks a name that is to be a version: tag syntax, and not reserved, except that a cosign
/// artifact has the name cosign gave it.
pub fn validate_version(version: &str) -> Result<(), Error> {
    check_syntax("version", version)?;
    if is_reserved(version) && cosign_subject(version).is_none() {
        return Err(invalid(format!(
            "`{version}` cannot be a version: the name is reserved for cosign artifacts, which are \
             named sha256-<64 hex digits> with .sig, .att or .sbom"
        )));
    }
    if is_automatic_tag(version) {
        return Err(invalid(format!(
            "`{version}` cannot be a version: it is an automatic tag, which the registry \
             computes; use a full version such as 1.4.2"
        )));
    }
    if version.starts_with(UNTAGGED_PREFIX) {
        return Err(invalid(format!(
            "`{version}` cannot be a version: `{UNTAGGED_PREFIX}…` is reserved; to publish an \
             untagged version pass only --tag"
        )));
    }
    Ok(())
}

/// Checks a name that is to be a manual tag: tag syntax, not semver-like and not reserved.
pub fn validate_tag(tag: &str) -> Result<(), Error> {
    check_syntax("tag", tag)?;
    let reason = if is_reserved(tag) {
        "the name is reserved for cosign artifacts"
    } else if is_automatic_tag(tag) {
        "the registry computes this tag from the published versions"
    } else if is_semver_like(tag) {
        "a name like this is a version, which never moves; publish it with --version"
    } else if tag.starts_with(UNTAGGED_PREFIX) {
        "the name is reserved for untagged versions"
    } else {
        return Ok(());
    };
    Err(invalid(format!("`{tag}` cannot be a manual tag: {reason}")))
}

/// Checks the syntax only, for the name of a version that exists.
pub fn check_syntax(what: &str, name: &str) -> Result<(), Error> {
    let valid = name.len() <= MAX_TAG_LENGTH
        && !name.starts_with(['.', '-'])
        && !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if valid {
        return Ok(());
    }
    Err(invalid(format!(
        "invalid {what} `{name}`; expected at most {MAX_TAG_LENGTH} letters, digits, `.`, `_` \
         and `-`, not starting with `.` or `-`"
    )))
}

/// The name of the untagged version of an image, from its root digest without `sha256:`.
pub fn untagged_version(hex: &str) -> String {
    format!("{UNTAGGED_PREFIX}{hex}")
}

/// The root digest an untagged version is named after.
pub fn untagged_digest(version: &str) -> Option<String> {
    version
        .strip_prefix(UNTAGGED_PREFIX)
        .filter(|hex| is_sha256_hex(hex))
        .map(|hex| format!("sha256:{hex}"))
}

/// Whether `text` is `sha256:<64 lower-case hex>`.
pub fn is_digest(text: &str) -> bool {
    text.strip_prefix("sha256:").is_some_and(is_sha256_hex)
}

pub(crate) fn is_sha256_hex(text: &str) -> bool {
    text.len() == 64 && is_hex(text)
}

pub(crate) fn is_hex(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Whether the registry computes this tag: `latest`, `N`, `N.M`, `vN`, `vN.M`.
pub fn is_automatic_tag(name: &str) -> bool {
    let line = name.strip_prefix('v').unwrap_or(name);
    let mut parts = line.splitn(2, '.');
    name == "latest" || parts.all(is_number)
}

/// Whether a name has the form `v?MAJOR.MINOR.PATCH(-pre)?(_build)?`, with semver's rules.
pub fn is_semver_like(name: &str) -> bool {
    let name = name.strip_prefix('v').unwrap_or(name);
    // Neither the numbers nor a prerelease contain `_`.
    let (rest, build) = match name.split_once('_') {
        Some((rest, build)) => (rest, Some(build)),
        None => (name, None),
    };
    let (release, prerelease) = match rest.split_once('-') {
        Some((release, prerelease)) => (release, Some(prerelease)),
        None => (rest, None),
    };
    let numbers: Vec<&str> = release.split('.').collect();
    let identifier =
        |id: &str| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    numbers.len() == 3
        && numbers.into_iter().all(is_number)
        && prerelease.is_none_or(|pre| {
            pre.split('.').all(|id| {
                identifier(id) && (is_number(id) || !id.bytes().all(|b| b.is_ascii_digit()))
            })
        })
        && build.is_none_or(|build| build.split('.').all(identifier))
}

/// A decimal number without leading zeros.
fn is_number(text: &str) -> bool {
    !text.is_empty()
        && text.bytes().all(|b| b.is_ascii_digit())
        && (text == "0" || !text.starts_with('0'))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEX: &str = "05b3abf2579a5eb66403cd78be557fd860633a1fe2103c7642030defe32c657f";

    fn resolve(target: &str, version: Option<&str>, tags: &[&str]) -> Result<Target, String> {
        let tags: Vec<String> = tags.iter().map(|tag| (*tag).to_owned()).collect();
        Reference::parse(target)
            .and_then(|reference| Target::resolve(&reference, version, &tags))
            .map_err(|err| err.to_string())
    }

    #[test]
    fn a_target_names_a_version_or_manual_tags() {
        // Target, --version, --tag -> version, tags.
        type Case<'a> = (
            &'a str,
            Option<&'a str>,
            &'a [&'a str],
            Option<&'a str>,
            &'a [&'a str],
        );
        let signature = format!("sha256-{HEX}.sig");
        let cosign_target = format!("acme/api:{signature}");
        let cases: &[Case] = &[
            ("acme/api:1.4.2", None, &[], Some("1.4.2"), &[]),
            ("acme/api:v1.4.2", None, &[], Some("v1.4.2"), &[]),
            (
                "acme/api:1.4.2-alpine",
                None,
                &[],
                Some("1.4.2-alpine"),
                &[],
            ),
            ("acme/api:1.4.2_5", None, &[], Some("1.4.2_5"), &[]),
            ("acme/api:1.4.2", Some("1.4.2"), &[], Some("1.4.2"), &[]),
            ("acme/api:1.4.2", None, &["prod"], Some("1.4.2"), &["prod"]),
            ("acme/api:stable", None, &[], None, &["stable"]),
            ("acme/api:01.2.3", None, &[], None, &["01.2.3"]),
            ("acme/api:1.2.3.4", None, &[], None, &["1.2.3.4"]),
            (
                "acme/api:stable",
                None,
                &["prod", "stable"],
                None,
                &["stable", "prod"],
            ),
            (
                "acme/api:stable",
                Some("1.4.2"),
                &[],
                Some("1.4.2"),
                &["stable"],
            ),
            (
                "acme/api",
                Some("main-abc123"),
                &["edge"],
                Some("main-abc123"),
                &["edge"],
            ),
            ("acme/api", None, &["edge"], None, &["edge"]),
            ("acme/api", None, &[], None, &[]),
            (&cosign_target, None, &[], Some(&signature), &[]),
            ("acme/api", Some(&signature), &[], Some(&signature), &[]),
        ];
        for (target, version, tags, expected, expected_tags) in cases {
            let resolved = resolve(target, *version, tags).unwrap();
            assert_eq!(resolved.repository, "acme/api", "{target}");
            assert_eq!(resolved.version.as_deref(), *expected, "{target}");
            assert_eq!(resolved.tags, *expected_tags, "{target}");
        }
    }

    #[test]
    fn names_that_cannot_be_used_are_refused_with_the_reason() {
        let untagged = untagged_version(HEX);
        let signature = format!("sha256-{HEX}.sig");
        let by_digest = format!("acme/api@sha256:{HEX}");
        let fallback = format!("sha256-{HEX}");
        let cases: &[(&str, Option<&str>, &[&str], &str)] = &[
            ("acme/api:latest", None, &[], "--version <VERSION>"),
            ("acme/api:latest", Some("1.4.2"), &[], "automatic tag"),
            ("acme/api:1", None, &[], "--version <VERSION>"),
            ("acme/api:1.4", None, &[], "--version <VERSION>"),
            ("acme/api:v1", None, &[], "--version <VERSION>"),
            ("acme/api:v1.4", None, &[], "--version <VERSION>"),
            ("acme/api:", None, &[], "is empty"),
            ("acme/api:1.4.2", Some("1.4.3"), &[], "different versions"),
            ("acme/api", Some("latest"), &[], "cannot be a version"),
            ("acme/api", Some("1.4"), &[], "cannot be a version"),
            ("acme/api", Some(&untagged), &[], "reserved"),
            ("acme/api", Some("a b"), &[], "invalid version"),
            ("acme/api", Some("1.0.0+5"), &[], "invalid version"),
            (
                "acme/api",
                Some("1.0.0"),
                &["latest"],
                "cannot be a manual tag",
            ),
            ("acme/api", Some("1.0.0"), &["1.4.2"], "--version"),
            ("acme/api", Some("1.0.0"), &[&untagged], "reserved"),
            ("acme/api", Some("1.0.0"), &["-x"], "invalid tag"),
            (
                "acme/api",
                Some("main"),
                &["main"],
                "both the version and a tag",
            ),
            (
                "acme/api:main",
                Some("main"),
                &[],
                "both the version and a tag",
            ),
            ("acme/api", Some(&fallback), &[], "reserved for cosign"),
            (
                "acme/api",
                Some("sha256-ab.sig"),
                &[],
                "reserved for cosign",
            ),
            (
                "acme/api",
                Some("1.0.0"),
                &[&signature],
                "reserved for cosign",
            ),
            (&by_digest, None, &[], "without a digest"),
            ("Acme/api:1.0.0", None, &[], "invalid repository name"),
            (
                "localhost:5000/acme/api",
                None,
                &[],
                "invalid repository name",
            ),
        ];
        for (target, version, tags, expected) in cases {
            let err = resolve(target, *version, tags).unwrap_err();
            assert!(
                err.contains(expected),
                "{target} {version:?} {tags:?}: {err}"
            );
        }
    }

    #[test]
    fn semver_like_names_follow_the_registry() {
        for name in [
            "1.4.2",
            "v1.4.2",
            "0.0.0",
            "1.4.2-rc.1",
            "1.4.2-0a",
            "1.4.2--",
            "1.4.2_20261220",
            "1.4.2-rc.1_a.05",
            "123456789012345678901234567890.0.1",
        ] {
            assert!(is_semver_like(name), "{name}");
        }
        for name in [
            "1",
            "1.4",
            "01.4.2",
            "1.4.2-",
            "1.4.2-01",
            "1.4.2-a..b",
            "1.4.2_",
            "1.4.2_a_b",
            "vv1.4.2",
            "V1.4.2",
            "1.4.2.1",
            "latest",
            "",
        ] {
            assert!(!is_semver_like(name), "{name}");
        }
    }

    #[test]
    fn automatic_tags_follow_the_registry() {
        for name in ["latest", "0", "1", "1.4", "v1", "v1.4", "10.20"] {
            assert!(is_automatic_tag(name), "{name}");
        }
        for name in [
            "01", "1.", "v", "1.4.2", "1.x", "Latest", "vlatest", "stable", "",
        ] {
            assert!(!is_automatic_tag(name), "{name}");
        }
    }

    #[test]
    fn repository_names_follow_the_registry() {
        let longest = "a".repeat(214);
        for name in ["api", "acme/api", "acme/team/a.b_c--d/api", "0", &longest] {
            assert!(validate_repository(name).is_ok(), "{name}");
        }
        let too_long = "a".repeat(215);
        for name in [
            "",
            "/",
            "acme/",
            "/acme",
            "acme//api",
            "Acme",
            "acme__api",
            "a..b",
            "a.-b",
            "-a",
            "a-",
            "a_",
            "a b",
            "é",
            &too_long,
        ] {
            assert!(validate_repository(name).is_err(), "{name}");
        }
    }

    #[test]
    fn an_untagged_version_carries_its_digest() {
        let version = untagged_version(HEX);
        assert_eq!(untagged_digest(&version), Some(format!("sha256:{HEX}")));
        assert_eq!(untagged_digest("untagged-sha256-ab"), None);
        assert_eq!(untagged_digest("1.4.2"), None);
    }
}
