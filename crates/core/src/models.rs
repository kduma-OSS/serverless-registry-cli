//! Request and response models of the registry HTTP API (`/api/v1`).
//!
//! The models follow the API contract in `docs/api.md` exactly. Field names are
//! `camelCase` on the wire unless the contract says otherwise; timestamps are kept as
//! the RFC 3339 strings the registry sends. Unknown response fields are ignored.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::error::{Error, Result};
use crate::packager::{AnyEcosystem, Ecosystem};

/// Role of a credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// May install packages covered by its grants.
    Read,
    /// May publish packages covered by its grants.
    Publish,
    /// May yank and unyank the versions covered by its grants.
    Yank,
    /// May delete the versions covered by its grants.
    Delete,
    /// May administer the registry (and yank, unyank and delete anywhere).
    Admin,
}

impl Kind {
    /// The identifier used in the API.
    pub const fn as_str(self) -> &'static str {
        match self {
            Kind::Read => "read",
            Kind::Publish => "publish",
            Kind::Yank => "yank",
            Kind::Delete => "delete",
            Kind::Admin => "admin",
        }
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Access to a set of packages and versions of one ecosystem.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    /// Ecosystem the grant applies to. The registry may list grants of an ecosystem this
    /// build does not know; they are kept as sent, so a list read from the registry can be
    /// shown and sent back unchanged.
    pub eco: AnyEcosystem,
    /// Exact package name, a trailing `*` pattern, a Maven subgroup pattern
    /// (`com.acme.*:*`) or an OCI subtree pattern (`acme/**`).
    pub package: String,
    /// Version expression in the grant syntax shared by all ecosystems (clauses joined by
    /// `||`, wildcards such as `1.*` or `2.0.0-beta.*`, `@pre`, ranges such as
    /// `>=2.0.0-rc.2 <3.0.0`; see `docs/api.md` 5.1). `*` (or an empty value) means all
    /// versions. The CLI treats it as an opaque string: the registry validates it and
    /// returns it in canonical form.
    pub versions: String,
    /// Whether a `read` grant also opens the packages its versions depend on. The registry
    /// always returns it; `None` omits it from a request, which the registry stores as
    /// `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transitive: Option<bool>,
    /// Whether the package is granted as a dependency of other packages (`read` and public
    /// grants): the registry lists it under the packages that need it. The registry returns it
    /// only when `true`; `None` and `Some(false)` mean the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dependency: Option<bool>,
}

fn valid_maven_group(group: &str) -> bool {
    group.split('.').all(|part| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
    })
}

impl Grant {
    /// Parses the CLI shorthand `eco:package[:versions[:transitive]][:dependency]`.
    ///
    /// A Maven coordinate contains its own `:`, except for a standalone wildcard or prefix
    /// pattern. The version expression may contain spaces, `||`, `*` and
    /// `@pre` (`npm:@acme/sdk:1.* || 2.0.0-beta.*:false`) and is kept verbatim: it is
    /// validated by the registry only. `versions` defaults to `*`. A rest ending in
    /// `:true` or `:false` sets `transitive`, which is otherwise left to the registry's
    /// default (`true`); a final `:dependency` (also right after the package) marks a
    /// dependency grant.
    pub fn parse_shorthand(value: &str) -> Result<Self> {
        let invalid = |reason: &str| {
            Error::InvalidInput(format!(
                "invalid grant `{value}`: {reason}; expected \
                 <eco>:<package>[:<versions>[:<transitive>]][:dependency]"
            ))
        };

        let (eco, rest) = value.split_once(':').unwrap_or((value, ""));
        if eco.is_empty() {
            return Err(invalid("missing ecosystem"));
        }
        // Typed by the user, so strict: an ecosystem this build does not know is refused.
        let eco = Ecosystem::from_str(eco)?;
        // In `maven:*:1.*` the wildcard is already the entire package pattern.
        let maven_pattern = eco == Ecosystem::Maven
            && rest
                .split(':')
                .next()
                .is_some_and(|part| part.ends_with('*'));
        let separators = if eco == Ecosystem::Maven && !maven_pattern {
            2
        } else {
            1
        };
        let mut parts = rest.splitn(separators + 1, ':');
        let package_parts: Vec<&str> = parts.by_ref().take(separators).collect();
        if package_parts.len() < separators || package_parts.iter().any(|part| part.is_empty()) {
            return Err(invalid("missing package"));
        }
        let mut package = package_parts.join(":");
        let rest = parts.next().unwrap_or("*");
        let (rest, dependency) = if rest == "dependency" {
            ("*", Some(true))
        } else {
            match rest.strip_suffix(":dependency") {
                Some(rest) => (rest, Some(true)),
                None => (rest, None),
            }
        };
        let (mut versions, transitive) = match rest.rsplit_once(':') {
            Some((versions, "true")) => (versions, Some(true)),
            Some((versions, "false")) => (versions, Some(false)),
            _ => (rest, None),
        };

        if package.chars().any(char::is_whitespace) {
            return Err(invalid("the package must not contain whitespace"));
        }
        // `acme/**` covers every repository below `acme/`, at any depth (oci only).
        let subtree = eco == Ecosystem::Oci
            && package
                .strip_suffix("/**")
                .is_some_and(|prefix| !prefix.is_empty() && !prefix.contains('*'));
        if !subtree
            && package
                .find('*')
                .is_some_and(|pos| pos != package.len() - 1)
        {
            return Err(invalid("`*` may only be the last character of the package"));
        }
        // Only an explicit version distinguishes `group.*:*:1.*` from the legacy
        // `group.*:*` (package `group.*`, all versions). Strip the flags before deciding.
        if maven_pattern {
            if let Some((artifact, expression)) = versions.split_once(':') {
                if artifact != "*"
                    || !package.strip_suffix(".*").is_some_and(valid_maven_group)
                    || expression.contains(':')
                {
                    return Err(invalid(
                        "expected a Maven subgroup pattern like com.acme.*:*",
                    ));
                }
                package.push_str(":*");
                versions = expression;
            }
        }
        if versions.trim().is_empty() {
            return Err(invalid("empty version constraint"));
        }

        Ok(Grant {
            eco: eco.into(),
            package,
            versions: versions.to_owned(),
            transitive,
            dependency,
        })
    }
}

impl fmt::Display for Grant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}:{}", self.eco, self.package, self.versions)?;
        if let Some(transitive) = self.transitive {
            write!(f, ":{transitive}")?;
        }
        if self.dependency == Some(true) {
            f.write_str(":dependency")?;
        }
        Ok(())
    }
}

/// Body of every non-2xx response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    /// Stable, machine-readable error code, e.g. `version_exists`.
    pub error: String,
    /// Human-readable description.
    pub message: String,
    /// Optional structured details, e.g. `{ "replacement": "/api/v2/..." }` of `410 gone`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
}

/// `GET /api/v1/version`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionInfo {
    /// Version of the running Worker.
    pub version: String,
    /// Oldest supported client version.
    pub min_client_version: String,
    /// Data schema version used by the Worker.
    pub schema_version: u64,
    /// API versions the Worker serves (`["v1", "v2"]` since Worker 0.6.0); absent on older
    /// Workers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_versions: Option<Vec<String>>,
}

/// A grant of a 0.5.0 credential or public container that the translation to the shared
/// version syntax could not carry over unchanged (`migrationIssues` of the `/api/v2`
/// views).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationIssue {
    /// Stable id within its container, `<role>-<index>` (for example `read-3`); pass it in
    /// `resolveMigrationIssues` to acknowledge or discard the issue.
    pub id: String,
    /// The role whose grant list the grant belonged to: `read`, `publish`, `yank` or `delete`.
    pub role: String,
    /// `narrowed` (an active, narrower grant replaced it) or `unsupported` (inactive: no
    /// grant replaced it).
    pub status: String,
    /// The 0.5.0 grant exactly as stored (native `versions`).
    pub original: Grant,
    /// The active grant that replaced it; `None` when `unsupported`.
    #[serde(default)]
    pub result: Option<Grant>,
    /// Why the translation narrowed or dropped the grant.
    pub reason: String,
}

/// The grants of each role a token may use (`access` of `GET /api/v1/whoami`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Access {
    /// Grants of the `read` role; absent when the token may not read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read: Option<Vec<Grant>>,
    /// Grants of the `publish` role; absent when the token may not publish.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publish: Option<Vec<Grant>>,
    /// Grants of the `yank` role; absent when the token may not yank.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub yank: Option<Vec<Grant>>,
    /// Grants of the `delete` role; absent when the token may not delete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete: Option<Vec<Grant>>,
}

/// `GET /api/v1/whoami`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Whoami {
    /// `[<source>.]<project>` of the credential.
    pub project: String,
    /// Legacy view of the roles: `admin` when the token may administer, otherwise `read` when it
    /// may read, otherwise `publish`, `yank` or `delete` (in that order).
    pub kind: Kind,
    /// Legacy view of the grants: those of `kind`; empty for `admin`.
    pub grants: Vec<Grant>,
    /// The roles this token may use. Absent from registries older than credential roles; see
    /// [`Whoami::token_roles`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roles: Vec<Kind>,
    /// The grants of each role in [`roles`](Self::roles); see [`Whoami::role_grants`].
    #[serde(default, skip_serializing_if = "Access::is_empty")]
    pub access: Access,
    /// A publish login token only: the package versions it may publish, and nothing else.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<TokenScope>,
    /// A yank or delete login token only: the operations it may perform, and nothing else.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ops: Vec<TokenOperation>,
}

/// A package version a publish login token was approved for (`scopes` of
/// `GET /api/v1/whoami`). The read-side twin of
/// [`PublishScope`](crate::login::PublishScope), which stays limited to the ecosystems
/// this build can publish.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenScope {
    /// Ecosystem of the package.
    pub eco: AnyEcosystem,
    /// Package name as the registry stores it.
    pub package: String,
    /// The version the token may publish.
    pub version: String,
}

