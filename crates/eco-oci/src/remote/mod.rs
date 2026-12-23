//! Images in other registries, read through the OCI Distribution API.
//!
//! Only the reading half is here: manifests, blobs, the Referrers API with its fallback
//! tag, and the two ways registries authenticate (`Basic`, and `Bearer` with a token
//! service). Redirects are followed by hand, so that the credentials reach only the
//! registry and its token service, never the storage it redirects to. Tokens and the
//! signed URLs of redirects appear in no message and no log.

mod challenge;
mod copy;
mod credentials;
mod reference;

use std::fs::File;
use std::io::{Seek, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::prelude::{Engine, BASE64_STANDARD};
use reqwest::header::{
    HeaderMap, HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_RANGE, CONTENT_TYPE, LINK, LOCATION,
    RANGE, RETRY_AFTER, WWW_AUTHENTICATE,
};
use reqwest::redirect::Policy;
use reqwest::{Method, Response, StatusCode};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sreg_core::digest::sha256_hex;
use sreg_core::retry::RetryPolicy;
use sreg_core::Error;
use url::Url;

use crate::graph::{Descriptor, IMAGE_TYPES, INDEX_TYPES, MAX_MANIFEST_BYTES};
use crate::name::is_digest;
use crate::referrer::fallback_tag;
use challenge::Challenge;

pub use copy::{CopyEvent, CopyOptions, LocalImage, RemoteImage};
pub use credentials::{docker_config_path, docker_login, Credentials, DockerLogin};
pub use reference::{ImageReference, Platform};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Time allowed between two reads; a transfer that stalls is resumed.
const READ_TIMEOUT: Duration = Duration::from_secs(60);

/// Longest wait honoured for `Retry-After`.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

const MAX_REDIRECTS: usize = 5;

/// How often a request is sent when the registry keeps answering `429`.
const RATE_LIMITED_ATTEMPTS: u32 = 6;

/// Largest answer of a token service.
const MAX_TOKEN_BYTES: u64 = 1024 * 1024;

/// Most pages read of one list of referrers.
const MAX_REFERRER_PAGES: usize = 100;

/// One repository of another registry.
#[derive(Clone)]
pub struct RemoteRegistry {
    http: reqwest::Client,
    base: Url,
    host: String,
    repository: String,
    credentials: Option<Credentials>,
    /// What the registry accepted last, shared by parallel downloads.
    authorization: Arc<Mutex<Option<HeaderValue>>>,
    retry: RetryPolicy,
}

impl std::fmt::Debug for RemoteRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteRegistry")
            .field("base", &self.base.as_str())
            .field("repository", &self.repository)
            .field("credentials", &self.credentials)
            .finish()
    }
}

/// A failed attempt.
struct Failure {
    error: Error,
    /// Whether to try again, and the least time to wait before.
    retry: Option<Duration>,
    /// Whether the registry asked to slow down.
    rate_limited: bool,
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Failure {
            error,
            retry: None,
            rate_limited: false,
        }
    }
}

impl From<std::io::Error> for Failure {
    fn from(error: std::io::Error) -> Self {
        Error::from(error).into()
    }
}

