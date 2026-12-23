//! References to images in other registries, as container tools write them.

use sreg_core::Error;
use url::{Host, Url};

use crate::name::{check_syntax, is_digest};

/// The host that serves the images of Docker Hub.
const DOCKER_HUB_API: &str = "registry-1.docker.io";

/// `[<host>/]<repository>[:<tag>][@<digest>]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageReference {
    /// The registry as a user names it, `docker.io` for Docker Hub.
    pub registry: String,
    /// The repository, for an official image of Docker Hub with `library/`.
    pub repository: String,
    /// The digest if there is one, otherwise the tag, by default `latest`.
    pub reference: String,
}

fn invalid(text: &str, reason: &str) -> Error {
    Error::InvalidInput(format!("invalid image reference `{text}`: {reason}"))
}

impl ImageReference {
    /// Parses a reference by the rules of `docker pull`: without a host it is one of
    /// Docker Hub. A leading `docker://` or `oci://` is allowed.
    pub fn parse(text: &str) -> Result<Self, Error> {
        let bare = ["docker://", "oci://"]
            .iter()
            .find_map(|scheme| text.strip_prefix(scheme))
            .unwrap_or(text);
        if bare.contains("://") {
            return Err(invalid(
                text,
                "expected <host>/<repository>:<tag>, not a URL",
            ));
        }
        let (named, digest) = match bare.split_once('@') {
            Some((named, digest)) if is_digest(digest) => (named, Some(digest)),
            Some(_) => return Err(invalid(text, "expected @sha256:<64 hex digits>")),
            None => (bare, None),
        };
        let (host, path) = match named.split_once('/') {
            Some((host, path)) if host.contains(['.', ':']) || host == "localhost" => {
                (Some(host), path)
            }
            _ => (None, named),
        };
        let (repository, tag) = match path.rsplit_once(':') {
            Some((repository, tag)) => (repository, Some(tag)),
            None => (path, None),
        };
        if let Some(tag) = tag {
            check_syntax("tag", tag)?;
        }
        let part = |part: &str| {
            let alphanumeric = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
            part.starts_with(alphanumeric)
                && part.ends_with(alphanumeric)
                && part.chars().all(|c| alphanumeric(c) || "._-".contains(c))
        };
        if !repository.split('/').all(part) {
            return Err(invalid(
                text,
                "a repository has lower-case parts of letters, digits, `.`, `_` and `-`",
            ));
        }

        let registry = match host {
            None | Some("docker.io" | "index.docker.io" | DOCKER_HUB_API) => "docker.io",
            Some(host) => host,
        };
        let repository = if registry == "docker.io" && !repository.contains('/') {
            format!("library/{repository}")
        } else {
            repository.to_owned()
        };
        let reference = ImageReference {
            registry: registry.to_owned(),
            repository,
            reference: digest.or(tag).unwrap_or("latest").to_owned(),
        };
        reference
            .base_url(false)
            .ok_or_else(|| invalid(text, "the host of the registry is not valid"))?;
        Ok(reference)
    }

    /// The URL of the registry, with `http` when asked for or on this machine; `None` when
    /// the host is not one.
    pub(crate) fn base_url(&self, plain_http: bool) -> Option<Url> {
        let host = match self.registry.as_str() {
            "docker.io" => DOCKER_HUB_API,
            host => host,
        };
        let mut url = Url::parse(&format!("https://{host}/")).ok()?;
        let only_host = url.path() == "/"
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none();
        if !only_host {
            return None;
        }
        let local = match url.host()? {
            Host::Domain(name) => name == "localhost",
            Host::Ipv4(address) => address.is_loopback(),
            Host::Ipv6(address) => address.is_loopback(),
        };
        if plain_http || local {
            url = Url::parse(&format!("http://{host}/")).ok()?;
        }
        Some(url)
    }
}

impl std::fmt::Display for ImageReference {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let separator = if is_digest(&self.reference) { '@' } else { ':' };
        write!(
            f,
            "{}/{}{separator}{}",
            self.registry, self.repository, self.reference
        )
    }
}

/// A platform as `<os>/<architecture>[/<variant>]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Platform(String);