/// An operation a yank or delete login token was approved for (`ops` of
/// `GET /api/v1/whoami`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenOperation {
    /// `yank` or `delete`.
    pub op: String,
    /// Ecosystem of the package.
    pub eco: AnyEcosystem,
    /// Package name as the registry stores it.
    pub package: String,
    /// The version; absent for a delete of the whole package.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

impl Access {
    /// Whether the registry sent no per-role grants.
    pub fn is_empty(&self) -> bool {
        self.read.is_none()
            && self.publish.is_none()
            && self.yank.is_none()
            && self.delete.is_none()
    }
}

impl Whoami {
    /// The roles the token may use; `[kind]` for a registry that does not send `roles`.
    pub fn token_roles(&self) -> Vec<Kind> {
        if self.roles.is_empty() {
            vec![self.kind]
        } else {
            self.roles.clone()
        }
    }

    /// The grants of each of the token's roles that carries grants (`admin` has none), in
    /// `read`, `publish`, `yank`, `delete` order. A registry that does not send `access` is older than
    /// credential roles: its legacy `grants` are reported under `kind`, which then is a
    /// single role, so an `admin` has none.
    pub fn role_grants(&self) -> Vec<(Kind, &[Grant])> {
        if self.access.is_empty() {
            return match self.kind {
                Kind::Admin => Vec::new(),
                kind => vec![(kind, self.grants.as_slice())],
            };
        }
        let mut out = Vec::new();
        if let Some(grants) = &self.access.read {
            out.push((Kind::Read, grants.as_slice()));
        }
        if let Some(grants) = &self.access.publish {
            out.push((Kind::Publish, grants.as_slice()));
        }
        if let Some(grants) = &self.access.yank {
            out.push((Kind::Yank, grants.as_slice()));
        }
        if let Some(grants) = &self.access.delete {
            out.push((Kind::Delete, grants.as_slice()));
        }
        out
    }
}

/// A file declared in `POST /api/v1/publish/init`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishFile {
    /// File name in the registry.
    pub name: String,
    /// Size in bytes.
    pub size: u64,
    /// Lower-case hex SHA-256.
    pub sha256: String,
    /// Role of the file; `archive` for composer, npm and cargo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Free-form labels (generic packages).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
}

/// `POST /api/v1/publish/init` request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PublishInitRequest {
    /// Ecosystem of the package.
    pub eco: Ecosystem,
    /// Package name.
    pub name: String,
    /// Version being published.
    pub version: String,
    /// Files of the version.
    pub files: Vec<PublishFile>,
    /// Ecosystem-native manifest, or the free-form `meta` object for generic packages.
    pub manifest: serde_json::Value,
    /// npm dist-tag (npm only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    /// Generic only: `true` adds the files to an already published version, `false`
    /// requires a new version. Omitted for the other ecosystems.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub append: Option<bool>,
}

/// Upload instructions for one file in the `init` response.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileUpload {
    /// File name, as declared.
    pub name: String,
    /// Presigned `PUT` URL. Treat it as a secret: never print or log it.
    pub put_url: String,
    /// Exactly the headers the upload must carry (lower-case names).
    pub headers: BTreeMap<String, String>,
}

impl fmt::Debug for FileUpload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileUpload")
            .field("name", &self.name)
            .field("put_url", &"<redacted>")
            .field("headers", &self.headers)
            .finish()
    }
}

/// `POST /api/v1/publish/init` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishInitResponse {
    /// Identifier to pass to `commit`.
    pub upload_id: String,
    /// When the presigned URLs stop working (RFC 3339).
    pub expires: String,
    /// One entry per declared file that has to be uploaded.
    pub uploads: Vec<FileUpload>,
    /// Names of the declared files that need no upload, because the registry already has
    /// them (`oci` only, always sent there; `None` for the other ecosystems).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub present: Option<Vec<String>>,
}

impl PublishInitResponse {
    /// Parses [`expires`](Self::expires).
    pub fn expires_at(&self) -> Result<OffsetDateTime> {
        parse_timestamp(&self.expires)
    }
}

/// `POST /api/v1/publish/commit` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishCommitRequest {
    /// Identifier returned by `init`.
    pub upload_id: String,
}

/// A published file in the `commit` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishedFile {
    /// File name.
    pub name: String,
    /// Download URL; `None` (`null` on the wire) for a file without a download endpoint,
    /// such as NuGet symbols.
    pub url: Option<String>,
}

/// `POST /api/v1/publish/commit` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishCommitResponse {
    /// Ecosystem of the package.
    pub eco: AnyEcosystem,
    /// Package name.
    pub name: String,
    /// Published version.
    pub version: String,
    /// Download URL of the archive (composer, npm, cargo) or of the version (generic).
    pub url: String,
    /// Download URL of every file of the version.
    #[serde(default)]
    pub files: Vec<PublishedFile>,
}

/// A file of a published version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    /// File name.
    pub name: String,
    /// Size in bytes.
    pub size: u64,
    /// Lower-case hex SHA-256.
    pub sha256: String,
    /// Extra digests computed by the registry (maven: `sha1`, `md5`, `sha512`), hex.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub digests: BTreeMap<String, String>,
    /// Role of the file, e.g. `archive`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Labels (generic packages).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
}

/// One version of a package (`PackageVersion`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionEntry {
    /// Version string.
    pub version: String,
    /// Publication time (RFC 3339).
    pub published: String,
    /// Whether the version is yanked.
    pub yanked: bool,
    /// Files of the version; for `oci` only the root manifest, except in the yank and
    /// unyank answers.
    pub files: Vec<FileEntry>,
    /// What only a version of an `oci` repository has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oci: Option<OciVersion>,
}

/// The image behind a version of an `oci` repository (`OciVersion`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OciVersion {
    /// Digest of the root manifest, `sha256:<hex>`.
    pub digest: String,
    /// Media type of the root manifest.
    pub media_type: String,
    /// `image`, `untagged` or `referrer`; a newer registry may add others.
    pub kind: String,
    /// The automatic and manual tags that resolve to the version for this credential.
    #[serde(default)]
    pub tags: Vec<String>,
}

/// A package with its versions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageEntry {
    /// Ecosystem of the package.
    pub eco: AnyEcosystem,
    /// Decoded package name.
    pub name: String,
    /// Versions, highest first.
    pub versions: Vec<VersionEntry>,
    /// `read` credentials only: what the grant opens transitively (docs/api.md 6.6).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dependencies: Option<Vec<PackageDependency>>,
}

/// A package a `read` grant opens transitively, with the versions it opens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageDependency {
    /// Package name.
    pub name: String,
    /// The declared constraints that lead to it.
    pub constraints: Vec<String>,
    /// The versions opened, highest first.
    pub versions: Vec<String>,
}

/// `GET /api/v1/packages`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageList {
    /// Packages sorted by ecosystem and name.
    pub packages: Vec<PackageEntry>,
}

/// `POST /api/v1/packages/<eco>/<name>/<version>/yank`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct YankResponse {
    /// Ecosystem of the package.
    pub eco: AnyEcosystem,
    /// Package name.
    pub name: String,
    /// The yanked version.
    #[serde(flatten)]
    pub version: VersionEntry,
}

/// `DELETE /api/v1/packages/<eco>/<name>/<version>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteVersionResponse {
    /// Ecosystem of the package.
    pub eco: AnyEcosystem,
    /// Package name.
    pub name: String,
    /// Deleted version.
    pub version: String,
    /// Always `true`.
    pub deleted: bool,
}

/// `DELETE /api/v1/packages/<eco>/<name>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeletePackageResponse {
    /// Ecosystem of the package.
    pub eco: AnyEcosystem,
    /// Package name.
    pub name: String,
    /// Every version that was deleted.
    pub deleted_versions: Vec<String>,
}

/// `POST /api/v1/packages/<eco>/<name>/reindex`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReindexResponse {
    /// Ecosystem of the package.
    pub eco: AnyEcosystem,
    /// Package name.
    pub name: String,
    /// Number of version manifests the index was built from.
    pub manifests: u64,
    /// `oci` only: versions that could not be indexed, because their manifest is missing
    /// or damaged; they can only be deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub damaged: Option<Vec<String>>,
    /// `oci` only: `true` when the lost state of the repository was rebuilt, which loses
    /// its yanks and manual tags.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovered: Option<bool>,
    /// `oci` only: what a recovery means, in the registry's words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// `oci` only: where the next step continues; `None` when the reindex is complete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// `PUT /api/v1/packages/oci/<name>/tags/<tag>` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetTagRequest {
    /// The version the tag points at from now on.
    pub version: String,
    /// The root digest of that version; the tag is set only when it is the stored one.
    pub digest: String,
}

/// `PUT /api/v1/packages/oci/<name>/tags/<tag>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetTagResponse {
    /// Always `oci`.
    pub eco: AnyEcosystem,
    /// Repository name.
    pub name: String,
    /// The manual tag.
    pub tag: String,
    /// The version it points at.
    pub version: String,
    /// The root digest of the version.
    pub digest: String,
}

/// `DELETE /api/v1/packages/oci/<name>/tags/<tag>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteTagResponse {
    /// Always `oci`.
    pub eco: AnyEcosystem,
    /// Repository name.
    pub name: String,
    /// The removed tag.
    pub tag: String,
    /// Always `true`.
    pub deleted: bool,
}