impl RemoteRegistry {
    /// A client for the repository of `reference`. With `plain_http` it speaks `http`, as it
    /// always does with a registry on this machine.
    pub fn new(
        reference: &ImageReference,
        credentials: Option<Credentials>,
        plain_http: bool,
    ) -> Result<Self, Error> {
        let base = reference.base_url(plain_http).ok_or_else(|| {
            Error::InvalidInput(format!("invalid registry host `{}`", reference.registry))
        })?;
        let http = reqwest::Client::builder()
            .user_agent(concat!("sreg/", env!("CARGO_PKG_VERSION")))
            .redirect(Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(READ_TIMEOUT)
            .build()?;
        Ok(RemoteRegistry {
            http,
            base,
            host: reference.registry.clone(),
            repository: reference.repository.clone(),
            credentials,
            authorization: Arc::new(Mutex::new(None)),
            retry: RetryPolicy::default(),
        })
    }

    /// Replaces the retry policy.
    pub fn with_retry_policy(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    fn error(&self, message: impl Into<String>) -> Error {
        Error::SourceRegistry {
            registry: self.host.clone(),
            message: message.into(),
        }
    }

    fn url(&self, kind: &str, reference: &str) -> Result<Url, Error> {
        self.base
            .join(&format!("/v2/{}/{kind}/{reference}", self.repository))
            .map_err(|_| self.error("the URL of the repository is not valid"))
    }

    /// The manifest named by a tag or digest with its exact bytes; `None` when there is
    /// none.
    async fn manifest(&self, reference: &str) -> Result<Option<(Descriptor, Vec<u8>)>, Error> {
        let url = self.url("manifests", reference)?;
        let accept = [IMAGE_TYPES, INDEX_TYPES].concat().join(", ");
        let answer = self.bytes(&url, &accept, MAX_MANIFEST_BYTES).await?;
        let Some((headers, bytes)) = answer else {
            return Ok(None);
        };
        let digest = format!("sha256:{}", sha256_hex(&bytes));
        // A tag has no digest to compare with, except the one the registry states.
        let stated = headers
            .get("docker-content-digest")
            .and_then(|value| value.to_str().ok());
        let expected = Some(reference).filter(|r| is_digest(r)).or(stated);
        if expected.is_some_and(|expected| is_digest(expected) && expected != digest) {
            return Err(self.error(format!(
                "the content of the manifest {reference} does not match its digest"
            )));
        }
        // The manifest itself knows best; some registries send a generic type.
        let own = serde_json::from_slice::<Value>(&bytes).ok();
        let media_type = own
            .as_ref()
            .and_then(|value| value["mediaType"].as_str())
            .map(str::to_owned)
            .or_else(|| content_type(&headers))
            .unwrap_or_default();
        Ok(Some((
            Descriptor {
                digest,
                media_type,
                size: bytes.len() as u64,
                platform: None,
                annotations: Default::default(),
            },
            bytes,
        )))
    }

    /// Whether a tag exists, without downloading its manifest.
    async fn has_tag(&self, tag: &str) -> Result<bool, Error> {
        let url = self.url("manifests", tag)?;
        let accept = [IMAGE_TYPES, INDEX_TYPES].concat().join(", ");
        let response = self
            .retrying(|| self.send(Method::HEAD, &url, &accept, 0))
            .await?;
        self.found(response).await.map(|found| found.is_some())
    }

    /// The manifests attached to `digest`: from the Referrers API or, where a registry does
    /// not have it, from the index under the fallback tag.
    async fn referrers(&self, digest: &str) -> Result<Vec<Descriptor>, Error> {
        let mut url = self.url("referrers", digest)?;
        let mut found = Vec::new();
        for page in 0..MAX_REFERRER_PAGES {
            let response = self
                .retrying(|| self.send(Method::GET, &url, INDEX_TYPES[0], 0))
                .await?;
            let supported = !matches!(response.status().as_u16(), 404 | 405 | 501)
                && (!response.status().is_success()
                    || content_type(response.headers()).as_deref() == Some(INDEX_TYPES[0]));
            if page == 0 && !supported {
                tracing::debug!("no Referrers API; looking for the fallback tag");
                return match self.manifest(&fallback_tag(digest)).await? {
                    Some((descriptor, bytes))
                        if INDEX_TYPES.contains(&descriptor.media_type.as_str()) =>
                    {
                        self.parse_referrers(&bytes)
                    }
                    // Some publishers give the image itself such a tag.
                    _ => Ok(found),
                };
            }
            let Some(response) = self.found(response).await? else {
                return Ok(found);
            };
            let next = next_page(&url, response.headers());
            let bytes = self.body(response, MAX_MANIFEST_BYTES).await;
            found.extend(self.parse_referrers(&bytes.map_err(|failure| failure.error)?)?);
            match next {
                Some(next) => url = next,
                None => break,
            }
        }
        Ok(found)
    }

    fn parse_referrers(&self, bytes: &[u8]) -> Result<Vec<Descriptor>, Error> {
        let value: Value = serde_json::from_slice(bytes)
            .map_err(|_| self.error("the list of referrers is not valid JSON"))?;
        // Some registries send `null` for an empty list.
        match value.get("manifests") {
            None | Some(Value::Null) => Ok(Vec::new()),
            list => Descriptor::parse_list(list, "the list of referrers"),
        }
    }

    /// Downloads a blob to `path`, checking its size and digest. An interrupted download
    /// continues where it stopped when the registry supports it, and starts again otherwise.
    async fn download(&self, blob: &Descriptor, path: &Path) -> Result<(), Error> {
        let url = self.url("blobs", &blob.digest)?;
        let mut partial = Partial {
            file: File::create(path)?,
            hasher: Sha256::new(),
            size: 0,
        };
        let mut attempt = 1;
        let mut furthest = 0;
        loop {
            let failure = match self.continue_download(&url, blob, &mut partial).await {
                Ok(()) => break,
                Err(failure) => failure,
            };
            // Only attempts that got no further count.
            if partial.size > furthest {
                furthest = partial.size;
                attempt = 1;
            }
            self.pause(failure, attempt).await?;
            attempt += 1;
        }
        if hex::encode(partial.hasher.finalize()) != blob.hex() || partial.size != blob.size {
            return Err(self.error(format!(
                "the content of {} does not match its digest and size",
                blob.digest
            )));
        }
        Ok(())
    }

    async fn continue_download(
        &self,
        url: &Url,
        blob: &Descriptor,
        partial: &mut Partial,
    ) -> Result<(), Failure> {
        // Every attempt asks the registry again, because the URL it redirects to expires.
        let response = self.send(Method::GET, url, "*/*", partial.size).await?;
        let status = response.status();
        if partial.size > 0 {
            let start = format!("bytes {}-", partial.size);
            let continues = status == StatusCode::PARTIAL_CONTENT
                && response
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|value| value.to_str().ok())
                    .is_some_and(|range| range.starts_with(&start));
            if !continues {
                partial.restart()?;
                if !status.is_success() || status == StatusCode::PARTIAL_CONTENT {
                    return Err(Failure {
                        error: self.error("the registry did not continue a download"),
                        retry: Some(Duration::ZERO),
                        rate_limited: false,
                    });
                }
            }
        }
        let Some(mut response) = self.found(response).await? else {
            return Err(self
                .error(format!("the repository does not contain {}", blob.digest))
                .into());
        };
        while let Some(chunk) = response.chunk().await.map_err(|err| self.broken(err))? {
            partial.size += chunk.len() as u64;
            if partial.size > blob.size {
                return Err(self
                    .error(format!(
                        "the content of {} is larger than the {} bytes its manifest states",
                        blob.digest, blob.size
                    ))
                    .into());
            }
            partial.hasher.update(&chunk);
            partial.file.write_all(&chunk)?;
        }
        if partial.size < blob.size {
            return Err(Failure {
                error: self.error(format!("the download of {} ended early", blob.digest)),
                retry: Some(Duration::ZERO),
                rate_limited: false,
            });
        }
        Ok(())
    }

    /// `GET`s a small document; `None` when there is none.
    async fn bytes(
        &self,
        url: &Url,
        accept: &str,
        limit: u64,
    ) -> Result<Option<(HeaderMap, Vec<u8>)>, Error> {
        self.retrying(|| async {
            let response = self.send(Method::GET, url, accept, 0).await?;
            let Some(response) = self.found(response).await? else {
                return Ok(None);
            };
            let headers = response.headers().clone();
            Ok(Some((headers, self.body(response, limit).await?)))
        })
        .await
    }

    async fn body(&self, mut response: Response, limit: u64) -> Result<Vec<u8>, Failure> {
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|err| self.broken(err))? {
            bytes.extend_from_slice(&chunk);
            if bytes.len() as u64 > limit {
                return Err(self
                    .error(format!("an answer is larger than {limit} bytes"))
                    .into());
            }
        }
        Ok(bytes)
    }