impl Platform {
    /// Parses a platform.
    pub fn parse(text: &str) -> Result<Self, Error> {
        let parts: Vec<&str> = text.split('/').collect();
        let valid = |part: &&str| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        };
        if !(2..=3).contains(&parts.len()) || !parts.iter().all(valid) {
            return Err(Error::InvalidInput(format!(
                "invalid platform `{text}`; expected <os>/<architecture>[/<variant>], for \
                 example linux/arm64"
            )));
        }
        Ok(Platform(normalised(text).to_owned()))
    }

    /// Whether `other` is this platform; without a variant any one matches.
    pub(crate) fn matches(&self, other: &str) -> bool {
        let other = normalised(other);
        other == self.0
            || (self.0.matches('/').count() == 1
                && other
                    .strip_prefix(&self.0)
                    .is_some_and(|rest| rest.starts_with('/')))
    }
}

impl std::fmt::Display for Platform {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// `v8` is the only variant of `arm64` in use, and most images leave it out.
fn normalised(platform: &str) -> &str {
    platform
        .strip_suffix("/v8")
        .filter(|rest| rest.ends_with("/arm64"))
        .unwrap_or(platform)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references_are_read_as_docker_reads_them() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let pinned = format!("ghcr.io/acme/api:1.4.2@{digest}");
        for (text, registry, repository, reference) in [
            ("alpine", "docker.io", "library/alpine", "latest"),
            ("alpine:3.22", "docker.io", "library/alpine", "3.22"),
            ("bitnami/redis:8", "docker.io", "bitnami/redis", "8"),
            ("docker.io/alpine", "docker.io", "library/alpine", "latest"),
            ("index.docker.io/a/b:1", "docker.io", "a/b", "1"),
            ("docker://ghcr.io/acme/api:1", "ghcr.io", "acme/api", "1"),
            ("oci://ghcr.io/acme/chart:1", "ghcr.io", "acme/chart", "1"),
            ("localhost/api:1", "localhost", "api", "1"),
            ("localhost:5000/api", "localhost:5000", "api", "latest"),
            ("registry:5000/a/b__c", "registry:5000", "a/b__c", "latest"),
            (&pinned, "ghcr.io", "acme/api", &digest),
        ] {
            let parsed = ImageReference::parse(text).unwrap();
            assert_eq!(
                (
                    parsed.registry.as_str(),
                    parsed.repository.as_str(),
                    parsed.reference.as_str()
                ),
                (registry, repository, reference),
                "{text}"
            );
        }
        let shown = ImageReference::parse(&pinned).unwrap().to_string();
        assert_eq!(shown, format!("ghcr.io/acme/api@{digest}"));
    }

    #[test]
    fn malformed_references_are_refused() {
        for text in [
            "",
            "https://ghcr.io/acme/api",
            "ghcr.io/",
            "ghcr.io/Acme/api",
            "ghcr.io/acme/../api",
            "ghcr.io/acme/api:",
            "ghcr.io/acme/api:a b",
            "ghcr.io/acme/api@sha256:ab",
            "user:pass@ghcr.io/acme/api",
            "gh cr.io/acme/api",
            "a?b.c/acme/api",
            "a#b.c/acme/api",
        ] {
            assert!(ImageReference::parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn only_registries_on_this_machine_use_plain_http_unasked() {
        let base = |text: &str, plain| {
            let reference = ImageReference::parse(text).unwrap();
            reference.base_url(plain).unwrap().to_string()
        };
        assert_eq!(base("alpine", false), "https://registry-1.docker.io/");
        assert_eq!(base("ghcr.io/a/b", false), "https://ghcr.io/");
        assert_eq!(base("registry:5000/a", false), "https://registry:5000/");
        assert_eq!(base("registry:5000/a", true), "http://registry:5000/");
        assert_eq!(base("localhost:5000/a", false), "http://localhost:5000/");
        assert_eq!(base("127.0.0.1:5000/a", false), "http://127.0.0.1:5000/");
        assert_eq!(
            base("localhost.evil.com/a", false),
            "https://localhost.evil.com/"
        );
    }

    #[test]
    fn platforms_match_with_and_without_a_variant() {
        let matches = |wanted: &str, other: &str| Platform::parse(wanted).unwrap().matches(other);
        assert!(matches("linux/amd64", "linux/amd64"));
        assert!(matches("linux/arm", "linux/arm/v7"));
        assert!(matches("linux/arm64", "linux/arm64/v8"));
        assert!(matches("linux/arm64/v8", "linux/arm64"));
        assert!(!matches("linux/arm/v6", "linux/arm/v7"));
        assert!(!matches("linux/arm/v7", "linux/arm"));
        assert!(!matches("linux/arm", "linux/arm64"));
        for text in ["linux", "linux/", "linux/arm/v7/x", "linux/a b", ""] {
            assert!(Platform::parse(text).is_err(), "{text}");
        }
    }
}