/// `POST /api/v1/packages/oci/<name>/gc` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GcRequest {
    /// Report what a run would do and change nothing.
    pub dry_run: bool,
    /// Where the previous step stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// `POST /api/v1/packages/oci/<name>/gc`: one step, or the sum of all steps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GcResponse {
    /// Always `oci`.
    pub eco: AnyEcosystem,
    /// Repository name.
    pub name: String,
    /// Whether nothing was changed.
    pub dry_run: bool,
    /// Manifests, blobs and index entries looked at.
    pub scanned: u64,
    /// Unreferenced objects recorded for collection (a dry run: that would be).
    pub candidates: u64,
    /// Objects deleted (a dry run: that could be deleted now).
    pub deleted: u64,
    /// Where the next step continues; `None` when the scan is finished.
    pub cursor: Option<String>,
}

/// `POST /api/v1/packages/oci/<name>/prune` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PruneRequest {
    /// Minimum age in days; `None` for the setting of the registry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub older_than_days: Option<u32>,
    /// Report what would be deleted and delete nothing.
    pub dry_run: bool,
    /// Where the previous step stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// `POST /api/v1/packages/oci/<name>/prune`: one step, or the sum of all steps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PruneResponse {
    /// Always `oci`.
    pub eco: AnyEcosystem,
    /// Repository name.
    pub name: String,
    /// Whether nothing was deleted.
    pub dry_run: bool,
    /// The minimum age in days that was used.
    pub older_than_days: u32,
    /// Names of the versions deleted (a dry run: that would be), without their referrers.
    pub deleted_versions: Vec<String>,
    /// Where the next step continues; `None` when nothing is left.
    pub cursor: Option<String>,
}

/// A file in the generic feed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenericFeedFile {
    /// File name.
    pub name: String,
    /// Size in bytes.
    pub size: u64,
    /// Lower-case hex SHA-256.
    pub sha256: String,
    /// Extra digests computed by the registry, hex; only when the version has them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub digests: BTreeMap<String, String>,
    /// Labels of the file.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Download URL on the registry; answers with a redirect to the storage.
    pub url: String,
}

/// `GET <registry>/generic/<name>/<version>` and `GET <registry>/generic/<name>/latest`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenericFeedVersion {
    /// Package name.
    pub name: String,
    /// Version.
    pub version: String,
    /// Publication time (RFC 3339).
    pub published: String,
    /// Whether the version is yanked.
    pub yanked: bool,
    /// Free-form metadata of the version.
    #[serde(default)]
    pub meta: serde_json::Value,
    /// Files matching the requested labels.
    pub files: Vec<GenericFeedFile>,
}

/// A file the label filter of `GET /generic/<name>/<version>/-/download` left among
/// several (`409 ambiguous`). The registry may list bare names or file entries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "GenericCandidateRepr")]
pub struct GenericCandidate {
    /// File name.
    pub name: String,
    /// Labels of the file, when the registry sent them.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum GenericCandidateRepr {
    Name(String),
    Entry {
        name: String,
        #[serde(default)]
        labels: BTreeMap<String, String>,
    },
}

impl From<GenericCandidateRepr> for GenericCandidate {
    fn from(repr: GenericCandidateRepr) -> Self {
        match repr {
            GenericCandidateRepr::Name(name) => GenericCandidate {
                name,
                labels: BTreeMap::new(),
            },
            GenericCandidateRepr::Entry { name, labels } => GenericCandidate { name, labels },
        }
    }
}

/// Body of a `409 ambiguous` answer of the generic download endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct GenericAmbiguousBody {
    /// The version the registry resolved, if it says.
    #[serde(default)]
    pub version: Option<String>,
    /// The files the labels select.
    #[serde(default)]
    pub files: Vec<GenericCandidate>,
}

/// Type of an auth entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SecretType {
    /// A static key generated by the registry.
    Key,
    /// A GitHub Actions OIDC token.
    Gh,
    /// A password, with an optional one-time code, used in a browser (never sent as a token).
    Login,
    /// A type introduced by a newer registry.
    #[serde(other)]
    Other,
}

impl SecretType {
    /// The identifier used in the API.
    pub const fn as_str(self) -> &'static str {
        match self {
            SecretType::Key => "key",
            SecretType::Gh => "gh",
            SecretType::Login => "login",
            SecretType::Other => "other",
        }
    }
}

impl fmt::Display for SecretType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An auth entry of a credential.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthEntry {
    /// 12 lower-case hex characters identifying the entry.
    pub id: String,
    /// Type of the entry.
    #[serde(rename = "type")]
    pub secret_type: SecretType,
    /// Creation time (RFC 3339).
    pub created: String,
    /// Expiry time (RFC 3339); `None` means never.
    pub expires: Option<String>,
    /// The roles this entry may use, within the credential's roles. Empty when the registry
    /// predates credential roles (the entry then has the credential's single role).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scope: Vec<Kind>,
    /// A note about the entry (at most 200 characters); `None` when there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// `login` only: whether a one-time code is required besides the password.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub totp: Option<bool>,
    /// `gh` only: `owner/repo` matched against the JWT.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    /// `gh` only: required ref; `None` means any ref.
    #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
    /// `gh` only: required workflow; `None` means any workflow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<String>,
}

impl AuthEntry {
    /// Parses [`expires`](Self::expires); `None` means the entry never expires.
    pub fn expires_at(&self) -> Result<Option<OffsetDateTime>> {
        self.expires.as_deref().map(parse_timestamp).transpose()
    }

    /// Whether the entry is active at `now` (`expires` is `null` or in the future).
    ///
    /// An unparsable expiry is treated as active, so it is never silently ignored.
    pub fn is_active(&self, now: OffsetDateTime) -> bool {
        match self.expires_at() {
            Ok(Some(expires)) => expires > now,
            Ok(None) | Err(_) => true,
        }
    }
}

/// A credential.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Credential {
    /// Local project slug.
    pub project: String,
    /// Legacy view of the roles: `admin` when the credential holds it, otherwise `read`,
    /// `publish`, `yank` or `delete` (in that order).
    pub kind: Kind,
    /// The roles of the credential: any non-empty combination of `read`, `publish`, `yank`,
    /// `delete` and `admin`. Empty when the
    /// registry predates credential roles; see [`Credential::held_roles`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roles: Vec<Kind>,
    /// Auth entries, including expired ones until the cron removes them.
    pub auth: Vec<AuthEntry>,
    /// Legacy view of the grants: those of `kind`; always empty for `admin`.
    pub grants: Vec<Grant>,
    /// Grants of the `read` role; empty without it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub read_grants: Vec<Grant>,
    /// Grants of the `publish` role; empty without it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub publish_grants: Vec<Grant>,
    /// Grants of the `yank` role; empty without it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub yank_grants: Vec<Grant>,
    /// Grants of the `delete` role; empty without it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delete_grants: Vec<Grant>,
    /// Grants that the migration to the shared version syntax narrowed or made inactive
    /// (`/api/v2` only; empty for a Worker that predates it).
    #[serde(
        default,
        rename = "migrationIssues",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub migration_issues: Vec<MigrationIssue>,
}

impl Credential {
    /// The roles of the credential; `[kind]` for a registry that does not send `roles`.
    pub fn held_roles(&self) -> Vec<Kind> {
        if self.roles.is_empty() {
            vec![self.kind]
        } else {
            self.roles.clone()
        }
    }
}

/// `GET /api/v2/credentials`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialList {
    /// Credentials sorted by project.
    pub credentials: Vec<Credential>,
}

/// `POST /api/v1/credentials/<project>/secrets` request; also the
/// `secret` field of [`CreateCredentialRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddSecretRequest {
    /// Type of the new entry.
    #[serde(rename = "type")]
    pub secret_type: SecretType,
    /// Expiry (RFC 3339 or `YYYY-MM-DD`); omitted means never.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<String>,
    /// The roles the secret may use: a non-empty list of the credential's roles. Required for
    /// a credential with more than one role; omitted otherwise (the secret then has its only
    /// role).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scope: Vec<Kind>,
    /// A note about the entry (at most 200 characters).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// `login` only: the password; the registry generates one when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    /// `login` only: also require a one-time code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub totp: Option<bool>,
    /// `gh` only: the `id` of a `gh` entry that expires now while this one is added (an edit).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces: Option<String>,
    /// `gh` only: `owner/repo`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    /// `gh` only: required ref.
    #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
    /// `gh` only: required workflow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<String>,
}

impl AddSecretRequest {
    /// A `key` entry with an optional expiry.
    pub fn key(expires: Option<String>) -> Self {
        AddSecretRequest {
            secret_type: SecretType::Key,
            expires,
            scope: Vec::new(),
            description: None,
            password: None,
            totp: None,
            replaces: None,
            repository: None,
            git_ref: None,
            workflow: None,
        }
    }
}

/// What the registry shows once when a `login` entry is created.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginReveal {
    /// The password, chosen or generated; never returned again.
    pub password: String,
    /// The one-time code enrolment, when the entry has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub totp: Option<TotpReveal>,
}

/// The shared secret of a one-time code, as shown once.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TotpReveal {
    /// The base32 shared secret.
    pub secret: String,
    /// The `otpauth://` link authenticator apps import.
    pub otpauth_uri: String,
}

impl fmt::Debug for LoginReveal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginReveal")
            .field("password", &"<redacted>")
            .field("totp", &self.totp.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// `POST /api/v1/credentials/<project>/secrets` response.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddSecretResponse {
    /// The new entry.
    pub secret: AuthEntry,
    /// The full token; present only for `key` entries and never returned again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// The password and one-time code enrolment; present only for `login` entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<LoginReveal>,
}

impl fmt::Debug for AddSecretResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AddSecretResponse")
            .field("secret", &self.secret)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("login", &self.login)
            .finish()
    }
}

