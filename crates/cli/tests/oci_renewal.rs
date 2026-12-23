//! `sreg oci publish` when the token expires before everything is committed.

#![cfg(feature = "oci")]

mod common;
#[path = "../../eco-oci/tests/common/mod.rs"]
mod layouts;
mod oci_registry;
#[path = "../../eco-oci/tests/source/mod.rs"]
mod source;

use std::path::PathBuf;

use common::{error, json, sreg, sreg_with, stdout_json};
use layouts::{hex, TestLayout};
use oci_registry::{calls, published, registry, uploaded, COMMIT, INIT, UPLOAD_ID};
use predicates::prelude::*;
use serde_json::{json, Value};
use tempfile::TempDir;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const SESSIONS: &str = "/api/v1/auth/sessions";
const POLL: &str = "/api/v1/auth/sessions/poll";
const FIRST: &str = "acme:st.first.signature";
const SECOND: &str = "acme:st.second.signature";

/// An image with an SBOM attached to it, and the version name of the SBOM.
fn image() -> (TempDir, PathBuf, String) {
    let (mut layout, root) = TestLayout::single_arch();
    let sbom = layout.artifact("sbom", Some(&root));
    layout.list(&sbom, None);
    let dir = tempfile::tempdir().unwrap();
    let source = layout.write_tar(dir.path());
    (dir, source, format!("untagged-sha256-{}", hex(&sbom)))
}

fn approved(token: &str) -> ResponseTemplate {
    json(
        200,
        json!({
            "status": "approved", "token": token, "project": token.split(':').next(),
            "expires_at": "2026-10-28T11:00:00.000Z", "kind": "publish"
        }),
    )
}

/// Answers the login sessions with `answers`, in this order.
async fn on_login(server: &MockServer, answers: Vec<ResponseTemplate>) {
    let session = json!({
        "session": "signed-session-id", "poll_token": "poll-token", "interval": 0,
        "url": format!("{}/authorize/signed-session-id", server.uri()),
        "expires_at": "2026-10-28T10:10:00.000Z"
    });
    Mock::given(path(SESSIONS))
        .respond_with(json(201, session))
        .mount(server)
        .await;
    for (answer, priority) in answers.into_iter().zip(1..) {
        Mock::given(path(POLL))
            .respond_with(answer)
            .up_to_n_times(1)
            .with_priority(priority)
            .mount(server)
            .await;
    }
}

/// Answers `endpoint` with `401` for `token`.
async fn expire(server: &MockServer, endpoint: &str, token: &str) {
    Mock::given(path(endpoint))
        .and(header("authorization", format!("Bearer {token}").as_str()))
        .respond_with(error(401, "unauthorized", "The token has expired."))
        .with_priority(1)
        .mount(server)
        .await;
}