    /// The response of a successful request, `None` for a `404`.
    async fn found(&self, response: Response) -> Result<Option<Response>, Error> {
        match response.status() {
            status if status.is_success() => Ok(Some(response)),
            StatusCode::NOT_FOUND => Ok(None),
            status => Err(self.refusal(status, response).await),
        }
    }

    /// The error of a refused request, with what the registry says about it.
    async fn refusal(&self, status: StatusCode, response: Response) -> Error {
        let body = self
            .body(response, MAX_TOKEN_BYTES)
            .await
            .unwrap_or_default();
        let body: Value = serde_json::from_slice(&body).unwrap_or_default();
        let first = &body["errors"][0];
        let detail: Vec<String> = [&first["code"], &first["message"]]
            .into_iter()
            .filter_map(Value::as_str)
            .map(|text| text.chars().filter(|c| !c.is_control()).take(300).collect())
            .collect();
        let mut message = match status {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN if self.credentials.is_some() => {
                format!(
                    "access to {} was denied ({status}); the credentials may not be valid for it, \
                     or it does not exist",
                    self.repository
                )
            }
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => format!(
                "access to {} was denied ({status}); it does not exist, or it needs credentials",
                self.repository
            ),
            status => format!("the registry answered {status}"),
        };
        if !detail.is_empty() {
            message.push_str(&format!(" ({})", detail.join(": ")));
        }
        self.error(message)
    }

