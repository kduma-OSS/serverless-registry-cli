//! Credentials of other registries, given by the user or saved by `docker login`.

use std::path::{Path, PathBuf};

use base64::prelude::{Engine, BASE64_STANDARD};
use serde_json::Value;
use sreg_core::Error;

/// A user name and password.
#[derive(Clone, PartialEq, Eq)]
pub struct Credentials {
    /// User name.
    pub username: String,
    /// Password or access token. Secret.
    pub password: String,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .finish()
    }
}

/// What the Docker configuration knows about a registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DockerLogin {
    /// Credentials saved in the file.
    Found(Credentials),
    /// Docker keeps them in a credential helper, which is not asked.
    InHelper,
    /// Nothing.
    None,
}

/// The Docker configuration file: `$DOCKER_CONFIG/config.json`, by default
/// `~/.docker/config.json`.
pub fn docker_config_path() -> Option<PathBuf> {
    let set = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    let directory = match set("DOCKER_CONFIG") {
        Some(directory) => PathBuf::from(directory),
        None => PathBuf::from(set("HOME").or_else(|| set("USERPROFILE"))?).join(".docker"),
    };
    Some(directory.join("config.json"))
}

/// Looks `registry` (`docker.io` for Docker Hub) up in the Docker configuration at `path`,
/// which is only read. A missing file is [`DockerLogin::None`].
pub fn docker_login(path: &Path, registry: &str) -> Result<DockerLogin, Error> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(DockerLogin::None),
        Err(err) => return Err(unreadable(path, &err.to_string())),
    };
    // Neither message quotes the content.
    let config =
        serde_json::from_slice(&bytes).map_err(|_| unreadable(path, "it is not valid JSON"))?;
    find(&config, registry).ok_or_else(|| {
        unreadable(
            path,
            &format!("its `auth` entry for {registry} is not base64 of <user>:<password>"),
        )
    })
}

fn unreadable(path: &Path, reason: &str) -> Error {
    Error::InvalidInput(format!(
        "cannot read the Docker configuration {}: {reason}",
        path.display()
    ))
}

/// `None` when the entry of the registry is malformed.
fn find(config: &Value, registry: &str) -> Option<DockerLogin> {
    let entries = |key: &str| config[key].as_object().into_iter().flatten();
    let helper = entries("credHelpers").any(|(key, _)| host_of(key) == registry);
    // Without a helper of its own the registry is in the general store, if there is one;
    // Docker then leaves an empty entry in `auths`.
    let store = config["credsStore"].as_str().is_some_and(|s| !s.is_empty());
    let mut listed = false;
    if !helper {
        for (_, entry) in entries("auths").filter(|(key, _)| host_of(key) == registry) {
            listed = true;
            if let Some(auth) = entry["auth"].as_str().filter(|auth| !auth.is_empty()) {
                return decode(auth).map(DockerLogin::Found);
            }
        }
    }
    Some(if helper || (store && listed) {
        DockerLogin::InHelper
    } else {
        DockerLogin::None
    })
}

fn decode(auth: &str) -> Option<Credentials> {
    let bytes = BASE64_STANDARD.decode(auth.trim()).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let (username, password) = text.split_once(':')?;
    // Old versions of Docker padded the password.
    let password = password.trim_end_matches('\0');
    (!username.is_empty() && !password.is_empty()).then(|| Credentials {
        username: username.to_owned(),
        password: password.to_owned(),
    })
}

/// The registry a key of `auths` stands for: a host, or a URL such as Docker Hub's
/// `https://index.docker.io/v1/`. The tokens Docker keeps under keys next to that one are for
/// another service.
fn host_of(key: &str) -> &str {
    if key.ends_with("/access-token") || key.ends_with("/refresh-token") {
        return "";
    }
    let key = key
        .strip_prefix("https://")
        .or_else(|| key.strip_prefix("http://"))
        .unwrap_or(key);
    match key.split('/').next().unwrap_or(key) {
        "index.docker.io" | "registry-1.docker.io" => "docker.io",
        host => host,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn login(username: &str, password: &str) -> Option<DockerLogin> {
        Some(DockerLogin::Found(Credentials {
            username: username.into(),
            password: password.into(),
        }))
    }

    #[test]
    fn saved_logins_are_found_by_host() {
        let auth = |text: &str| json!({ "auth": BASE64_STANDARD.encode(text) });
        let config = json!({
            "auths": {
                "https://index.docker.io/v1/access-token": auth("hub:other"),
                "https://index.docker.io/v1/": auth("hub:dckr_pat:x"),
                "ghcr.io": auth("octocat:ghp\0\0"),
                "https://registry.example.com/v2/": auth("ci:secret"),
                "localhost:5000": auth("local:secret"),
            }
        });
        // A password may contain a colon.
        assert_eq!(find(&config, "docker.io"), login("hub", "dckr_pat:x"));
        assert_eq!(find(&config, "ghcr.io"), login("octocat", "ghp"));
        assert_eq!(find(&config, "registry.example.com"), login("ci", "secret"));
        assert_eq!(find(&config, "localhost:5000"), login("local", "secret"));
        for other in [
            "localhost",
            "example.com",
            "evil-ghcr.io",
            "ghcr.io.evil.com",
        ] {
            assert_eq!(find(&config, other), Some(DockerLogin::None), "{other}");
        }
        assert_eq!(find(&json!({}), "ghcr.io"), Some(DockerLogin::None));
    }

    #[test]
    fn credential_helpers_are_reported_and_not_asked() {
        let config = json!({
            "auths": { "ghcr.io": {}, "quay.io": { "auth": "YTpi" } },
            "credsStore": "desktop",
            "credHelpers": { "1234.dkr.ecr.eu-west-1.amazonaws.com": "ecr-login" }
        });
        let find = |registry| find(&config, registry);
        assert_eq!(find("ghcr.io"), Some(DockerLogin::InHelper));
        assert_eq!(
            find("1234.dkr.ecr.eu-west-1.amazonaws.com"),
            Some(DockerLogin::InHelper)
        );
        assert_eq!(find("quay.io"), login("a", "b"));
        assert_eq!(find("docker.io"), Some(DockerLogin::None));
    }

    #[test]
    fn unusable_files_are_reported_without_their_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        assert_eq!(docker_login(&path, "ghcr.io").unwrap(), DockerLogin::None);
        for content in [
            "{\"auths\": s3cret",
            r#"{"auths":{"ghcr.io":{"auth":"s3cret!"}}}"#,
            r#"{"auths":{"ghcr.io":{"auth":"czNjcmV0"}}}"#,
        ] {
            std::fs::write(&path, content).unwrap();
            let err = docker_login(&path, "ghcr.io").unwrap_err().to_string();
            assert!(err.contains("Docker configuration"), "{err}");
            assert!(!err.contains("s3cret") && !err.contains("czNj"), "{err}");
        }
        let shown = format!("{:?}", login("ci", "s3cret"));
        assert!(!shown.contains("s3cret"), "{shown}");
    }
}
