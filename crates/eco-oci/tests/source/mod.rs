//! A mock of another registry that serves the images of a [`TestLayout`]. The CLI's
//! integration tests use this module too.

#![allow(dead_code)]

use std::collections::BTreeMap;

use serde_json::{json, Value};
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use crate::layouts::{hex, TestLayout, OCI_INDEX};

pub const USERNAME: &str = "octocat";
pub const PASSWORD: &str = "s3cret-password";
/// `octocat:s3cret-password`.
pub const BASIC: &str = "Basic b2N0b2NhdDpzM2NyZXQtcGFzc3dvcmQ=";
pub const TOKEN: &str = "registry-token";

/// How the registry authenticates.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Auth {
    None,
    Basic,
    /// A token service that gives everyone a token.
    AnonymousToken,
    /// A token service that asks for the password.
    Token,
}

#[derive(Clone)]
pub struct Source {
    pub layout: TestLayout,
    /// Digests by tag.
    pub tags: BTreeMap<String, String>,
    pub auth: Auth,
    /// Serves the Referrers API; otherwise it answers 404.
    pub referrers_api: bool,
}

pub struct Running {
    /// The registry.
    pub server: MockServer,
    /// The storage blobs are redirected to, and the token service.
    pub other: MockServer,
}

impl Source {
    pub fn new(layout: TestLayout) -> Self {
        Source {
            layout,
            tags: BTreeMap::new(),
            auth: Auth::None,
            referrers_api: true,
        }
    }

    pub fn tag(mut self, tag: &str, descriptor: &Value) -> Self {
        let digest = descriptor["digest"].as_str().unwrap().to_owned();
        self.tags.insert(tag.to_owned(), digest);
        self
    }

    pub fn auth(mut self, auth: Auth) -> Self {
        self.auth = auth;
        self
    }

    fn blob(&self, digest: &str) -> Option<&Vec<u8>> {
        let hex = digest.strip_prefix("sha256:")?;
        self.layout.files.get(&format!("blobs/sha256/{hex}"))
    }

    pub async fn start(self) -> Running {
        let server = MockServer::start().await;
        let other = MockServer::start().await;
        let storage = self.clone();
        Mock::given(any())
            .respond_with(move |request: &Request| storage.other(request))
            .mount(&other)
            .await;
        let elsewhere = other.uri();
        Mock::given(any())
            .respond_with(move |request: &Request| self.answer(request, &elsewhere))
            .mount(&server)
            .await;
        Running { server, other }
    }

    fn other(&self, request: &Request) -> ResponseTemplate {
        if request.url.path() == "/token" {
            let query: BTreeMap<_, _> = request.url.query_pairs().into_owned().collect();
            assert_eq!(query["service"], "registry.example");
            assert_eq!(query["scope"], "repository:acme/api:pull");
            if self.auth == Auth::Token && authorization(request) != Some(BASIC) {
                return ResponseTemplate::new(401);
            }
            return ResponseTemplate::new(200).set_body_json(json!({ "token": TOKEN }));
        }
        let digest = request.url.path().trim_start_matches('/');
        match self.blob(digest) {
            // Like S3, which refuses a second way to authenticate.
            Some(_) if authorization(request).is_some() => ResponseTemplate::new(400),
            Some(bytes) => ResponseTemplate::new(200).set_body_bytes(bytes.clone()),
            None => ResponseTemplate::new(404),
        }
    }