    fn broken(&self, err: reqwest::Error) -> Failure {
        Failure {
            // The URL can be a signed one.
            error: Error::Http(err.without_url()),
            retry: Some(Duration::ZERO),
            rate_limited: false,
        }
    }

    /// Repeats a request that failed in a way that may pass.
    async fn retrying<T, F>(&self, request: impl Fn() -> F) -> Result<T, Error>
    where
        F: std::future::Future<Output = Result<T, Failure>>,
    {
        let mut attempt = 1;
        loop {
            match request().await {
                Ok(value) => return Ok(value),
                Err(failure) => self.pause(failure, attempt).await?,
            }
            attempt += 1;
        }
    }

    /// Waits before the next attempt, or returns the error if there is to be none.
    async fn pause(&self, failure: Failure, attempt: u32) -> Result<(), Error> {
        let attempts = if failure.rate_limited {
            self.retry.attempts.max(RATE_LIMITED_ATTEMPTS)
        } else {
            self.retry.attempts
        };
        let Some(least) = failure.retry.filter(|_| attempt < attempts) else {
            return Err(failure.error);
        };
        tracing::debug!(attempt, error = %failure.error, "retrying the source registry");
        tokio::time::sleep(self.retry.delay(attempt).max(least)).await;
        Ok(())
    }

