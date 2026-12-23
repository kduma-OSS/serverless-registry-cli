//! Error type shared by all `sreg` library crates.

/// Convenience alias for results carrying [`enum@Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// A feature of the registry that older Workers lack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerFeature {
    /// Grant management through `/api/v2`.
    GrantManagement,
    /// Dev builds: the `dev` field of `publish/init` and the dev channels of the feeds.
    DevBuilds,
}

impl WorkerFeature {
    /// What the feature is called in messages.
    pub const fn name(self) -> &'static str {
        match self {
            WorkerFeature::GrantManagement => "grant management",
            WorkerFeature::DevBuilds => "dev builds",
        }
    }

    /// The first Worker version with the feature.
    pub const fn min_worker(self) -> &'static str {
        match self {
            WorkerFeature::GrantManagement => "0.6.0",
            WorkerFeature::DevBuilds => "0.7.0",
        }
    }

    /// Whether a Worker reporting `version` has the feature; `false` when the version is
    /// not valid semver. A prerelease of the first version with the feature counts as
    /// having it.
    pub fn supported_by(self, version: &str) -> bool {
        let (Ok(worker), Ok(min)) = (
            semver::Version::parse(version),
            semver::Version::parse(self.min_worker()),
        ) else {
            return false;
        };
        (worker.major, worker.minor, worker.patch) >= (min.major, min.minor, min.patch)
    }

    /// The message of [`Error::WorkerTooOld`] for a Worker reporting `version`.
    fn too_old(self, version: &str) -> String {
        let (name, min) = (self.name(), self.min_worker());
        match self {
            WorkerFeature::GrantManagement => format!(
                "the registry Worker {version} is too old for this command: {name} needs \
                 Worker {min} or newer (/api/v2); update the Worker"
            ),
            WorkerFeature::DevBuilds => format!(
                "this registry (Worker {version}) does not support {name}; it needs {min} or \
                 newer; update the Worker"
            ),
        }
    }
}

/// Errors returned by the `sreg` library crates.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Transport-level failure while talking to the registry or to R2.
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),

    /// The registry answered with an error response.
    #[error("registry returned {status} ({code}): {message}")]
    Api {
        /// HTTP status code of the response.
        status: u16,
        /// Machine-readable error code from the response body.
        code: String,
        /// Human-readable error message from the response body.
        message: String,
    },

    /// Local filesystem or process I/O failed.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// An external program (`git`, `npm`, `cargo`, `dotnet`) ran and failed.
    #[error("`{command}` failed: {message}")]
    Command {
        /// The command line, without secrets.
        command: String,
        /// What the program reported on standard error, or its exit status.
        message: String,
    },

    /// A JSON document could not be serialized or deserialized.
    #[error("invalid JSON: {0}")]
    Json(#[from] serde_json::Error),

    /// The input (flags, project files, archive contents) is not valid.
    #[error("invalid input: {0}")]
    InvalidInput(String),

    /// A GitHub Actions OIDC token could not be obtained.
    #[error("GitHub Actions OIDC: {0}")]
    Oidc(String),

    /// The registry requires a newer client version.
    #[error(
        "this version of sreg is too old for the registry; version {min} or newer is required"
    )]
    ClientTooOld {
        /// Minimum client version accepted by the registry.
        min: String,
    },

    /// The presigned upload URL was rejected with `403`, usually because it expired.
    ///
    /// The caller can request a new URL with `publish/init` and try again.
    #[error("the upload URL expired or was rejected by the storage (403)")]
    UploadExpired,

    /// The storage rejected the archive upload.
    #[error("the storage rejected the upload with status {status} ({code})")]
    Upload {
        /// HTTP status code returned by the storage.
        status: u16,
        /// Error code reported by the storage, or `unknown`.
        code: String,
    },

    /// A downloaded file does not match the size or digest listed by the registry.
    #[error("downloaded file `{file}` is corrupt: {detail}")]
    Integrity {
        /// File name.
        file: String,
        /// What differs.
        detail: String,
    },

    /// The label filter of a single-file download selects more than one file
    /// (`409 ambiguous`).
    #[error("the labels select more than one file: {message}")]
    Ambiguous {
        /// Human-readable message from the registry.
        message: String,
        /// The version the files belong to, if the registry said.
        version: Option<String>,
        /// The files the labels select.
        files: Vec<crate::models::GenericCandidate>,
    },

    /// The version being published already exists in the registry (`409`).
    #[error("this version already exists in the registry")]
    VersionExists,

    /// A file being appended already exists in the published version
    /// (`409 file_exists`).
    #[error("a file with this name already exists in the published version: {message}")]
    FileExists {
        /// Human-readable message from the registry.
        message: String,
    },

    /// The Worker is older than a feature the command needs: it does not serve `/api/v2`
    /// (grant management), or it does not know dev builds.
    #[error("{}", feature.too_old(version))]
    WorkerTooOld {
        /// Version the Worker reported in `GET /api/v1/version`.
        version: String,
        /// What the command needs, and since which Worker version it exists.
        feature: WorkerFeature,
    },

    /// The endpoint moved (`410 gone`), e.g. a credential path under `/api/v1`.
    #[error("the endpoint moved (410 gone): {message}")]
    Gone {
        /// Human-readable message from the registry.
        message: String,
        /// The path that replaces the endpoint (`details.replacement`), if the registry said.
        replacement: Option<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_too_old_names_the_feature_and_the_version_it_needs() {
        let grants = Error::WorkerTooOld {
            version: "0.5.2".into(),
            feature: WorkerFeature::GrantManagement,
        };
        assert_eq!(
            grants.to_string(),
            "the registry Worker 0.5.2 is too old for this command: grant management needs \
             Worker 0.6.0 or newer (/api/v2); update the Worker"
        );
        let dev = Error::WorkerTooOld {
            version: "0.6.2".into(),
            feature: WorkerFeature::DevBuilds,
        };
        assert_eq!(
            dev.to_string(),
            "this registry (Worker 0.6.2) does not support dev builds; it needs 0.7.0 or newer; \
             update the Worker"
        );
    }

    #[test]
    fn features_are_compared_with_the_worker_version() {
        let dev = WorkerFeature::DevBuilds;
        assert!(!dev.supported_by("0.6.2"));
        assert!(!dev.supported_by("0.6.99"));
        assert!(dev.supported_by("0.7.0"));
        assert!(dev.supported_by("0.7.0-beta.1"));
        assert!(dev.supported_by("0.10.0"));
        assert!(dev.supported_by("1.0.0"));
        assert!(!dev.supported_by("garbage"));
        assert!(!dev.supported_by(""));
        assert!(WorkerFeature::GrantManagement.supported_by("0.6.0"));
    }
}
