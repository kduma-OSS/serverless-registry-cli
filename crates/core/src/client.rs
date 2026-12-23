//! HTTP client of the registry API (`/api/v1` and, for credential management, `/api/v2`).
//!
//! Every request carries `User-Agent: sreg/<version>`, `X-Client-Version`,
//! `Accept: application/json` and, when a token is configured,
//! `Authorization: Bearer <token>`. Error responses are mapped to [`Error`]:
//! `426` to [`Error::ClientTooOld`], `409 version_exists` to [`Error::VersionExists`],
//! `409 file_exists` to [`Error::FileExists`], `410 gone` to [`Error::Gone`] and everything
//! else to [`Error::Api`].
//!
//! Credential management (list, create, get, update, delete) lives under `/api/v2` since
//! Worker 0.6.0; secrets, `whoami`, `version`, packages, publishing and login stay on
//! `/api/v1`. When a `/api/v2` call answers `404 not_found`, the client asks
//! `GET /api/v1/version` once: a Worker without `v2` in `apiVersions` yields
//! [`Error::WorkerTooOld`], otherwise the original error is returned. A `/api/v2` call is
//! never retried through `/api/v1`.
//!
//! A short-lived token can expire while a large upload runs. With [`Client::with_renewal`]
//! the client then gets a new one and repeats the refused request (`docs/api.md` 6.5).

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, AUTHORIZATION, RETRY_AFTER};
use reqwest::{Method, StatusCode};
use serde::de::DeserializeOwned;
use serde::Serialize;
use url::Url;

use crate::error::{Error, Result};
use crate::models::{
    AddSecretRequest, AddSecretResponse, CreateCredentialRequest, CreateCredentialResponse,
    Credential, CredentialList, DeleteCredentialResponse, DeletePackageResponse, DeleteTagResponse,
    DeleteVersionResponse, ErrorBody, ExpireSecretRequest, ExpireSecretResponse, GcRequest,
    GcResponse, GenericAmbiguousBody, GenericFeedVersion, Grant, PackageEntry, PackageList,
    PruneRequest, PruneResponse, PublishCommitRequest, PublishCommitResponse, PublishInitRequest,
    PublishInitResponse, ReindexResponse, SetTagRequest, SetTagResponse, UpdateCredentialRequest,
    UpdateGrantsRequest, UpdateSecretRequest, VersionInfo, Whoami, YankResponse,
};
use crate::packager::Ecosystem;
use crate::retry::{is_retryable, RetryPolicy};

/// Request header carrying the client's own version.
pub const CLIENT_VERSION_HEADER: &str = "x-client-version";

/// Response header carrying the oldest client version the registry supports.
pub const MIN_CLIENT_VERSION_HEADER: &str = "x-min-client-version";

/// Time allowed to establish a connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Time allowed for a whole API request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Time allowed for `publish/commit`, which copies the archive inside the registry.
const COMMIT_TIMEOUT: Duration = Duration::from_secs(300);

/// Default wait for a `429` without `Retry-After`.
const DEFAULT_RETRY_AFTER: Duration = Duration::from_secs(10);

/// Longest wait honoured for `Retry-After`.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

/// How often a request that changes a package is sent when the registry keeps answering
/// `429 rate_limited`: such an answer means that nothing was done, so the same request is
/// repeated after `Retry-After`.
const RATE_LIMITED_ATTEMPTS: u32 = 6;

/// How often a request may be sent.
#[derive(Debug, Clone, Copy)]
struct Repeat {
    /// Transport errors and `5xx`.
    failures: RetryPolicy,
    /// Attempts while the registry answers `429`.
    rate_limited: u32,
}

impl Repeat {
    /// The same number of attempts for failures and for `429`.
    fn all(policy: RetryPolicy) -> Self {
        Repeat {
            failures: policy,
            rate_limited: policy.attempts,
        }
    }

    /// Failures are not retried, because the request may have been carried out.
    const RATE_LIMITED: Repeat = Repeat {
        failures: RetryPolicy::none(),
        rate_limited: RATE_LIMITED_ATTEMPTS,
    };
}