    /// Sends one request to the registry, authenticating when it asks for it. `offset`
    /// continues a download. A `5xx` or `429` is a failure, any other status a response.
    async fn send(
        &self,
        method: Method,
        url: &Url,
        accept: &str,
        offset: u64,
    ) -> Result<Response, Failure> {
        let mut headers = HeaderMap::new();
        if let Ok(accept) = HeaderValue::from_str(accept) {
            headers.insert(ACCEPT, accept);
        }
        if offset > 0 {
            if let Ok(range) = HeaderValue::from_str(&format!("bytes={offset}-")) {
                headers.insert(RANGE, range);
            }
        }
        let known = self.authorization.lock().ok().and_then(|a| a.clone());
        let (response, by_registry) = self
            .follow(method.clone(), url, &headers, known.clone())
            .await?;
        if response.status() != StatusCode::UNAUTHORIZED || !by_registry {
            return Ok(response);
        }
        // No credentials yet, or the token has expired.
        let challenges: Vec<Challenge> = response
            .headers()
            .get_all(WWW_AUTHENTICATE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(challenge::parse)
            .collect();
        let Some(authorization) = self.answer(&challenges).await? else {
            return Ok(response);
        };
        if known.as_ref() == Some(&authorization) {
            return Ok(response);
        }
        if let Ok(mut known) = self.authorization.lock() {
            *known = Some(authorization.clone());
        }
        let authorization = Some(authorization);
        let (response, _) = self.follow(method, url, &headers, authorization).await?;
        Ok(response)
    }

    /// Follows redirects from `url`; `authorization` goes only to its origin. Also returns
    /// whether that origin itself gave the answer.
    async fn follow(
        &self,
        method: Method,
        url: &Url,
        headers: &HeaderMap,
        authorization: Option<HeaderValue>,
    ) -> Result<(Response, bool), Failure> {
        let mut target = url.clone();
        for _ in 0..=MAX_REDIRECTS {
            let same_origin = target.origin() == url.origin();
            let mut request = self
                .http
                .request(method.clone(), target.clone())
                .headers(headers.clone());
            if let Some(value) = authorization.as_ref().filter(|_| same_origin) {
                request = request.header(AUTHORIZATION, value.clone());
            }
            let response = request.send().await.map_err(|err| self.broken(err))?;
            let status = response.status();
            tracing::debug!(
                method = %method,
                host = target.host_str().unwrap_or_default(),
                path = if same_origin { target.path() } else { "(redirected)" },
                status = status.as_u16(),
                "source registry response"
            );
            if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
                let wait = response
                    .headers()
                    .get(RETRY_AFTER)
                    .and_then(|value| value.to_str().ok()?.trim().parse().ok())
                    .map_or(Duration::ZERO, Duration::from_secs)
                    .min(MAX_RETRY_AFTER);
                // Without a Referrers API some registries answer 501.
                if status != StatusCode::NOT_IMPLEMENTED {
                    return Err(Failure {
                        error: self.refusal(status, response).await,
                        retry: Some(wait),
                        rate_limited: status == StatusCode::TOO_MANY_REQUESTS,
                    });
                }
            }
            let location = response.headers().get(LOCATION);
            let next = match status.as_u16() {
                301 | 302 | 303 | 307 | 308 => location
                    .and_then(|location| location.to_str().ok())
                    .and_then(|location| target.join(location).ok()),
                _ => return Ok((response, same_origin)),
            };
            target = next
                .filter(|next| self.allows(next))
                .ok_or_else(|| self.error("the registry redirected to an invalid URL"))?;
        }
        Err(self.error("the registry redirected too often").into())
    }

    /// Whether to go where the registry points to: only a registry that is itself used
    /// without encryption may name an unencrypted URL.
    fn allows(&self, url: &Url) -> bool {
        url.scheme() == "https" || (url.scheme() == "http" && self.base.scheme() == "http")
    }

    /// The `Authorization` that answers the challenges of a `401`; `None` when there is no
    /// way to.
    async fn answer(&self, challenges: &[Challenge]) -> Result<Option<HeaderValue>, Failure> {
        let by_scheme = |scheme| challenges.iter().find(|c| c.scheme == scheme);
        if let Some(bearer) = by_scheme("bearer") {
            return self.fetch_token(bearer).await.map(Some);
        }
        match (by_scheme("basic"), &self.credentials) {
            (Some(_), Some(credentials)) => self.basic(credentials).map(Some),
            _ => Ok(None),
        }
    }

    fn basic(&self, credentials: &Credentials) -> Result<HeaderValue, Failure> {
        let Credentials { username, password } = credentials;
        let encoded = BASE64_STANDARD.encode(format!("{username}:{password}"));
        self.sensitive(&format!("Basic {encoded}"))
    }

    fn sensitive(&self, value: &str) -> Result<HeaderValue, Failure> {
        let mut value = HeaderValue::from_str(value)
            .map_err(|_| self.error("the token service returned an invalid token"))?;
        value.set_sensitive(true);
        Ok(value)
    }

