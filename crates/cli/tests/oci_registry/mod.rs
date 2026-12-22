//! A mock registry that accepts OCI images.

#![allow(dead_code)]

use serde_json::{json, Value};
use wiremock::matchers::{body_json, method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::common::json;

pub const INIT: &str = "/api/v1/publish/init";
pub const COMMIT: &str = "/api/v1/publish/commit";
pub const UPLOAD_ID: &str = "upload-oci-00001";

/// A registry that has the blobs `present` (names) and accepts everything.
pub async fn registry(present: &[String]) -> MockServer {
    let server = MockServer::start().await;
    let present = present.to_vec();
    let uri = server.uri();
    let init = move |request: &wiremock::Request| {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let uploads: Vec<Value> = body["files"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|file| !present.iter().any(|name| file["name"] == **name))
            .map(|file| {
                let name = file["name"].as_str().unwrap();
                json!({
                    "name": name,
                    "putUrl": format!("{uri}/bucket/{name}?X-Amz-Signature=secret-signature"),
                    "headers": {
                        "content-length": file["size"].to_string(), "x-amz-checksum-sha256": "x"
                    }
                })
            })
            .collect();
        json(
            200,
            json!({
                "uploadId": UPLOAD_ID, "expires": "2999-01-01T00:00:00Z",
                "uploads": uploads, "present": present
            }),
        )
    };
    Mock::given(method("POST"))
        .and(path(INIT))
        .respond_with(init)
        .with_priority(10)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path_regex("^/bucket/sha256-[0-9a-f]{64}$"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(COMMIT))
        .and(body_json(json!({ "uploadId": UPLOAD_ID })))
        .respond_with(json(201, commit_body()))
        .with_priority(10)
        .mount(&server)
        .await;
    server
}

pub fn commit_body() -> Value {
    json!({
        "eco": "oci", "name": "acme/api", "version": "1.4.2",
        "url": "https://packages.example.com/v2/acme/api/manifests/sha256:ab",
        "files": [
            { "name": "sha256-ab", "url": "https://packages.example.com/v2/acme/api/manifests/sha256:ab" },
            { "name": "sha256-cd", "url": "https://packages.example.com/v2/acme/api/blobs/sha256:cd" }
        ]
    })
}

/// What was uploaded, by blob name.
pub async fn uploaded(server: &MockServer) -> Vec<(String, Vec<u8>)> {
    let mut uploads: Vec<_> = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|request| request.url.path().starts_with("/bucket/"))
        .map(|request| {
            let name = request.url.path()["/bucket/".len()..].to_owned();
            (name, request.body)
        })
        .collect();
    uploads.sort();
    uploads
}

pub async fn calls(server: &MockServer, endpoint: &str) -> usize {
    let requests = server.received_requests().await.unwrap();
    requests.iter().filter(|r| r.url.path() == endpoint).count()
}

/// The bodies of all `init` requests, in order.
pub async fn inits(server: &MockServer) -> Vec<Value> {
    let requests = server.received_requests().await.unwrap();
    requests
        .iter()
        .filter(|request| request.url.path() == INIT)
        .map(|request| serde_json::from_slice(&request.body).unwrap())
        .collect()
}

/// The version names of all `init` requests, in order.
pub async fn published(server: &MockServer) -> Vec<String> {
    let bodies = inits(server).await;
    let versions = bodies.iter().map(|body| body["version"].as_str().unwrap());
    versions.map(str::to_owned).collect()
}

/// Answers the `init` of the version `version` with `answer` instead.
pub async fn on_init(server: &MockServer, version: &str, times: u64, answer: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path(INIT))
        .and(wiremock::matchers::body_partial_json(
            json!({ "version": version }),
        ))
        .respond_with(answer)
        .up_to_n_times(times)
        .with_priority(1)
        .mount(server)
        .await;
}