    fn answer(&self, request: &Request, elsewhere: &str) -> ResponseTemplate {
        let (challenge, expected) = match self.auth {
            Auth::None => (None, None),
            Auth::Basic => (Some("Basic realm=\"registry\"".to_owned()), Some(BASIC)),
            Auth::AnonymousToken | Auth::Token => (
                Some(format!(
                    "Bearer realm=\"{elsewhere}/token\",service=\"registry.example\",\
                     scope=\"repository:acme/api:pull\""
                )),
                Some("Bearer registry-token"),
            ),
        };
        if let Some(challenge) = challenge.filter(|_| authorization(request) != expected) {
            return error(401, "UNAUTHORIZED").insert_header("www-authenticate", challenge);
        }
        let path = request.url.path();
        let Some((kind, reference)) = path
            .strip_prefix("/v2/acme/api/")
            .and_then(|rest| rest.split_once('/'))
        else {
            return error(404, "NAME_UNKNOWN");
        };
        match kind {
            "manifests" => {
                let accept = request.headers["accept"].to_str().unwrap();
                assert!(accept.contains(OCI_INDEX), "{accept}");
                let digest = self.tags.get(reference).map_or(reference, String::as_str);
                let Some(bytes) = self.blob(digest) else {
                    return error(404, "MANIFEST_UNKNOWN");
                };
                let value: Value = serde_json::from_slice(bytes).unwrap();
                ResponseTemplate::new(200)
                    .insert_header("docker-content-digest", digest)
                    .set_body_raw(bytes.clone(), value["mediaType"].as_str().unwrap())
            }
            "blobs" => ResponseTemplate::new(307).insert_header(
                "location",
                format!("{elsewhere}/{reference}?X-Amz-Signature=secret-signature"),
            ),
            "referrers" if self.referrers_api => {
                let all = self.layout.files.iter().filter_map(|(name, bytes)| {
                    let value: Value = serde_json::from_slice(bytes).ok()?;
                    (value["subject"]["digest"] == reference).then(|| {
                        json!({
                            "mediaType": value["mediaType"], "size": bytes.len(),
                            "digest": format!("sha256:{}", &name["blobs/sha256/".len()..])
                        })
                    })
                });
                let index = json!({
                    "schemaVersion": 2, "mediaType": OCI_INDEX,
                    "manifests": all.collect::<Vec<_>>()
                });
                ResponseTemplate::new(200).set_body_raw(index.to_string(), OCI_INDEX)
            }
            _ => ResponseTemplate::new(404).set_body_string("404 page not found"),
        }
    }
}

fn authorization(request: &Request) -> Option<&str> {
    request.headers.get("authorization")?.to_str().ok()
}

fn error(status: u16, code: &str) -> ResponseTemplate {
    ResponseTemplate::new(status)
        .set_body_json(json!({ "errors": [{ "code": code, "message": "as the registry says" }] }))
}

impl Running {
    /// `<host>:<port>/acme/api:<tag>`.
    pub fn reference(&self, tag: &str) -> String {
        format!("{}/acme/api:{tag}", self.server.address())
    }

    /// The blobs the storage was asked for, sorted; no request may have had credentials.
    pub async fn downloads(&self) -> Vec<String> {
        let requests = self.other.received_requests().await.unwrap();
        let mut downloads: Vec<String> = requests
            .iter()
            .filter(|request| request.url.path() != "/token")
            .map(|request| {
                assert_eq!(authorization(request), None);
                request.url.path()["/sha256:".len()..].to_owned()
            })
            .collect();
        downloads.sort();
        downloads
    }

    /// The paths of the requests to the registry.
    pub async fn paths(&self) -> Vec<String> {
        let requests = self.server.received_requests().await.unwrap();
        requests.iter().map(|r| r.url.path().to_owned()).collect()
    }
}

/// A multi-platform image with an attestation inside, an SBOM of the index, a signature of
/// that SBOM, and a legacy signature of the amd64 image.
pub struct Signed {
    pub source: Source,
    pub root: Value,
    pub amd64: Value,
    pub sbom: Value,
    pub sbom_signature: Value,
    pub signature: Value,
}

impl Signed {
    pub fn new() -> Self {
        let mut layout = TestLayout::new();
        let mut children = Vec::new();
        for architecture in ["amd64", "arm64"] {
            let mut child = layout.image(architecture, &["base", architecture]);
            child["platform"] = json!({ "os": "linux", "architecture": architecture });
            children.push(child);
        }
        let amd64 = children[0].clone();
        let mut attestation = layout.artifact("provenance", None);
        attestation["platform"] = json!({ "os": "unknown", "architecture": "unknown" });
        children.push(attestation);
        let index = crate::layouts::index_manifest(children);
        let root = layout.manifest(OCI_INDEX, &index);
        let sbom = layout.artifact("sbom", Some(&root));
        let sbom_signature = layout.artifact("signature of the sbom", Some(&sbom));
        let signature = layout.artifact("signature", None);
        let name = format!("sha256-{}.sig", hex(&amd64));
        Signed {
            source: Source::new(layout)
                .tag("1.4.2", &root)
                .tag(&name, &signature),
            root,
            amd64,
            sbom,
            sbom_signature,
            signature,
        }
    }
}