/// The bodies and tokens of the requests to `endpoint`, in order.
async fn sent(server: &MockServer, endpoint: &str) -> Vec<(Value, String)> {
    let requests = server.received_requests().await.unwrap();
    let to_endpoint = requests.iter().filter(|r| r.url.path() == endpoint);
    to_endpoint
        .map(|request| {
            let token = request.headers.get("authorization");
            (
                serde_json::from_slice(&request.body).unwrap(),
                token
                    .map_or("", |token| &token.to_str().unwrap()["Bearer ".len()..])
                    .to_owned(),
            )
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_login_that_expires_before_the_commit_is_approved_again() {
    let (_dir, source, _) = image();
    let server = registry(&[]).await;
    on_login(&server, vec![approved(FIRST), approved(SECOND)]).await;
    expire(&server, COMMIT, FIRST).await;

    let args = [
        "oci",
        "publish",
        source.to_str().unwrap(),
        "acme/api:1.4.2",
        "--login",
        "--no-browser",
        "--json",
    ];
    let assert = sreg(&server, &args)
        .await
        .success()
        .stderr(predicate::str::contains("has expired before everything"))
        .stderr(predicate::str::contains(
            "approve the same request again as acme",
        ))
        .stderr(predicate::str::contains("signature").not());

    // Still one document, with what became of the SBOM.
    let report = stdout_json(&assert);
    assert_eq!(report["version"], "1.4.2");
    assert_eq!(report["referrers"][0]["status"], "published");

    let upload = json!({ "uploadId": UPLOAD_ID });
    let commits = sent(&server, COMMIT).await;
    let expected = [FIRST, SECOND, SECOND].map(|token| (upload.clone(), token.to_owned()));
    assert_eq!(commits, expected);
    // One `init` and one upload of each file, for the image and for the SBOM.
    assert_eq!(calls(&server, INIT).await, 2);
    assert_eq!(uploaded(&server).await.len(), 4 + 3);
    let sessions = sent(&server, SESSIONS).await;
    assert_eq!(sessions.len(), 2);
    assert_eq!(sessions[0].0, sessions[1].0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_token_that_expires_before_an_attached_artifact_is_replaced_too() {
    let (_dir, source, sbom) = image();
    let server = registry(&[]).await;
    on_login(&server, vec![approved(FIRST), approved(SECOND)]).await;
    Mock::given(path(INIT))
        .and(header("authorization", format!("Bearer {FIRST}").as_str()))
        .and(wiremock::matchers::body_partial_json(
            json!({ "version": sbom }),
        ))
        .respond_with(error(401, "unauthorized", "The token has expired."))
        .with_priority(1)
        .mount(&server)
        .await;

    let source = source.to_str().unwrap();
    let args = [
        "oci",
        "publish",
        source,
        "acme/api:1.4.2",
        "--login",
        "--no-browser",
    ];
    sreg(&server, &args)
        .await
        .success()
        .stdout(predicate::str::contains("Published oci acme/api 1.4.2"))
        .stdout(predicate::str::contains(format!("Attached {sbom}")));

    assert_eq!(published(&server).await, ["1.4.2", &sbom, &sbom]);
    assert_eq!(uploaded(&server).await.len(), 4 + 3);
    assert_eq!(calls(&server, SESSIONS).await, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unanswered_renewal_is_asked_again() {
    let (_dir, source, _) = image();
    let server = registry(&[]).await;
    let ended = error(404, "not_found", "This login request has expired.");
    on_login(&server, vec![approved(FIRST), ended, approved(SECOND)]).await;
    expire(&server, COMMIT, FIRST).await;

    let source = source.to_str().unwrap();
    let args = [
        "oci",
        "publish",
        source,
        "acme/api:1.4.2",
        "--login",
        "--no-browser",
    ];
    sreg(&server, &args)
        .await
        .success()
        .stderr(predicate::str::contains("asking again"));
    assert_eq!(calls(&server, SESSIONS).await, 3);
    assert_eq!(calls(&server, INIT).await, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_renewal_that_is_refused_ends_the_publish() {
    let (_dir, source, _) = image();
    let source = source.to_str().unwrap();
    let args = [
        "oci",
        "publish",
        source,
        "acme/api:1.4.2",
        "--login",
        "--no-browser",
    ];
    for (answer, expected) in [
        (
            error(403, "forbidden", "The request was refused."),
            "The request was refused.",
        ),
        (
            approved("other:st.third.signature"),
            "approved as other, but the upload belongs to acme",
        ),
    ] {
        let server = registry(&[]).await;
        on_login(&server, vec![approved(FIRST), answer]).await;
        expire(&server, COMMIT, FIRST).await;
        sreg(&server, &args)
            .await
            .code(1)
            .stdout(predicate::str::is_empty())
            .stderr(predicate::str::contains("could not be renewed"))
            .stderr(predicate::str::contains(expected))
            .stderr(predicate::str::contains("run the command again"));
        assert_eq!(calls(&server, COMMIT).await, 1);
        assert_eq!(calls(&server, SESSIONS).await, 2);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_static_token_is_never_replaced() {
    let (_dir, source, _) = image();
    let server = registry(&[]).await;
    expire(&server, COMMIT, common::TOKEN).await;

    let args = ["oci", "publish", source.to_str().unwrap(), "acme/api:1.4.2"];
    sreg(&server, &args)
        .await
        .code(1)
        .stderr(predicate::str::contains("401"));
    assert_eq!(calls(&server, COMMIT).await, 1);
    assert_eq!(calls(&server, SESSIONS).await, 0);
}

/// GitHub's token endpoint: `first`, and `second` from then on.
async fn on_oidc(server: &MockServer) -> [(&'static str, String); 2] {
    for (jwt, times, priority) in [("eyJ.first.sig", 1, 1), ("eyJ.second.sig", 9, 2)] {
        Mock::given(method("GET"))
            .and(path("/oidc"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "value": jwt })))
            .up_to_n_times(times)
            .with_priority(priority)
            .mount(server)
            .await;
    }
    [
        (
            "ACTIONS_ID_TOKEN_REQUEST_URL",
            format!("{}/oidc?api-version=2.0", server.uri()),
        ),
        ("ACTIONS_ID_TOKEN_REQUEST_TOKEN", "request-token".to_owned()),
    ]
}

/// The commit of a layout and of a copy from another registry with a new OIDC token.
#[tokio::test(flavor = "multi_thread")]
async fn an_oidc_token_that_expires_before_the_commit_is_requested_again() {
    let (_dir, tar, _) = image();
    let signed = source::Signed::new();
    let other = signed.source.clone().start().await;
    let reference = other.reference("1.4.2");
    for from in [
        &[tar.to_str().unwrap()][..],
        &["--from-registry", &reference],
    ] {
        let server = registry(&[]).await;
        let env = on_oidc(&server).await;
        let env = env.each_ref().map(|(name, value)| (*name, value.as_str()));
        expire(&server, COMMIT, "ci-acme:gh.eyJ.first.sig").await;

        let args = [
            &["oci", "publish"],
            from,
            &["acme/api:1.4.2", "--no-referrers", "--oidc"],
            &["--oidc-project", "ci-acme"],
        ]
        .concat();
        sreg_with(&server, &args, &env)
            .await
            .success()
            .stderr(predicate::str::contains("requesting a new one"));

        let tokens: Vec<_> = sent(&server, COMMIT).await;
        let tokens: Vec<_> = tokens.iter().map(|(_, token)| token.as_str()).collect();
        assert_eq!(
            tokens,
            ["ci-acme:gh.eyJ.first.sig", "ci-acme:gh.eyJ.second.sig"]
        );
        assert_eq!(calls(&server, INIT).await, 1);
        let uploads = uploaded(&server).await;
        let mut names: Vec<_> = uploads.iter().map(|(name, _)| name).collect();
        names.dedup();
        assert_eq!(names.len(), uploads.len(), "a file was uploaded twice");
    }
}