    /// Gets a token to pull from the service a `Bearer` challenge names, with the
    /// credentials if there are any.
    async fn fetch_token(&self, challenge: &Challenge) -> Result<HeaderValue, Failure> {
        let realm = challenge
            .parameters
            .get("realm")
            .and_then(|realm| Url::parse(realm).ok())
            .filter(|realm| realm.host_str().is_some() && self.allows(realm))
            .ok_or_else(|| self.error("the registry names an invalid token service"))?;
        let mut url = realm;
        {
            let mut query = url.query_pairs_mut();
            if let Some(service) = challenge.parameters.get("service") {
                query.append_pair("service", service);
            }
            let scope = challenge.parameters.get("scope").cloned();
            let scope = scope.unwrap_or_else(|| format!("repository:{}:pull", self.repository));
            query.append_pair("scope", &scope);
        }
        let authorization = self
            .credentials
            .as_ref()
            .map(|credentials| self.basic(credentials))
            .transpose()?;
        let (response, _) = self
            .follow(Method::GET, &url, &HeaderMap::new(), authorization)
            .await?;
        let status = response.status();
        if !status.is_success() {
            return Err(self.refusal(status, response).await.into());
        }
        let body = self.body(response, MAX_TOKEN_BYTES).await?;
        let body: Value = serde_json::from_slice(&body).unwrap_or_default();
        let token = ["token", "access_token"]
            .into_iter()
            .find_map(|key| body[key].as_str().filter(|token| !token.is_empty()))
            .ok_or_else(|| self.error("the token service returned no token"))?;
        self.sensitive(&format!("Bearer {token}"))
    }
}

/// A download in progress.
struct Partial {
    file: File,
    hasher: Sha256,
    size: u64,
}

impl Partial {
    fn restart(&mut self) -> Result<(), std::io::Error> {
        self.file.set_len(0)?;
        self.file.rewind()?;
        self.hasher = Sha256::new();
        self.size = 0;
        Ok(())
    }
}

fn content_type(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(CONTENT_TYPE)?.to_str().ok()?;
    let media_type = value.split(';').next().unwrap_or(value);
    Some(media_type.trim().to_ascii_lowercase())
}

/// The URL of the next page of a list, if it is in the same registry.
fn next_page(url: &Url, headers: &HeaderMap) -> Option<Url> {
    let link = headers.get(LINK)?.to_str().ok()?;
    let (target, parameters) = link.trim().strip_prefix('<')?.split_once('>')?;
    let next = parameters
        .split(';')
        .any(|parameter| parameter.trim().replace('"', "") == "rel=next");
    let target = url.join(target).ok()?;
    (next && target.origin() == url.origin()).then_some(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_encrypted_registry_cannot_lead_to_an_unencrypted_url() {
        for (host, plain, http) in [
            ("ghcr.io", false, false),
            ("ghcr.io", true, true),
            ("localhost:5000", false, true),
        ] {
            let reference = ImageReference::parse(&format!("{host}/acme/api")).unwrap();
            let registry = RemoteRegistry::new(&reference, None, plain).unwrap();
            let allows = |url: &str| registry.allows(&Url::parse(url).unwrap());
            assert!(allows("https://auth.example.com/token"));
            assert_eq!(allows("http://auth.example.com/token"), http, "{host}");
            assert!(!allows("file:///etc/passwd"));
        }
    }

    #[test]
    fn pages_are_followed_within_the_registry_only() {
        let url = Url::parse("https://ghcr.io/v2/a/referrers/x").unwrap();
        let next = |link: &str| {
            let headers = HeaderMap::from_iter([(LINK, HeaderValue::from_str(link).unwrap())]);
            next_page(&url, &headers).map(|url| url.to_string())
        };
        assert_eq!(
            next("</v2/a/referrers/x?n=1>; rel=\"next\"").as_deref(),
            Some("https://ghcr.io/v2/a/referrers/x?n=1")
        );
        assert_eq!(next("<https://evil.example/v2/x>; rel=\"next\""), None);
        assert_eq!(next("</v2/a>; rel=\"prev\""), None);
        assert_eq!(next("nonsense"), None);
    }
}