/// Filters of a generic feed request (`docs/api.md`, 8.1).
#[derive(Debug, Clone, Copy, Default)]
pub struct GenericQuery<'a> {
    /// `label=<key>:<value>` per label: only files carrying every label.
    pub labels: &'a [(String, String)],
    /// `channel=prerelease`: `latest` considers prerelease versions too.
    pub prerelease: bool,
    /// `version=<constraint>`: `latest` is the highest version satisfying this semver
    /// range (npm syntax, e.g. `^1.2`, `>=1 <2`, `1.x`).
    pub constraint: Option<&'a str>,
    /// `include=yanked`: an exact version is returned even when it is yanked.
    pub include_yanked: bool,
}

impl GenericQuery<'_> {
    /// Appends the query parameters to `url`, leaving it without `?` when there are none.
    pub fn apply(&self, url: &mut Url) {
        {
            let mut query = url.query_pairs_mut();
            for (key, value) in self.labels {
                query.append_pair("label", &format!("{key}:{value}"));
            }
            if let Some(constraint) = self.constraint {
                query.append_pair("version", constraint);
            }
            if self.prerelease {
                query.append_pair("channel", "prerelease");
            }
            if self.include_yanked {
                query.append_pair("include", "yanked");
            }
        }
        if url.query() == Some("") {
            url.set_query(None);
        }
    }
}

/// The token of a client, shared by its clones.
struct TokenState {
    token: Option<String>,
    /// Whether the registry has accepted this token. Only then a `401` means that it
    /// expired; otherwise it is wrong, and so would be the next one.
    accepted: bool,
}

type RenewalFuture = Pin<Box<dyn Future<Output = std::result::Result<String, String>> + Send>>;
type Renewal = Arc<dyn Fn() -> RenewalFuture + Send + Sync>;

/// Client of the registry API.
#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    base: Url,
    token: Arc<Mutex<TokenState>>,
    renewal: Option<Renewal>,
    client_version: String,
    retry: RetryPolicy,
    min_client_version: Arc<Mutex<Option<String>>>,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("base", &self.base.as_str())
            .field("token", &self.token().map(|_| "<redacted>"))
            .field("client_version", &self.client_version)
            .finish()
    }
}

impl Client {
    /// Creates a client for the registry at `registry_url`.
    ///
    /// `registry_url` is the registry's `PUBLIC_URL`; it may contain a path prefix.
    pub fn new(registry_url: Url, token: Option<String>, client_version: &str) -> Result<Self> {
        if registry_url.cannot_be_a_base() || !matches!(registry_url.scheme(), "http" | "https") {
            return Err(Error::InvalidInput(format!(
                "invalid registry URL `{registry_url}`: expected an http(s) URL"
            )));
        }

        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
        headers.insert(
            CLIENT_VERSION_HEADER,
            HeaderValue::from_str(client_version).map_err(|_| {
                Error::InvalidInput(format!("invalid client version `{client_version}`"))
            })?,
        );

        let http = reqwest::Client::builder()
            .user_agent(format!("sreg/{client_version}"))
            .default_headers(headers)
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .build()?;

        let mut base = registry_url;
        base.set_query(None);
        base.set_fragment(None);

        Ok(Client {
            http,
            base,
            token: Arc::new(Mutex::new(TokenState {
                token,
                accepted: false,
            })),
            renewal: None,
            client_version: client_version.to_owned(),
            retry: RetryPolicy::default(),
            min_client_version: Arc::new(Mutex::new(None)),
        })
    }