/// `POST /api/v2/credentials` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateCredentialRequest {
    /// Project slug.
    pub project: String,
    /// Legacy single-role form: the credential's only role. Not together with
    /// [`roles`](Self::roles).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<Kind>,
    /// The roles of the credential: any non-empty combination of `read`, `publish`, `yank`,
    /// `delete` and `admin`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roles: Vec<Kind>,
    /// Legacy form: the grants of a credential with one role; must be empty for `admin`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub grants: Vec<Grant>,
    /// Grants of the `read` role.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub read_grants: Vec<Grant>,
    /// Grants of the `publish` role.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub publish_grants: Vec<Grant>,
    /// Grants of the `yank` role.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub yank_grants: Vec<Grant>,
    /// Grants of the `delete` role.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delete_grants: Vec<Grant>,
    /// The first auth entry; the registry defaults to a `key` without expiry, which it
    /// refuses for a credential with both roles (the entry needs a `scope`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<AddSecretRequest>,
    /// Ids of migration issues to acknowledge or discard (`/api/v2`).
    #[serde(
        default,
        rename = "resolveMigrationIssues",
        skip_serializing_if = "Option::is_none"
    )]
    pub resolve_migration_issues: Option<Vec<String>>,
}

impl CreateCredentialRequest {
    /// A credential with a single role and its grants (the legacy form).
    pub fn single(project: impl Into<String>, kind: Kind, grants: Vec<Grant>) -> Self {
        CreateCredentialRequest {
            project: project.into(),
            kind: Some(kind),
            roles: Vec::new(),
            grants,
            read_grants: Vec::new(),
            publish_grants: Vec::new(),
            yank_grants: Vec::new(),
            delete_grants: Vec::new(),
            secret: None,
            resolve_migration_issues: None,
        }
    }

    /// A credential with both roles, separate grants and the scope of its first secret.
    pub fn both(
        project: impl Into<String>,
        read_grants: Vec<Grant>,
        publish_grants: Vec<Grant>,
        secret: AddSecretRequest,
    ) -> Self {
        CreateCredentialRequest {
            project: project.into(),
            kind: None,
            roles: vec![Kind::Read, Kind::Publish],
            grants: Vec::new(),
            read_grants,
            publish_grants,
            yank_grants: Vec::new(),
            delete_grants: Vec::new(),
            secret: Some(secret),
            resolve_migration_issues: None,
        }
    }
}

/// `POST /api/v2/credentials` response.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateCredentialResponse {
    /// The created credential.
    pub credential: Credential,
    /// The full token; present only when the first secret is a `key`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// The password and one-time code enrolment; present only when the first secret is a
    /// `login`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<LoginReveal>,
}

impl fmt::Debug for CreateCredentialResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CreateCredentialResponse")
            .field("credential", &self.credential)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("login", &self.login)
            .finish()
    }
}

/// `PATCH /api/v1/credentials/<project>/secrets/<hash-prefix>` request: the description
/// and/or the scope of the entry and nothing else. At least one field must be set.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateSecretRequest {
    /// The new description: `Some(Some(text))` sets it, `Some(None)` (sent as `null`) clears
    /// it and `None` leaves it as it is.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub description: Option<Option<String>>,
    /// The new, complete list of roles the secret may use: a non-empty list of unique roles
    /// of the credential. `None` leaves it as it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<Vec<Kind>>,
}

impl UpdateSecretRequest {
    /// Sets, or with `None` clears, the description.
    pub fn description(description: Option<String>) -> Self {
        Self {
            description: Some(description),
            scope: None,
        }
    }

    /// Replaces the scope.
    pub fn scope(scope: Vec<Kind>) -> Self {
        Self {
            description: None,
            scope: Some(scope),
        }
    }
}

/// Keeps a present `null` apart from an absent field (`Some(None)` against `None`).
fn present<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

/// `PATCH /api/v2/credentials/<project>` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateGrantsRequest {
    /// The new, complete list of grants.
    pub grants: Vec<Grant>,
}

/// `PATCH /api/v2/credentials/<project>` request for credentials with roles: every field is
/// optional, at least one must be set.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateCredentialRequest {
    /// The new roles (any combination of `read`, `publish`, `yank`, `delete` and `admin`; the
    /// last admin credential keeps `admin`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roles: Option<Vec<Kind>>,
    /// The new, complete list of `read` grants.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_grants: Option<Vec<Grant>>,
    /// The new, complete list of `publish` grants.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publish_grants: Option<Vec<Grant>>,
    /// The new, complete list of `yank` grants.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub yank_grants: Option<Vec<Grant>>,
    /// The new, complete list of `delete` grants.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete_grants: Option<Vec<Grant>>,
    /// Ids of migration issues to acknowledge or discard (`/api/v2`). Fixing an inactive
    /// grant is sending the corrected grant in its role list together with its id here.
    #[serde(
        default,
        rename = "resolveMigrationIssues",
        skip_serializing_if = "Option::is_none"
    )]
    pub resolve_migration_issues: Option<Vec<String>>,
}

/// `DELETE /api/v2/credentials/<project>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteCredentialResponse {
    /// The deleted project.
    pub project: String,
    /// Always `true`.
    pub deleted: bool,
}

/// `DELETE /api/v1/credentials/<project>/secrets/<hash-prefix>` request
///.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpireSecretRequest {
    /// When the entry expires (RFC 3339 or `YYYY-MM-DD`); omitted means now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<String>,
}

/// `DELETE /api/v1/credentials/<project>/secrets/<hash-prefix>` response
///.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpireSecretResponse {
    /// The updated entry.
    pub secret: AuthEntry,
}

/// Parses an RFC 3339 timestamp, or a `YYYY-MM-DD` date meaning midnight UTC.
pub fn parse_timestamp(value: &str) -> Result<OffsetDateTime> {
    if let Ok(parsed) = OffsetDateTime::parse(value, &Rfc3339) {
        return Ok(parsed);
    }
    let date_only = format!("{value}T00:00:00Z");
    OffsetDateTime::parse(&date_only, &Rfc3339)
        .map_err(|_| Error::InvalidInput(format!("invalid timestamp `{value}`")))
}

