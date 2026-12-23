//! Error type shared by all `sreg` library crates.

/// Convenience alias for results carrying [`enum@Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;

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

    /// Another registry, from which an image is copied, failed or refused a request.
    #[error("{registry}: {message}")]
    SourceRegistry {
        /// Host of the registry.
        registry: String,
        /// What went wrong, without secrets.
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

    /// An ecosystem this build does not know was named where one has to be acted on.
    #[error(
        "this version of sreg does not support the `{eco}` ecosystem (it supports composer, \
         npm, cargo, nuget, generic, swift, maven and oci); upgrade sreg if a newer release adds it"
    )]
    UnsupportedEcosystem {
        /// The identifier as it was given.
        eco: String,
    },

    /// A GitHub Actions OIDC token could not be obtained.
    #[error("GitHub Actions OIDC: {0}")]
    Oidc(String),

    /// The registry token expired while a command was running, and a new one could not be
    /// obtained ([`Client::with_renewal`](crate::Client::with_renewal)).
    #[error("the registry token has expired and could not be renewed: {message}")]
    RenewalFailed {
        /// What went wrong, without secrets.
        message: String,
    },

    /// The registry requires a newer client version.
    #[error("this version of sreg is too old for the registry; {}", too_old_detail(.min, .message.as_deref()))]
    ClientTooOld {
        /// Minimum client version the registry accepts for any request.
        min: String,
        /// The registry's own explanation, when this client satisfies `min` and only the
        /// requested operation needs a newer one (the OCI endpoints, `docs/api.md` 3).
        message: Option<String>,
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

    /// The version being published already exists and a requested tag could not be pointed
    /// at it (`409 tag_conflict`), usually because the published image is another one.
    #[error(
        "this version already exists in the registry, and the tag `{tag}` was not set: {message}"
    )]
    RetagRefused {
        /// The tag that was not set.
        tag: String,
        /// Human-readable message from the registry.
        message: String,
    },

    /// Another artifact may already be published under the name of a cosign artifact, which
    /// cosign itself would replace.
    #[error("`{version}` is already published in {name}, and {detail}")]
    ArtifactExists {
        /// Repository name.
        name: String,
        /// The cosign name, `sha256-<hex>.sig`, `.att` or `.sbom`.
        version: String,
        /// How the published one relates to the local one.
        detail: String,
    },

    /// A file being appended already exists in the published version
    /// (`409 file_exists`).
    #[error("a file with this name already exists in the published version: {message}")]
    FileExists {
        /// Human-readable message from the registry.
        message: String,
    },

    /// The Worker does not serve `/api/v2`, which the command needs (grant management).
    #[error(
        "the registry Worker {version} is too old for this command: grant management needs \
         Worker 0.6.0 or newer (/api/v2); update the Worker"
    )]
    WorkerTooOld {
        /// Version the Worker reported in `GET /api/v1/version`.
        version: String,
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

fn too_old_detail(min: &str, message: Option<&str>) -> String {
    match message {
        Some(message) => format!("the registry says: {message}"),
        None => format!("version {min} or newer is required"),
    }
}