    /// Replaces the retry policy used for idempotent requests and uploads.
    pub fn with_retry_policy(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    /// Sets how to get a new token for the same project and scope when the current one
    /// expires.
    ///
    /// `renew` is called when a request is answered `401` although the registry accepted
    /// the token before; the request is then repeated with the new token. It returns the
    /// token, or what went wrong as a text without secrets, which becomes
    /// [`Error::RenewalFailed`] and is final: `renew` is not called again.
    pub fn with_renewal<F, R>(mut self, renew: R) -> Self
    where
        R: Fn() -> F + Send + Sync + 'static,
        F: Future<Output = std::result::Result<String, String>> + Send + 'static,
    {
        self.renewal = Some(Arc::new(move || Box::pin(renew())));
        self
    }

    /// The retry policy used for idempotent requests and uploads.
    pub fn retry_policy(&self) -> RetryPolicy {
        self.retry
    }

    /// The registry URL this client talks to.
    pub fn registry_url(&self) -> &Url {
        &self.base
    }

    /// The version this client reports in `X-Client-Version`.
    pub fn client_version(&self) -> &str {
        &self.client_version
    }

    /// The last `X-Min-Client-Version` received from the registry, if any.
    pub fn min_client_version(&self) -> Option<String> {
        self.min_client_version
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    /// The URL of the API endpoint made of `segments` under `/api/v1`.
    ///
    /// Each segment is percent-encoded on its own, so `/` in a package name becomes `%2F`.
    pub fn endpoint(&self, segments: &[&str]) -> Result<Url> {
        let mut all = vec!["api", "v1"];
        all.extend_from_slice(segments);
        self.url(&all)
    }

    /// The URL of the API endpoint made of `segments` under `/api/v2`.
    pub fn endpoint_v2(&self, segments: &[&str]) -> Result<Url> {
        let mut all = vec!["api", "v2"];
        all.extend_from_slice(segments);
        self.url(&all)
    }

    /// The URL made of `segments` under the registry URL, each percent-encoded.
    pub fn url(&self, segments: &[&str]) -> Result<Url> {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .map_err(|_| Error::InvalidInput(format!("invalid registry URL `{}`", self.base)))?
            .pop_if_empty()
            .extend(segments);
        Ok(url)
    }

    /// The token this client authenticates with, if any. Never log it.
    pub fn token(&self) -> Option<String> {
        self.token_state().token.clone()
    }

    fn token_state(&self) -> MutexGuard<'_, TokenState> {
        self.token.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The URL of a generic feed path: under `/generic`, or, for a client without a token,
    /// under the public feed `/public/generic` (docs/api.md 7.4 and 13).
    fn generic_url(&self, rest: &[&str]) -> Result<Url> {
        let mut segments = if self.token().is_some() {
            vec!["generic"]
        } else {
            vec!["public", "generic"]
        };
        segments.extend_from_slice(rest);
        self.url(&segments)
    }

    /// `GET <registry>/generic/<name>/<version>` (or `/latest`): one version of a
    /// generic package from the generic feed; without a token, from the public feed
    /// `<registry>/public/generic/…`.
    ///
    /// The package name is one path segment, so the `/` of a grouped name is sent as
    /// `%2F` (`/generic/acme%2Fplugin-foo/latest`). `query` adds the filters; with
    /// `latest` and a constraint, the registry resolves the highest version satisfying it.
    pub async fn generic_version(
        &self,
        name: &str,
        version: &str,
        query: &GenericQuery<'_>,
    ) -> Result<GenericFeedVersion> {
        let mut url = self.generic_url(&[name, version])?;
        query.apply(&mut url);
        self.send_to(Method::GET, url, None, Repeat::all(self.retry), None)
            .await
    }

    /// The URL of `GET <registry>/generic/<name>/<version>/-/download` (`<version>` may be
    /// `latest`; under `/public/generic` without a token), which redirects to the single
    /// file selected by `query`'s labels.
    ///
    /// Fetch it with [`Downloader::resolve_sole`](crate::download::Downloader::resolve_sole),
    /// which reads the redirect instead of following it.
    pub fn generic_sole_url(
        &self,
        name: &str,
        version: &str,
        query: &GenericQuery<'_>,
    ) -> Result<Url> {
        let mut url = self.generic_url(&[name, version, "-", "download"])?;
        query.apply(&mut url);
        Ok(url)
    }

    /// `GET` an endpoint, retrying on transport errors, `5xx` and `429`.
    pub async fn get<T: DeserializeOwned>(&self, segments: &[&str]) -> Result<T> {
        self.send(Method::GET, segments, None, self.retry, None)
            .await
    }

    /// `POST` an endpoint with an optional JSON body; never retried.
    pub async fn post<T: DeserializeOwned, B: Serialize + ?Sized>(
        &self,
        segments: &[&str],
        body: Option<&B>,
    ) -> Result<T> {
        let body = body.map(serde_json::to_value).transpose()?;
        self.send(Method::POST, segments, body, RetryPolicy::none(), None)
            .await
    }

    /// `PATCH` an endpoint with a JSON body; never retried.
    pub async fn patch<T: DeserializeOwned, B: Serialize + ?Sized>(
        &self,
        segments: &[&str],
        body: &B,
    ) -> Result<T> {
        let body = serde_json::to_value(body)?;
        self.send(
            Method::PATCH,
            segments,
            Some(body),
            RetryPolicy::none(),
            None,
        )
        .await
    }

    /// `DELETE` an endpoint with an optional JSON body; never retried.
    pub async fn delete<T: DeserializeOwned, B: Serialize + ?Sized>(
        &self,
        segments: &[&str],
        body: Option<&B>,
    ) -> Result<T> {
        let body = body.map(serde_json::to_value).transpose()?;
        self.send(Method::DELETE, segments, body, RetryPolicy::none(), None)
            .await
    }

    /// `GET /api/v1/version`.
    pub async fn version(&self) -> Result<VersionInfo> {
        self.get(&["version"]).await
    }

    /// `GET /api/v1/whoami`.
    pub async fn whoami(&self) -> Result<Whoami> {
        self.get(&["whoami"]).await
    }

    /// `POST /api/v1/publish/init`.
    pub async fn publish_init(&self, request: &PublishInitRequest) -> Result<PublishInitResponse> {
        let body = serde_json::to_value(request)?;
        self.change(Method::POST, &["publish", "init"], Some(body), None)
            .await
    }

    /// `POST /api/v1/publish/commit`. Repeated only on `429`; the caller retries failures.
    pub async fn publish_commit(&self, upload_id: &str) -> Result<PublishCommitResponse> {
        let body = serde_json::to_value(PublishCommitRequest {
            upload_id: upload_id.to_owned(),
        })?;
        self.change(
            Method::POST,
            &["publish", "commit"],
            Some(body),
            Some(COMMIT_TIMEOUT),
        )
        .await
    }

    /// `GET /api/v1/packages`.
    pub async fn packages(&self) -> Result<PackageList> {
        self.get(&["packages"]).await
    }

    /// `GET /api/v1/packages/<eco>/<name>`.
    pub async fn package(&self, eco: Ecosystem, name: &str) -> Result<PackageEntry> {
        self.get(&["packages", eco.as_str(), name]).await
    }

    /// `POST /api/v1/packages/<eco>/<name>/<version>/yank`.
    pub async fn yank(&self, eco: Ecosystem, name: &str, version: &str) -> Result<YankResponse> {
        let path = ["packages", eco.as_str(), name, version, "yank"];
        self.change(Method::POST, &path, None, None).await
    }

    /// `POST /api/v1/packages/<eco>/<name>/<version>/unyank`.
    pub async fn unyank(&self, eco: Ecosystem, name: &str, version: &str) -> Result<YankResponse> {
        let path = ["packages", eco.as_str(), name, version, "unyank"];
        self.change(Method::POST, &path, None, None).await
    }

    /// `DELETE /api/v1/packages/<eco>/<name>/<version>`.
    pub async fn delete_version(
        &self,
        eco: Ecosystem,
        name: &str,
        version: &str,
    ) -> Result<DeleteVersionResponse> {
        let path = ["packages", eco.as_str(), name, version];
        self.change(Method::DELETE, &path, None, None).await
    }

    /// `DELETE /api/v1/packages/<eco>/<name>`.
    pub async fn delete_package(
        &self,
        eco: Ecosystem,
        name: &str,
    ) -> Result<DeletePackageResponse> {
        let path = ["packages", eco.as_str(), name];
        self.change(Method::DELETE, &path, None, None).await
    }

    /// `POST /api/v1/packages/<eco>/<name>/reindex`.
    ///
    /// The reindex of an `oci` repository works in steps; this follows the cursor to the
    /// end and returns the last answer with the damaged versions of every step.
    pub async fn reindex(&self, eco: Ecosystem, name: &str) -> Result<ReindexResponse> {
        let path = ["packages", eco.as_str(), name, "reindex"];
        let mut body = None;
        let mut damaged: Vec<String> = Vec::new();
        loop {
            let mut step: ReindexResponse = self.change(Method::POST, &path, body, None).await?;
            if let Some(found) = &mut step.damaged {
                damaged.append(found);
                if step.cursor.is_none() {
                    *found = damaged;
                    return Ok(step);
                }
            }
            match step.cursor {
                Some(cursor) => body = Some(serde_json::json!({ "cursor": cursor })),
                None => return Ok(step),
            }
        }
    }

    /// `PUT /api/v1/packages/oci/<name>/tags/<tag>`: points a manual tag at a version,
    /// if `digest` is the version's root digest. Idempotent, so failures are retried.
    pub async fn set_tag(
        &self,
        name: &str,
        tag: &str,
        request: &SetTagRequest,
    ) -> Result<SetTagResponse> {
        let url = self.endpoint(&["packages", "oci", name, "tags", tag])?;
        let repeat = Repeat {
            failures: self.retry,
            ..Repeat::RATE_LIMITED
        };
        let body = serde_json::to_value(request)?;
        self.send_to(Method::PUT, url, Some(body), repeat, None)
            .await
    }

    /// `DELETE /api/v1/packages/oci/<name>/tags/<tag>`: removes a manual tag.
    pub async fn delete_tag(&self, name: &str, tag: &str) -> Result<DeleteTagResponse> {
        let path = ["packages", "oci", name, "tags", tag];
        self.change(Method::DELETE, &path, None, None).await
    }

    /// `POST /api/v1/packages/oci/<name>/gc`: the full garbage-collection scan of a
    /// repository. Follows the cursor to the end and returns the sums of all steps;
    /// `progress` gets the sums after every step.
    pub async fn gc(
        &self,
        name: &str,
        dry_run: bool,
        mut progress: impl FnMut(&GcResponse),
    ) -> Result<GcResponse> {
        let path = ["packages", "oci", name, "gc"];
        let mut request = GcRequest {
            dry_run,
            cursor: None,
        };
        let mut total: Option<GcResponse> = None;
        loop {
            let body = serde_json::to_value(&request)?;
            let mut sum: GcResponse = self.change(Method::POST, &path, Some(body), None).await?;
            if let Some(before) = &total {
                sum.scanned += before.scanned;
                sum.candidates += before.candidates;
                sum.deleted += before.deleted;
            }
            progress(&sum);
            if sum.cursor.is_none() {
                return Ok(sum);
            }
            request.cursor.clone_from(&sum.cursor);
            total = Some(sum);
        }
    }

    /// `POST /api/v1/packages/oci/<name>/prune`: deletes the untagged versions no manual tag
    /// points at, published at least `older_than_days` ago (default: the setting of the
    /// registry). Follows the cursor to the end and returns the versions of all steps;
    /// `progress` gets every step by itself.
    pub async fn prune(
        &self,
        name: &str,
        older_than_days: Option<u32>,
        dry_run: bool,
        mut progress: impl FnMut(&PruneResponse),
    ) -> Result<PruneResponse> {
        let path = ["packages", "oci", name, "prune"];
        let mut request = PruneRequest {
            older_than_days,
            dry_run,
            cursor: None,
        };
        let mut versions = Vec::new();
        loop {
            let body = serde_json::to_value(&request)?;
            let mut step: PruneResponse =
                self.change(Method::POST, &path, Some(body), None).await?;
            progress(&step);
            versions.append(&mut step.deleted_versions);
            if step.cursor.is_none() {
                step.deleted_versions = versions;
                return Ok(step);
            }
            request.cursor = step.cursor;
        }
    }

    /// `GET /api/v2/credentials`.
    pub async fn credentials(&self) -> Result<CredentialList> {
        self.send_v2(Method::GET, &["credentials"], None, self.retry)
            .await
    }

    /// `POST /api/v2/credentials`.
    pub async fn create_credential(
        &self,
        request: &CreateCredentialRequest,
    ) -> Result<CreateCredentialResponse> {
        let body = serde_json::to_value(request)?;
        self.send_v2(
            Method::POST,
            &["credentials"],
            Some(body),
            RetryPolicy::none(),
        )
        .await
    }

    /// `GET /api/v2/credentials/<project>`.
    pub async fn credential(&self, project: &str) -> Result<Credential> {
        self.send_v2(Method::GET, &["credentials", project], None, self.retry)
            .await
    }

    /// `PATCH /api/v2/credentials/<project>`.
    pub async fn update_grants(&self, project: &str, grants: &[Grant]) -> Result<Credential> {
        let body = serde_json::to_value(UpdateGrantsRequest {
            grants: grants.to_vec(),
        })?;
        self.send_v2(
            Method::PATCH,
            &["credentials", project],
            Some(body),
            RetryPolicy::none(),
        )
        .await
    }

    /// `PATCH /api/v2/credentials/<project>` with roles and/or the grants of each role.
    pub async fn update_credential(
        &self,
        project: &str,
        request: &UpdateCredentialRequest,
    ) -> Result<Credential> {
        let body = serde_json::to_value(request)?;
        self.send_v2(
            Method::PATCH,
            &["credentials", project],
            Some(body),
            RetryPolicy::none(),
        )
        .await
    }

    /// `DELETE /api/v2/credentials/<project>`.
    pub async fn delete_credential(&self, project: &str) -> Result<DeleteCredentialResponse> {
        self.send_v2(
            Method::DELETE,
            &["credentials", project],
            None,
            RetryPolicy::none(),
        )
        .await
    }

    /// `POST /api/v1/credentials/<project>/secrets`.
    pub async fn add_secret(
        &self,
        project: &str,
        request: &AddSecretRequest,
    ) -> Result<AddSecretResponse> {
        self.post(&["credentials", project, "secrets"], Some(request))
            .await
    }

    /// `PATCH /api/v1/credentials/<project>/secrets/<hash-prefix>`: sets, or with `None` clears,
    /// the description of an entry.
    pub async fn describe_secret(
        &self,
        project: &str,
        id: &str,
        description: Option<String>,
    ) -> Result<ExpireSecretResponse> {
        self.update_secret(project, id, &UpdateSecretRequest::description(description))
            .await
    }

    /// `PATCH /api/v1/credentials/<project>/secrets/<hash-prefix>`: changes the description
    /// and/or replaces the scope of an entry, and nothing else.
    pub async fn update_secret(
        &self,
        project: &str,
        id: &str,
        request: &UpdateSecretRequest,
    ) -> Result<ExpireSecretResponse> {
        self.patch(&["credentials", project, "secrets", id], request)
            .await
    }

    /// `DELETE /api/v1/credentials/<project>/secrets/<hash-prefix>`.
    ///
    /// `expires` defaults to now on the registry side.
    pub async fn expire_secret(
        &self,
        project: &str,
        id: &str,
        expires: Option<String>,
    ) -> Result<ExpireSecretResponse> {
        let body = expires.map(|expires| ExpireSecretRequest {
            expires: Some(expires),
        });
        self.delete(&["credentials", project, "secrets", id], body.as_ref())
            .await
    }

    /// Sends a request that changes a package. A failure is not retried; `429` is, because
    /// the registry then did nothing (`docs/api.md` 4).
    async fn change<T: DeserializeOwned>(
        &self,
        method: Method,
        segments: &[&str],
        body: Option<serde_json::Value>,
        timeout: Option<Duration>,
    ) -> Result<T> {
        let url = self.endpoint(segments)?;
        self.send_to(method, url, body, Repeat::RATE_LIMITED, timeout)
            .await
    }

    async fn send<T: DeserializeOwned>(
        &self,
        method: Method,
        segments: &[&str],
        body: Option<serde_json::Value>,
        retry: RetryPolicy,
        timeout: Option<Duration>,
    ) -> Result<T> {
        let url = self.endpoint(segments)?;
        self.send_to(method, url, body, Repeat::all(retry), timeout)
            .await
    }

    /// Sends a request to `/api/v2`, telling a Worker without it from a genuine `404`.
    async fn send_v2<T: DeserializeOwned>(
        &self,
        method: Method,
        segments: &[&str],
        body: Option<serde_json::Value>,
        retry: RetryPolicy,
    ) -> Result<T> {
        let url = self.endpoint_v2(segments)?;
        match self
            .send_to(method, url, body, Repeat::all(retry), None)
            .await
        {
            Err(err) if is_any_404(&err) => Err(self.explain_v2_not_found(err).await),
            other => other,
        }
    }

    /// Asks `GET /api/v1/version` (once) whether the Worker serves `/api/v2`.
    async fn explain_v2_not_found(&self, original: Error) -> Error {
        match self.version().await {
            Ok(info) => {
                let has_v2 = info
                    .api_versions
                    .as_deref()
                    .is_some_and(|versions| versions.iter().any(|v| v == "v2"));
                if has_v2 {
                    original
                } else {
                    Error::WorkerTooOld {
                        version: info.version,
                    }
                }
            }
            Err(_) => original,
        }
    }

    async fn send_to<T: DeserializeOwned>(
        &self,
        method: Method,
        url: Url,
        body: Option<serde_json::Value>,
        repeat: Repeat,
        timeout: Option<Duration>,
    ) -> Result<T> {
        let mut failures = 0;
        let mut limited = 0;
        loop {
            let (result, retry_after) = self
                .send_once(method.clone(), &url, body.as_ref(), timeout)
                .await;
            let err = match result {
                Ok(value) => return Ok(value),
                Err(err) => err,
            };
            if matches!(err, Error::Api { status: 401, .. }) && self.renew_token().await? {
                continue;
            }
            let wait = match retry_after {
                Some(after) => {
                    limited += 1;
                    if limited >= repeat.rate_limited {
                        return Err(err);
                    }
                    let wait = rate_limit_wait(after, limited, self.retry);
                    if !wait.is_zero() {
                        tracing::warn!(
                            "the registry is busy; trying again in {} s",
                            wait.as_secs_f64().ceil()
                        );
                    }
                    wait
                }
                None if is_retryable(&err) => {
                    failures += 1;
                    if failures >= repeat.failures.attempts {
                        return Err(err);
                    }
                    repeat.failures.delay(failures)
                }
                None => return Err(err),
            };
            tracing::debug!(
                method = %method,
                path = url.path(),
                failures,
                limited,
                delay_ms = wait.as_millis() as u64,
                "retrying registry request"
            );
            tokio::time::sleep(wait).await;
        }
    }

    /// Replaces a token that has expired. `false` when there is nothing to replace it with
    /// or the registry has never accepted it.
    async fn renew_token(&self) -> Result<bool> {
        let Some(renew) = &self.renewal else {
            return Ok(false);
        };
        // Taking the flag back also makes a failed renewal the last one.
        if !std::mem::take(&mut self.token_state().accepted) {
            return Ok(false);
        }
        tracing::debug!("the token has expired; getting a new one");
        let token = renew()
            .await
            .map_err(|message| Error::RenewalFailed { message })?;
        self.token_state().token = Some(token);
        Ok(true)
    }

    /// Sends one request.
    ///
    /// Returns the decoded body or the mapped error, and for `429` the time to wait
    /// before retrying.
    async fn send_once<T: DeserializeOwned>(
        &self,
        method: Method,
        url: &Url,
        body: Option<&serde_json::Value>,
        timeout: Option<Duration>,
    ) -> (Result<T>, Option<Duration>) {
        let mut request = self.http.request(method.clone(), url.clone());
        if let Some(token) = self.token() {
            let Ok(mut value) = HeaderValue::from_str(&format!("Bearer {token}")) else {
                let err = Error::InvalidInput("the token contains invalid characters".into());
                return (Err(err), None);
            };
            value.set_sensitive(true);
            request = request.header(AUTHORIZATION, value);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        if let Some(timeout) = timeout {
            request = request.timeout(timeout);
        }

        let response = match request.send().await {
            Ok(response) => response,
            Err(err) => {
                tracing::debug!(method = %method, path = url.path(), error = %err, "request failed");
                return (Err(Error::Http(err)), None);
            }
        };
        let status = response.status();
        let headers = response.headers().clone();
        tracing::debug!(
            method = %method,
            path = url.path(),
            status = status.as_u16(),
            "registry response"
        );

        let min = header_str(&headers, MIN_CLIENT_VERSION_HEADER);
        if let Some(min) = &min {
            self.record_min_client_version(min);
        }

        let bytes = match response.bytes().await {
            Ok(bytes) => bytes,
            Err(err) => return (Err(Error::Http(err)), None),
        };
        // The registry may fail before it looks at the token.
        if status != StatusCode::UNAUTHORIZED && !status.is_server_error() {
            self.token_state().accepted = true;
        }
        if status.is_success() {
            return (serde_json::from_slice(&bytes).map_err(Error::from), None);
        }

        let retry_after = (status == StatusCode::TOO_MANY_REQUESTS).then(|| retry_after(&headers));
        let mut err = error_from_response(status, min.as_deref(), &bytes);
        if let Error::ClientTooOld { min, message } = &mut err {
            // The registry's general minimum does not explain the refusal when this client
            // satisfies it: then only this operation needs a newer one.
            if !older_than(&self.client_version, min) {
                *message = serde_json::from_slice::<ErrorBody>(&bytes)
                    .ok()
                    .map(|body| body.message);
            }
        }
        (Err(err), retry_after)
    }

    fn record_min_client_version(&self, min: &str) {
        if let Ok(mut guard) = self.min_client_version.lock() {
            if guard.as_deref() != Some(min) {
                tracing::trace!(min, "registry reported minimum client version");
                if older_than(&self.client_version, min) {
                    tracing::warn!(
                        min,
                        own = %self.client_version,
                        "this client is older than the registry's minimum version"
                    );
                }
                *guard = Some(min.to_owned());
            }
        }
    }
}

/// Whether both versions are valid and `own` precedes `min`.
fn older_than(own: &str, min: &str) -> bool {
    matches!(
        (semver::Version::parse(own), semver::Version::parse(min)),
        (Ok(own), Ok(min)) if own < min
    )
}

/// How long to wait after the `limited`-th `429` in a row: `Retry-After`, and from the
/// second one on an exponential backoff on top, so that clients spread out.
fn rate_limit_wait(retry_after: Duration, limited: u32, backoff: RetryPolicy) -> Duration {
    match limited {
        0 | 1 => retry_after,
        _ => retry_after + backoff.delay(limited - 1),
    }
}

/// Any `404`, whatever the body: a Worker without `/api/v2` may answer from its panel or
/// assets with a non-JSON body.
fn is_any_404(err: &Error) -> bool {
    matches!(err, Error::Api { status: 404, .. })
}

/// Maps a non-2xx response to an [`Error`].
pub fn error_from_response(
    status: StatusCode,
    min_client_version: Option<&str>,
    body: &[u8],
) -> Error {
    if status == StatusCode::UPGRADE_REQUIRED {
        return Error::ClientTooOld {
            min: min_client_version.unwrap_or("unknown").to_owned(),
            message: None,
        };
    }

    let (code, message, details) = match serde_json::from_slice::<ErrorBody>(body) {
        Ok(body) => (body.error, body.message, body.details),
        Err(_) => (
            "unknown".to_owned(),
            status
                .canonical_reason()
                .unwrap_or("unexpected response")
                .to_owned(),
            None,
        ),
    };

    if status == StatusCode::GONE {
        let replacement = details
            .as_ref()
            .and_then(|details| details.get("replacement"))
            .and_then(|value| value.as_str())
            .map(str::to_owned);
        return Error::Gone {
            message,
            replacement,
        };
    }

    if status == StatusCode::CONFLICT && code == "version_exists" {
        return Error::VersionExists;
    }
    if status == StatusCode::CONFLICT && code == "file_exists" {
        return Error::FileExists { message };
    }
    if status == StatusCode::CONFLICT && code == "ambiguous" {
        let body = serde_json::from_slice::<GenericAmbiguousBody>(body).ok();
        let (version, files) = body
            .map(|body| (body.version, body.files))
            .unwrap_or_default();
        return Error::Ambiguous {
            message,
            version,
            files,
        };
    }

    Error::Api {
        status: status.as_u16(),
        code,
        message,
    }
}

fn header_str(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn retry_after(headers: &HeaderMap) -> Duration {
    header_str(headers, RETRY_AFTER.as_str())
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_RETRY_AFTER)
        .min(MAX_RETRY_AFTER)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_for_retry_after_and_backs_off_when_it_repeats() {
        let after = Duration::from_secs(10);
        let policy = RetryPolicy::default();
        assert_eq!(rate_limit_wait(after, 1, policy), after);
        let second = rate_limit_wait(after, 2, policy);
        assert!(second > after && second < after + Duration::from_secs(2));
        let fifth = rate_limit_wait(after, 5, policy);
        assert!(fifth > after + Duration::from_secs(6), "{fifth:?}");
    }
}