/// Formats a timestamp the way the API does: RFC 3339, UTC, second precision.
pub fn format_timestamp(value: OffsetDateTime) -> Result<String> {
    let utc = value
        .to_offset(time::UtcOffset::UTC)
        .replace_nanosecond(0)
        .map_err(|err| Error::InvalidInput(format!("invalid timestamp: {err}")))?;
    utc.format(&Rfc3339)
        .map_err(|err| Error::InvalidInput(format!("invalid timestamp: {err}")))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn grant_shorthand_with_versions() {
        let grant = Grant::parse_shorthand("npm:@acme/sdk:^2.0").unwrap();
        assert_eq!(grant.eco, Ecosystem::Npm);
        assert_eq!(grant.package, "@acme/sdk");
        assert_eq!(grant.versions, "^2.0");
    }

    #[test]
    fn grant_shorthand_defaults_versions_to_all() {
        let grant = Grant::parse_shorthand("composer:acme/*").unwrap();
        assert_eq!(grant.eco, Ecosystem::Composer);
        assert_eq!(grant.package, "acme/*");
        assert_eq!(grant.versions, "*");
    }

    #[test]
    fn grant_shorthand_splits_at_first_two_colons_only() {
        let grant = Grant::parse_shorthand("cargo:acme-core:>=1.4, <2").unwrap();
        assert_eq!(grant.package, "acme-core");
        assert_eq!(grant.versions, ">=1.4, <2");

        let grant = Grant::parse_shorthand("npm:@acme/sdk:a:b").unwrap();
        assert_eq!(grant.versions, "a:b");
    }

    #[test]
    fn grant_shorthand_round_trips_through_display() {
        for value in [
            "composer:acme/*:*",
            "npm:@acme/sdk:^2.0:false",
            "maven:com.acme:sdk:[1.0,2.0):true",
        ] {
            assert_eq!(Grant::parse_shorthand(value).unwrap().to_string(), value);
        }
    }

    #[test]
    fn full_version_expressions_survive_parse_display_and_serde() {
        let cases = [
            (
                "npm:@acme/sdk:1.* || 2.0.0-beta.*:false",
                "1.* || 2.0.0-beta.*",
                Some(false),
                None,
            ),
            (
                "composer:acme/sdk:1.2.* || 1.5.* @pre",
                "1.2.* || 1.5.* @pre",
                None,
                None,
            ),
            (
                "maven:com.acme:sdk:>=2.0.0-rc.2 <3.0.0",
                ">=2.0.0-rc.2 <3.0.0",
                None,
                None,
            ),
            (
                "nuget:Acme.SDK:1.2.0-* || =1.2.0",
                "1.2.0-* || =1.2.0",
                None,
                None,
            ),
            (
                "cargo:acme-core:1.*:false:dependency",
                "1.*",
                Some(false),
                Some(true),
            ),
        ];
        for (value, versions, transitive, dependency) in cases {
            let grant = Grant::parse_shorthand(value).unwrap();
            assert_eq!(grant.versions, versions, "{value}");
            assert_eq!(grant.transitive, transitive, "{value}");
            assert_eq!(grant.dependency, dependency, "{value}");
            assert_eq!(grant.to_string(), value);
            let json = serde_json::to_value(&grant).unwrap();
            assert_eq!(json["versions"], versions);
            let back: Grant = serde_json::from_value(json).unwrap();
            assert_eq!(back, grant);
        }
    }

    #[test]
    fn migration_issue_and_resolve_ids_use_the_wire_names() {
        let issue: MigrationIssue = serde_json::from_value(json!({
            "id": "read-3", "role": "read", "status": "unsupported",
            "original": { "eco": "npm", "package": "*", "versions": "^1.0" },
            "result": null, "reason": "no equivalent"
        }))
        .unwrap();
        assert_eq!(issue.id, "read-3");
        assert!(issue.result.is_none());

        let request = UpdateCredentialRequest {
            resolve_migration_issues: Some(vec!["read-3".into()]),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            json!({ "resolveMigrationIssues": ["read-3"] })
        );
        assert_eq!(
            serde_json::to_value(UpdateCredentialRequest::default()).unwrap(),
            json!({})
        );
    }

    #[test]
    fn error_body_keeps_optional_details() {
        let body: ErrorBody = serde_json::from_value(json!({
            "error": "gone", "message": "moved", "details": { "replacement": "/api/v2/x" }
        }))
        .unwrap();
        assert_eq!(body.details.unwrap()["replacement"], "/api/v2/x");
        let plain: ErrorBody =
            serde_json::from_value(json!({ "error": "x", "message": "y" })).unwrap();
        assert!(plain.details.is_none());
    }

    #[test]
    fn grant_shorthand_marks_dependency_grants() {
        let grant = Grant::parse_shorthand("npm:@acme/sdk:^2.0:false:dependency").unwrap();
        assert_eq!(grant.versions, "^2.0");
        assert_eq!(grant.transitive, Some(false));
        assert_eq!(grant.dependency, Some(true));
        assert_eq!(grant.to_string(), "npm:@acme/sdk:^2.0:false:dependency");
        let bare = Grant::parse_shorthand("maven:com.acme:sdk:dependency").unwrap();
        assert_eq!(bare.package, "com.acme:sdk");
        assert_eq!(bare.versions, "*");
        assert_eq!(bare.dependency, Some(true));
        assert_eq!(
            Grant::parse_shorthand("npm:@acme/sdk").unwrap().dependency,
            None
        );
        let json = serde_json::to_value(&bare).unwrap();
        assert_eq!(json["dependency"], true);
        let plain: Grant = serde_json::from_value(serde_json::json!({
            "eco": "npm", "package": "@acme/sdk", "versions": "*", "transitive": true
        }))
        .unwrap();
        assert_eq!(plain.dependency, None);
        assert!(serde_json::to_value(&plain)
            .unwrap()
            .get("dependency")
            .is_none());
    }

    #[test]
    fn grant_shorthand_reads_the_transitive_suffix() {
        let grant = Grant::parse_shorthand("npm:@acme/sdk:^2.0:false").unwrap();
        assert_eq!(grant.versions, "^2.0");
        assert_eq!(grant.transitive, Some(false));
        let grant = Grant::parse_shorthand("cargo:acme-core:>=1.4, <2:true").unwrap();
        assert_eq!(grant.versions, ">=1.4, <2");
        assert_eq!(grant.transitive, Some(true));
        assert_eq!(
            Grant::parse_shorthand("npm:@acme/sdk").unwrap().transitive,
            None
        );
    }

    #[test]
    fn grant_shorthand_keeps_the_colon_of_maven_packages() {
        let grant = Grant::parse_shorthand("maven:com.acme:sdk:[1.0,2.0)").unwrap();
        assert_eq!(grant.eco, Ecosystem::Maven);
        assert_eq!(grant.package, "com.acme:sdk");
        assert_eq!(grant.versions, "[1.0,2.0)");
        let grant = Grant::parse_shorthand("maven:com.acme:*").unwrap();
        assert_eq!(grant.package, "com.acme:*");
        assert_eq!(grant.versions, "*");
        assert!(Grant::parse_shorthand("maven:com.acme").is_err());
    }

    #[test]
    fn maven_patterns_keep_their_package_and_versions_through_display() {
        for (package, versions) in [
            ("*", "*"),
            ("*", "1.* || 2.0.0-beta.*"),
            ("com.acme.vendor:*", "*"),
            ("com.acme.vendor:sdk", "1.*"),
            ("com.acme.*:*", "*"),
            ("com.server_1.tools-2.*:*", ">=1.0.0 <2.0.0"),
            ("com.acme.*", "*"),
            ("com.acme*", "1.*"),
            ("com.acme:dependency", "*"),
        ] {
            for suffix in ["", ":false", ":dependency", ":true:dependency"] {
                let line = format!("maven:{package}:{versions}{suffix}");
                let grant = Grant::parse_shorthand(&line).unwrap();
                assert_eq!(grant.package, package, "{line}");
                assert_eq!(grant.versions, versions, "{line}");
                assert_eq!(grant.to_string(), line);
            }
        }
        assert_eq!(
            Grant::parse_shorthand("maven:*").unwrap().to_string(),
            "maven:*:*"
        );
        let coord = Grant::parse_shorthand("maven:com.acme:dependency").unwrap();
        assert_eq!(coord.package, "com.acme:dependency");
        assert_eq!(coord.dependency, None);
    }

    #[test]
    fn grant_transitive_is_omitted_from_requests_unless_set() {
        let grant = Grant::parse_shorthand("composer:acme/*").unwrap();
        let value = serde_json::to_value(&grant).unwrap();
        assert_eq!(
            value,
            json!({ "eco": "composer", "package": "acme/*", "versions": "*" })
        );
        let read: Grant = serde_json::from_value(json!({
            "eco": "npm", "package": "@acme/sdk", "versions": "^2.0", "transitive": false
        }))
        .unwrap();
        assert_eq!(read.transitive, Some(false));
    }

    #[test]
    fn grant_shorthand_rejects_invalid_values() {
        for value in [
            "",
            "composer",
            ":acme/sdk",
            "composer::*",
            "composer:acme/*x:*",
            "composer:acme/sdk:",
            "npm:@acme/ sdk",
            "npm:com.acme.*.*:*",
            "maven:*:*:*",
            "maven:com.acme*:*:*",
            "maven:com..acme.*:*:*",
            "maven:com/acme.*:*:*",
            "maven:com.acme.*:sdk:*",
            "maven:com.acme.*:*:",
            "maven:com.acme.*:*:*:*",
        ] {
            assert!(
                matches!(Grant::parse_shorthand(value), Err(Error::InvalidInput(_))),
                "{value} should be rejected"
            );
        }
    }

    #[test]
    fn version_info_uses_camel_case() {
        let info: VersionInfo = serde_json::from_value(
            json!({ "version": "0.4.0", "minClientVersion": "0.1.0", "schemaVersion": 1 }),
        )
        .unwrap();
        assert_eq!(info.min_client_version, "0.1.0");
        assert_eq!(info.schema_version, 1);
    }

    #[test]
    fn publish_init_request_matches_contract() {
        let request = PublishInitRequest {
            eco: Ecosystem::Npm,
            name: "@acme/sdk".into(),
            version: "2.3.1".into(),
            files: vec![PublishFile {
                name: "sdk-2.3.1.tgz".into(),
                size: 48213,
                sha256: "9f".repeat(32),
                role: Some("archive".into()),
                labels: BTreeMap::new(),
            }],
            manifest: json!({ "name": "@acme/sdk", "version": "2.3.1" }),
            tag: None,
            append: None,
        };
        let value = serde_json::to_value(&request).unwrap();
        assert_eq!(value["eco"], "npm");
        assert_eq!(
            value["files"],
            json!([{ "name": "sdk-2.3.1.tgz", "size": 48213, "sha256": "9f".repeat(32), "role": "archive" }])
        );
        assert!(value.get("tag").is_none());
        assert!(value.get("append").is_none());
    }

    #[test]
    fn generic_init_request_carries_labels_and_append() {
        let request = PublishInitRequest {
            eco: Ecosystem::Npm,
            name: "tools/cli".into(),
            version: "1.0.0".into(),
            files: vec![PublishFile {
                name: "cli-linux.tar.gz".into(),
                size: 1,
                sha256: "ab".repeat(32),
                role: None,
                labels: BTreeMap::from([("os".to_owned(), "linux".to_owned())]),
            }],
            manifest: json!({}),
            tag: None,
            append: Some(true),
        };
        let value = serde_json::to_value(&request).unwrap();
        assert_eq!(value["files"][0]["labels"], json!({ "os": "linux" }));
        assert!(value["files"][0].get("role").is_none());
        assert_eq!(value["append"], true);
    }

    #[test]
    fn publish_init_response_parses_and_hides_urls_in_debug() {
        let response: PublishInitResponse = serde_json::from_value(json!({
            "uploadId": "01JBX9T6Q4ZK3M8N2P5R7S9V0W",
            "expires": "2026-10-28T10:22:00Z",
            "uploads": [{
                "name": "sdk-2.3.1.tgz",
                "putUrl": "https://r2.example/_staging/x?X-Amz-Signature=secret",
                "headers": { "content-length": "48213", "x-amz-checksum-sha256": "nyx=" }
            }]
        }))
        .unwrap();
        assert_eq!(response.upload_id, "01JBX9T6Q4ZK3M8N2P5R7S9V0W");
        assert_eq!(response.uploads[0].headers["content-length"], "48213");
        assert_eq!(
            response.expires_at().unwrap().unix_timestamp(),
            1_793_182_920
        );
        assert!(!format!("{response:?}").contains("secret"));
    }

    #[test]
    fn commit_response_lists_files() {
        let response: PublishCommitResponse = serde_json::from_value(json!({
            "eco": "npm", "name": "@acme/sdk", "version": "2.3.1",
            "url": "https://packages.example.com/npm/@acme/sdk/-/sdk-2.3.1.tgz",
            "files": [{ "name": "sdk-2.3.1.tgz", "url": "https://packages.example.com/npm/@acme/sdk/-/sdk-2.3.1.tgz" }]
        }))
        .unwrap();
        assert_eq!(response.files[0].name, "sdk-2.3.1.tgz");
    }

    #[test]
    fn commit_response_accepts_files_without_url() {
        let body = json!({
            "eco": "nuget", "name": "acme.sdk", "version": "1.2.0",
            "url": "https://packages.example.com/nuget/flat/acme.sdk/1.2.0/acme.sdk.1.2.0.nupkg",
            "files": [
                { "name": "acme.sdk.1.2.0.nupkg", "url": "https://packages.example.com/nuget/flat/acme.sdk/1.2.0/acme.sdk.1.2.0.nupkg" },
                { "name": "acme.sdk.1.2.0.snupkg", "url": null }
            ]
        });
        let response: PublishCommitResponse = serde_json::from_value(body.clone()).unwrap();
        assert!(response.files[0].url.is_some());
        assert_eq!(response.files[1].url, None);
        // `--json` prints the body as received.
        assert_eq!(serde_json::to_value(&response).unwrap(), body);
    }

    #[test]
    fn commit_request_uses_camel_case() {
        let value = serde_json::to_value(PublishCommitRequest {
            upload_id: "abc".into(),
        })
        .unwrap();
        assert_eq!(value, json!({ "uploadId": "abc" }));
    }

    #[test]
    fn credential_list_parses_key_and_gh_entries() {
        let list: CredentialList = serde_json::from_value(json!({
            "credentials": [{
                "project": "shop-frontend",
                "kind": "read",
                "auth": [
                    { "id": "3f9a1c0b7d2e", "type": "key", "created": "2026-10-28T09:00:00Z", "expires": null },
                    { "id": "c08e5b1f9a27", "type": "gh", "repository": "acme/shop-frontend",
                      "ref": "refs/heads/main", "workflow": null,
                      "created": "2026-10-28T09:05:00Z", "expires": "2026-11-11T00:00:00Z" },
                    { "id": "000000000000", "type": "future", "created": "2026-10-28T09:05:00Z", "expires": null }
                ],
                "grants": [{ "eco": "cargo", "package": "acme-core", "versions": ">=1.4, <2" }]
            }]
        }))
        .unwrap();
        let credential = &list.credentials[0];
        assert_eq!(credential.kind, Kind::Read);
        assert_eq!(credential.auth[0].secret_type, SecretType::Key);
        assert_eq!(
            credential.auth[1].git_ref.as_deref(),
            Some("refs/heads/main")
        );
        assert_eq!(credential.auth[2].secret_type, SecretType::Other);
        assert_eq!(credential.grants[0].eco, Ecosystem::Cargo);
    }

    #[test]
    fn credential_with_both_roles_parses_scopes_and_per_role_grants() {
        let credential: Credential = serde_json::from_value(json!({
            "project": "acme-sdk",
            "kind": "read",
            "roles": ["read", "publish"],
            "auth": [
                { "id": "3f9a1c0b7d2e", "type": "key", "scope": ["read"],
                  "created": "2026-10-28T09:00:00Z", "expires": null },
                { "id": "c08e5b1f9a27", "type": "gh", "scope": ["publish"],
                  "repository": "acme/acme-sdk", "ref": "refs/tags/v*", "workflow": null,
                  "created": "2026-10-28T09:05:00Z", "expires": null }
            ],
            "grants": [{ "eco": "cargo", "package": "acme-core", "versions": "*" }],
            "read_grants": [{ "eco": "cargo", "package": "acme-core", "versions": "*" }],
            "publish_grants": [{ "eco": "cargo", "package": "acme-sdk", "versions": "*" }]
        }))
        .unwrap();
        assert_eq!(credential.held_roles(), vec![Kind::Read, Kind::Publish]);
        assert_eq!(credential.auth[0].scope, vec![Kind::Read]);
        assert_eq!(credential.auth[1].scope, vec![Kind::Publish]);
        assert_eq!(credential.read_grants[0].package, "acme-core");
        assert_eq!(credential.publish_grants[0].package, "acme-sdk");
    }

    #[test]
    fn credential_from_a_registry_without_roles_has_its_kind_as_only_role() {
        let credential: Credential = serde_json::from_value(json!({
            "project": "ci", "kind": "publish",
            "auth": [{ "id": "3f9a1c0b7d2e", "type": "key",
                       "created": "2026-10-28T09:00:00Z", "expires": null }],
            "grants": []
        }))
        .unwrap();
        assert_eq!(credential.held_roles(), vec![Kind::Publish]);
        assert!(credential.auth[0].scope.is_empty());
        assert!(credential.read_grants.is_empty());
    }

    #[test]
    fn whoami_reports_roles_and_the_grants_of_each() {
        let both: Whoami = serde_json::from_value(json!({
            "project": "acme-sdk", "kind": "read", "grants": [],
            "roles": ["read", "publish"],
            "access": {
                "read": [{ "eco": "npm", "package": "@acme/sdk", "versions": "*" }],
                "publish": []
            }
        }))
        .unwrap();
        assert_eq!(both.token_roles(), vec![Kind::Read, Kind::Publish]);
        let sections = both.role_grants();
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].0, Kind::Read);
        assert_eq!(sections[0].1.len(), 1);
        assert_eq!(sections[1].0, Kind::Publish);
        assert!(sections[1].1.is_empty());
    }

    #[test]
    fn whoami_reports_the_yank_and_delete_roles_with_their_grants() {
        let whoami: Whoami = serde_json::from_value(json!({
            "project": "cleaner", "kind": "yank", "grants": [],
            "roles": ["yank", "delete"],
            "access": {
                "yank": [{ "eco": "npm", "package": "@acme/*", "versions": "*" }],
                "delete": []
            }
        }))
        .unwrap();
        assert_eq!(whoami.token_roles(), vec![Kind::Yank, Kind::Delete]);
        let sections = whoami.role_grants();
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].0, Kind::Yank);
        assert_eq!(sections[0].1.len(), 1);
        assert_eq!(sections[1].0, Kind::Delete);
        assert!(sections[1].1.is_empty());
    }

    #[test]
    fn a_credential_with_yank_and_delete_grants_round_trips() {
        let credential: Credential = serde_json::from_value(json!({
            "project": "cleaner", "kind": "yank", "grants": [], "auth": [],
            "roles": ["yank", "delete"],
            "yank_grants": [{ "eco": "cargo", "package": "acme-core", "versions": "*" }],
            "delete_grants": [{ "eco": "cargo", "package": "acme-core", "versions": "*" }]
        }))
        .unwrap();
        assert_eq!(credential.held_roles(), vec![Kind::Yank, Kind::Delete]);
        assert_eq!(credential.yank_grants.len(), 1);
        assert_eq!(credential.delete_grants.len(), 1);
        let request = UpdateCredentialRequest {
            yank_grants: Some(vec![]),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            json!({ "yank_grants": [] })
        );
    }

    #[test]
    fn whoami_of_a_yank_or_delete_login_lists_its_operations() {
        let whoami: Whoami = serde_json::from_value(json!({
            "project": "root", "kind": "admin", "grants": [], "roles": ["admin"],
            "access": {},
            "ops": [
                { "op": "yank", "eco": "npm", "package": "@acme/sdk", "version": "2.3.1" },
                { "op": "delete", "eco": "cargo", "package": "acme-core" }
            ]
        }))
        .unwrap();
        assert_eq!(whoami.token_roles(), vec![Kind::Admin]);
        assert_eq!(whoami.ops.len(), 2);
        assert_eq!(whoami.ops[0].version.as_deref(), Some("2.3.1"));
        assert_eq!(whoami.ops[1].version, None);
        let back = serde_json::to_value(&whoami).unwrap();
        assert_eq!(
            back["ops"][1],
            json!({ "op": "delete", "eco": "cargo", "package": "acme-core" })
        );
    }

    #[test]
    fn whoami_of_a_publish_login_lists_its_versions() {
        let whoami: Whoami = serde_json::from_value(json!({
            "project": "ci", "kind": "publish",
            "grants": [{ "eco": "composer", "package": "acme/*", "versions": "*" }],
            "roles": ["publish"],
            "access": { "publish": [{ "eco": "composer", "package": "acme/*", "versions": "*" }] },
            "scopes": [{ "eco": "composer", "package": "acme/sdk", "version": "1.4.0" }]
        }))
        .unwrap();
        assert_eq!(whoami.scopes.len(), 1);
        assert_eq!(whoami.scopes[0].package, "acme/sdk");
        assert_eq!(whoami.scopes[0].version, "1.4.0");
        assert!(whoami.ops.is_empty());
        let back = serde_json::to_value(&whoami).unwrap();
        assert_eq!(back["scopes"][0]["version"], "1.4.0");
    }

    #[test]
    fn whoami_from_a_registry_without_roles_falls_back_to_kind_and_grants() {
        let legacy: Whoami = serde_json::from_value(json!({
            "project": "ci", "kind": "publish",
            "grants": [{ "eco": "npm", "package": "@acme/sdk", "versions": "*" }]
        }))
        .unwrap();
        assert_eq!(legacy.token_roles(), vec![Kind::Publish]);
        let sections = legacy.role_grants();
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].0, Kind::Publish);
        let admin: Whoami =
            serde_json::from_value(json!({ "project": "root", "kind": "admin", "grants": [] }))
                .unwrap();
        assert!(admin.role_grants().is_empty());
    }

    #[test]
    fn whoami_of_an_admin_that_also_reads_reports_both_roles_and_the_read_grants() {
        let whoami: Whoami = serde_json::from_value(json!({
            "project": "ops", "kind": "admin", "grants": [],
            "roles": ["read", "admin"],
            "access": { "read": [{ "eco": "npm", "package": "@acme/sdk", "versions": "*" }] }
        }))
        .unwrap();
        assert_eq!(whoami.token_roles(), vec![Kind::Read, Kind::Admin]);
        let sections = whoami.role_grants();
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].0, Kind::Read);
    }

    #[test]
    fn create_credential_with_both_roles_serializes_roles_grants_and_scope() {
        let mut secret = AddSecretRequest::key(None);
        secret.scope = vec![Kind::Read];
        let request = CreateCredentialRequest::both(
            "acme-sdk",
            vec![Grant::parse_shorthand("cargo:acme-core").unwrap()],
            vec![Grant::parse_shorthand("cargo:acme-sdk").unwrap()],
            secret,
        );
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            json!({
                "project": "acme-sdk",
                "roles": ["read", "publish"],
                "read_grants": [{ "eco": "cargo", "package": "acme-core", "versions": "*" }],
                "publish_grants": [{ "eco": "cargo", "package": "acme-sdk", "versions": "*" }],
                "secret": { "type": "key", "scope": ["read"] }
            })
        );
    }

    #[test]
    fn update_credential_request_sends_only_what_is_set() {
        let request = UpdateCredentialRequest {
            roles: Some(vec![Kind::Read, Kind::Publish]),
            publish_grants: Some(vec![Grant::parse_shorthand("cargo:acme-sdk").unwrap()]),
            ..UpdateCredentialRequest::default()
        };
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            json!({
                "roles": ["read", "publish"],
                "publish_grants": [{ "eco": "cargo", "package": "acme-sdk", "versions": "*" }]
            })
        );
    }

    #[test]
    fn auth_entries_carry_a_description_and_the_login_type() {
        let list: CredentialList = serde_json::from_value(json!({
            "credentials": [{
                "project": "ops",
                "kind": "admin",
                "auth": [
                    { "id": "5d3b8e21c7f0", "type": "login", "totp": true, "description": "Ops lead",
                      "created": "2026-10-28T09:00:00Z", "expires": null },
                    { "id": "3f9a1c0b7d2e", "type": "key", "description": null,
                      "created": "2026-10-28T09:00:00Z", "expires": null },
                    { "id": "c08e5b1f9a27", "type": "gh", "repository": "acme/shop",
                      "created": "2026-10-28T09:05:00Z", "expires": null }
                ],
                "grants": []
            }]
        }))
        .unwrap();
        let auth = &list.credentials[0].auth;
        assert_eq!(auth[0].secret_type, SecretType::Login);
        assert_eq!(auth[0].totp, Some(true));
        assert_eq!(auth[0].description.as_deref(), Some("Ops lead"));
        assert_eq!(auth[1].description, None);
        assert_eq!(auth[2].description, None);
        assert_eq!(SecretType::Login.as_str(), "login");
    }

    #[test]
    fn add_secret_request_serializes_the_new_fields_only_when_set() {
        let mut request = AddSecretRequest::key(None);
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            json!({ "type": "key" })
        );
        request.secret_type = SecretType::Login;
        request.password = Some("correct-horse-battery".into());
        request.totp = Some(true);
        request.description = Some("Jane".into());
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            json!({
                "type": "login",
                "description": "Jane",
                "password": "correct-horse-battery",
                "totp": true
            })
        );
        let mut edit = AddSecretRequest::key(None);
        edit.secret_type = SecretType::Gh;
        edit.repository = Some("acme/shop".into());
        edit.replaces = Some("c08e5b1f9a27".into());
        assert_eq!(
            serde_json::to_value(&edit).unwrap(),
            json!({ "type": "gh", "replaces": "c08e5b1f9a27", "repository": "acme/shop" })
        );
    }

    #[test]
    fn a_login_reveal_is_parsed_and_never_printed() {
        let response: AddSecretResponse = serde_json::from_value(json!({
            "secret": { "id": "5d3b8e21c7f0", "type": "login", "totp": true,
                        "created": "2026-10-28T09:10:00Z", "expires": null },
            "login": {
                "password": "Hq3vN8xZk1Lp6RtY0wUe5mCa",
                "totp": { "secret": "JBSWY3DPEHPK3PXP",
                          "otpauth_uri": "otpauth://totp/registry:ops?secret=JBSWY3DPEHPK3PXP" }
            }
        }))
        .unwrap();
        let login = response.login.as_ref().unwrap();
        assert_eq!(login.password, "Hq3vN8xZk1Lp6RtY0wUe5mCa");
        assert_eq!(login.totp.as_ref().unwrap().secret, "JBSWY3DPEHPK3PXP");
        let shown = format!("{response:?}");
        for secret in ["Hq3vN8xZk1Lp6RtY0wUe5mCa", "JBSWY3DPEHPK3PXP"] {
            assert!(!shown.contains(secret), "{shown}");
        }
    }

    #[test]
    fn update_secret_request_sends_only_what_is_set() {
        assert_eq!(
            serde_json::to_value(UpdateSecretRequest::description(Some("note".into()))).unwrap(),
            json!({ "description": "note" })
        );
        assert_eq!(
            serde_json::to_value(UpdateSecretRequest::description(None)).unwrap(),
            json!({ "description": null })
        );
        assert_eq!(
            serde_json::to_value(UpdateSecretRequest::scope(vec![Kind::Read, Kind::Publish]))
                .unwrap(),
            json!({ "scope": ["read", "publish"] })
        );
        let both = UpdateSecretRequest {
            description: Some(Some("laptop".into())),
            scope: Some(vec![Kind::Admin]),
        };
        assert_eq!(
            serde_json::to_value(both).unwrap(),
            json!({ "description": "laptop", "scope": ["admin"] })
        );
    }

    #[test]
    fn update_secret_request_keeps_null_apart_from_absent() {
        let request: UpdateSecretRequest = serde_json::from_value(json!({})).unwrap();
        assert_eq!(request, UpdateSecretRequest::default());
        let request: UpdateSecretRequest =
            serde_json::from_value(json!({ "description": null })).unwrap();
        assert_eq!(request.description, Some(None));
    }

    #[test]
    fn auth_entry_activity_follows_expiry() {
        let now = parse_timestamp("2026-10-28T10:00:00Z").unwrap();
        let mut entry = AuthEntry {
            id: "3f9a1c0b7d2e".into(),
            secret_type: SecretType::Key,
            created: "2026-10-28T09:00:00Z".into(),
            expires: None,
            scope: Vec::new(),
            description: None,
            totp: None,
            repository: None,
            git_ref: None,
            workflow: None,
        };
        assert!(entry.is_active(now));
        entry.expires = Some("2026-10-28T09:59:59Z".into());
        assert!(!entry.is_active(now));
        entry.expires = Some("2026-11-11".into());
        assert!(entry.is_active(now));
    }

    #[test]
    fn create_credential_request_omits_default_secret() {
        let request = CreateCredentialRequest::single(
            "shop-frontend",
            Kind::Read,
            vec![Grant::parse_shorthand("composer:acme/*:*").unwrap()],
        );
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            json!({
                "project": "shop-frontend",
                "kind": "read",
                "grants": [{ "eco": "composer", "package": "acme/*", "versions": "*" }]
            })
        );
    }

    #[test]
    fn add_secret_request_serializes_type_and_expiry() {
        let request = AddSecretRequest::key(Some("2026-11-11".into()));
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            json!({ "type": "key", "expires": "2026-11-11" })
        );
    }

    #[test]
    fn responses_with_tokens_hide_them_in_debug() {
        let response: CreateCredentialResponse = serde_json::from_value(json!({
            "credential": { "project": "p1", "kind": "admin", "auth": [], "grants": [] },
            "token": "p1:supersecret"
        }))
        .unwrap();
        assert_eq!(response.token.as_deref(), Some("p1:supersecret"));
        assert!(!format!("{response:?}").contains("supersecret"));
    }

    #[test]
    fn yank_response_flattens_version_fields() {
        let response: YankResponse = serde_json::from_value(json!({
            "eco": "npm", "name": "@acme/sdk", "version": "2.3.1",
            "published": "2026-10-28T10:12:00Z", "yanked": true,
            "files": [{ "name": "sdk-2.3.1.tgz", "size": 48213, "sha256": "9f2c", "role": "archive" }]
        }))
        .unwrap();
        assert!(response.version.yanked);
        assert_eq!(response.version.version, "2.3.1");
        assert_eq!(response.version.files[0].role.as_deref(), Some("archive"));
    }

    #[test]
    fn package_listing_keeps_digests_and_dependencies() {
        let body = json!({
            "eco": "maven", "name": "com.acme:sdk",
            "versions": [{
                "version": "1.4.0", "published": "2026-10-28T10:12:00Z", "yanked": false,
                "files": [{
                    "name": "sdk-1.4.0.jar", "size": 3, "sha256": "ab", "role": "archive",
                    "digests": { "md5": "cd", "sha1": "ef", "sha512": "01" }
                }]
            }],
            "dependencies": [
                { "name": "com.acme:core", "constraints": ["[1.2.0]"], "versions": ["1.2.0"] }
            ]
        });
        let entry: PackageEntry = serde_json::from_value(body.clone()).unwrap();
        assert_eq!(entry.versions[0].files[0].digests["sha1"], "ef");
        assert_eq!(
            entry.dependencies.as_ref().unwrap()[0].constraints,
            ["[1.2.0]"]
        );
        assert_eq!(serde_json::to_value(&entry).unwrap(), body);
    }

    #[test]
    fn delete_package_response_uses_camel_case() {
        let response: DeletePackageResponse = serde_json::from_value(json!({
            "eco": "composer", "name": "acme/sdk", "deletedVersions": ["1.2.0", "1.1.0"]
        }))
        .unwrap();
        assert_eq!(response.deleted_versions, ["1.2.0", "1.1.0"]);
    }

    #[test]
    fn grant_shorthand_refuses_an_ecosystem_this_build_does_not_know() {
        for (value, eco) in [("deb:acme/app:*", "deb"), ("NPM:@acme/sdk", "NPM")] {
            let err = Grant::parse_shorthand(value).unwrap_err();
            assert!(
                matches!(&err, Error::UnsupportedEcosystem { eco: name } if name == eco),
                "{value}: {err}"
            );
            assert!(err
                .to_string()
                .contains("this version of sreg does not support"));
            assert!(err.to_string().contains("upgrade sreg"));
        }
    }

    #[test]
    fn grant_shorthand_reads_oci_repositories_and_subtrees() {
        for (value, package, versions) in [
            ("oci:acme/api", "acme/api", "*"),
            ("oci:acme/*:1.*", "acme/*", "1.*"),
            ("oci:acme/**:1.* || =main", "acme/**", "1.* || =main"),
        ] {
            let grant = Grant::parse_shorthand(value).unwrap();
            assert_eq!(grant.eco, Ecosystem::Oci);
            assert_eq!(
                (grant.package.as_str(), grant.versions.as_str()),
                (package, versions)
            );
        }
        for value in [
            "oci:**",
            "oci:/**",
            "oci:a*/**",
            "oci:acme/***",
            "npm:acme/**",
        ] {
            assert!(Grant::parse_shorthand(value).is_err(), "{value}");
        }
    }

    #[test]
    fn oci_versions_and_steps_keep_every_field() {
        let version = json!({
            "version": "1.4.2", "published": "2026-10-28T10:12:00Z", "yanked": false,
            "files": [],
            "oci": {
                "digest": "sha256:ab", "mediaType": "application/vnd.oci.image.index.v1+json",
                "kind": "image", "tags": ["1", "stable"]
            }
        });
        let parsed: VersionEntry = serde_json::from_value(version.clone()).unwrap();
        assert_eq!(parsed.oci.as_ref().unwrap().tags, ["1", "stable"]);
        assert_eq!(serde_json::to_value(&parsed).unwrap(), version);

        let gc = json!({
            "eco": "oci", "name": "acme/api", "dryRun": true, "scanned": 5, "candidates": 1,
            "deleted": 0, "cursor": null
        });
        let parsed: GcResponse = serde_json::from_value(gc.clone()).unwrap();
        assert_eq!(serde_json::to_value(&parsed).unwrap(), gc);
    }

    #[test]
    fn a_grant_of_an_unknown_ecosystem_is_kept_as_sent() {
        let body = json!({
            "eco": "deb", "package": "acme/*", "versions": "*", "transitive": false
        });
        let grant: Grant = serde_json::from_value(body.clone()).unwrap();
        assert_eq!(grant.eco.as_str(), "deb");
        assert_eq!(grant.eco.known(), None);
        assert_eq!(grant.to_string(), "deb:acme/*:*:false");
        assert_eq!(serde_json::to_value(&grant).unwrap(), body);
    }

    #[test]
    fn whoami_keeps_unknown_ecosystems_everywhere() {
        let grants = json!([
            { "eco": "npm", "package": "@acme/sdk", "versions": "^2.0", "transitive": true },
            { "eco": "deb", "package": "acme/*", "versions": "*", "transitive": true }
        ]);
        let body = json!({
            "project": "ci", "kind": "read", "grants": grants,
            "roles": ["read", "publish", "yank", "delete"],
            "access": {
                "read": grants, "publish": grants, "yank": grants, "delete": grants
            },
            "scopes": [
                { "eco": "deb", "package": "acme/app", "version": "1.4.0" },
                { "eco": "composer", "package": "acme/sdk", "version": "1.4.0" }
            ],
            "ops": [
                { "op": "yank", "eco": "deb", "package": "acme/app", "version": "1.4.0" },
                { "op": "delete", "eco": "cargo", "package": "acme-core" }
            ]
        });
        let whoami: Whoami = serde_json::from_value(body.clone()).unwrap();
        assert_eq!(whoami.grants[0].eco, Ecosystem::Npm);
        assert_eq!(whoami.grants[1].eco.as_str(), "deb");
        for (_, grants) in whoami.role_grants() {
            assert_eq!(grants[1].eco.as_str(), "deb");
        }
        assert_eq!(whoami.scopes[0].eco.as_str(), "deb");
        assert_eq!(whoami.scopes[1].eco, Ecosystem::Composer);
        assert_eq!(whoami.ops[0].eco.as_str(), "deb");
        assert_eq!(serde_json::to_value(&whoami).unwrap(), body);
    }

    #[test]
    fn package_lists_keep_packages_of_unknown_ecosystems() {
        let body = json!({ "packages": [
            { "eco": "composer", "name": "acme/sdk", "versions": [] },
            { "eco": "deb", "name": "acme/app", "versions": [{
                "version": "1.0.0", "published": "2026-10-28T10:12:00Z", "yanked": false,
                "files": [{ "name": "manifest.json", "size": 2, "sha256": "ab" }]
            }] }
        ] });
        let list: PackageList = serde_json::from_value(body.clone()).unwrap();
        assert_eq!(list.packages[0].eco, Ecosystem::Composer);
        assert_eq!(list.packages[1].eco.to_string(), "deb");
        assert_eq!(list.packages[1].versions[0].version, "1.0.0");
        assert_eq!(serde_json::to_value(&list).unwrap(), body);
    }

    #[test]
    fn credentials_keep_grants_of_unknown_ecosystems() {
        let grants = json!([
            { "eco": "deb", "package": "acme/*", "versions": "*", "transitive": true },
            { "eco": "maven", "package": "org.acme:*", "versions": "*", "transitive": true }
        ]);
        let body = json!({ "credentials": [{
            "project": "ci", "kind": "read",
            "roles": ["read", "publish", "yank", "delete"],
            "auth": [], "grants": grants,
            "read_grants": grants, "publish_grants": grants,
            "yank_grants": grants, "delete_grants": grants
        }] });
        let list: CredentialList = serde_json::from_value(body.clone()).unwrap();
        let credential = &list.credentials[0];
        assert_eq!(credential.read_grants[0].eco.as_str(), "deb");
        assert_eq!(credential.delete_grants[1].eco, Ecosystem::Maven);
        assert_eq!(serde_json::to_value(&list).unwrap(), body);

        // The grants read from the registry can be sent back unchanged.
        let update = UpdateGrantsRequest {
            grants: credential.grants.clone(),
        };
        assert_eq!(serde_json::to_value(&update).unwrap()["grants"], grants);
    }

    #[test]
    fn migration_issues_and_dependency_grants_keep_unknown_ecosystems() {
        let deb = json!({
            "eco": "deb", "package": "acme/base", "versions": "1.*",
            "transitive": false, "dependency": true
        });
        let npm = json!({ "eco": "npm", "package": "@acme/sdk", "versions": "^2.0" });
        let body = json!({
            "project": "ci", "kind": "read", "roles": ["read"], "auth": [],
            "grants": [npm, deb], "read_grants": [npm, deb],
            "migrationIssues": [
                { "id": "read-0", "role": "read", "status": "narrowed",
                  "original": deb, "result": deb, "reason": "narrower" },
                { "id": "read-1", "role": "read", "status": "unsupported",
                  "original": deb, "result": null, "reason": "no translation" },
                { "id": "read-2", "role": "read", "status": "narrowed",
                  "original": npm, "result": npm, "reason": "narrower" }
            ]
        });
        let credential: Credential = serde_json::from_value(body.clone()).unwrap();
        let issues = &credential.migration_issues;
        assert_eq!(issues[0].original.eco.as_str(), "deb");
        assert_eq!(issues[0].result.as_ref().unwrap().eco.as_str(), "deb");
        assert_eq!(issues[2].original.eco, Ecosystem::Npm);
        assert_eq!(
            credential.grants[1].to_string(),
            "deb:acme/base:1.*:false:dependency"
        );
        assert_eq!(serde_json::to_value(&credential).unwrap(), body);
    }

    #[test]
    fn single_package_responses_keep_an_unknown_ecosystem() {
        let yank = json!({
            "eco": "deb", "name": "acme/app", "version": "1.0.0",
            "published": "2026-10-28T10:12:00Z", "yanked": true, "files": []
        });
        let parsed: YankResponse = serde_json::from_value(yank.clone()).unwrap();
        assert_eq!(serde_json::to_value(&parsed).unwrap(), yank);

        let deleted = json!({
            "eco": "deb", "name": "acme/app", "version": "1.0.0", "deleted": true
        });
        let parsed: DeleteVersionResponse = serde_json::from_value(deleted.clone()).unwrap();
        assert_eq!(serde_json::to_value(&parsed).unwrap(), deleted);

        let package = json!({ "eco": "deb", "name": "acme/app", "deletedVersions": ["1.0.0"] });
        let parsed: DeletePackageResponse = serde_json::from_value(package.clone()).unwrap();
        assert_eq!(serde_json::to_value(&parsed).unwrap(), package);

        let reindex = json!({ "eco": "deb", "name": "acme/app", "manifests": 3 });
        let parsed: ReindexResponse = serde_json::from_value(reindex.clone()).unwrap();
        assert_eq!(serde_json::to_value(&parsed).unwrap(), reindex);

        let commit = json!({
            "eco": "deb", "name": "acme/app", "version": "1.0.0",
            "url": "https://packages.example.com/x", "files": []
        });
        let parsed: PublishCommitResponse = serde_json::from_value(commit.clone()).unwrap();
        assert_eq!(parsed.eco.as_str(), "deb");
        assert_eq!(serde_json::to_value(&parsed).unwrap(), commit);
    }

    #[test]
    fn requests_that_act_on_an_ecosystem_refuse_an_unknown_one() {
        let init = json!({
            "eco": "deb", "name": "acme/app", "version": "1.0.0", "files": [], "manifest": {}
        });
        assert!(serde_json::from_value::<PublishInitRequest>(init).is_err());
        let scope = json!({ "eco": "deb", "package": "acme/app", "version": "1.0.0" });
        assert!(serde_json::from_value::<crate::login::PublishScope>(scope.clone()).is_err());
        assert!(serde_json::from_value::<crate::login::PackageScope>(scope).is_err());
    }

    #[test]
    fn timestamps_parse_dates_and_format_without_fraction() {
        let parsed = parse_timestamp("2026-11-11").unwrap();
        assert_eq!(format_timestamp(parsed).unwrap(), "2026-11-11T00:00:00Z");
        let precise = parse_timestamp("2026-10-28T10:12:00.123Z").unwrap();
        assert_eq!(format_timestamp(precise).unwrap(), "2026-10-28T10:12:00Z");
        assert!(parse_timestamp("tomorrow").is_err());
    }
}
