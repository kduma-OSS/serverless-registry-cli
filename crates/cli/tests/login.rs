//! `sreg login` and `--login` against a mock registry: the session, the poll and what is
//! done with the token that comes back.

mod common;
#[cfg(feature = "oci")]
#[path = "../../eco-oci/tests/common/mod.rs"]
mod layouts;

use common::{error, json, sreg, sreg_with, stdout_json, TOKEN};
use predicates::prelude::*;
use serde_json::{json, Value};
use wiremock::matchers::header;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer};

const ISSUED: &str =
    "reader:st.eyJ0eXAiOiJzdCJ9.c2lnbmF0dXJlLXNpZ25hdHVyZS1zaWduYXR1cmUtc2lnbmF0dXJlLTEyMw";
const POLL_TOKEN: &str = "poll-token-for-the-cli-only-0123456789abcdef";

fn session_response(server: &MockServer) -> wiremock::ResponseTemplate {
    json(
        201,
        json!({
            "session": "signed-session-id",
            "url": format!("{}/authorize/signed-session-id", server.uri()),
            "poll_token": POLL_TOKEN,
            "interval": 0,
            "expires_at": "2026-10-28T10:10:00.000Z"
        }),
    )
}

fn approved(kind: &str) -> wiremock::ResponseTemplate {
    json(
        200,
        json!({
            "status": "approved",
            "token": ISSUED,
            "expires_at": "2026-10-28T11:00:00.000Z",
            "project": "reader",
            "kind": kind
        }),
    )
}

/// A registry that creates one session and answers the first poll with "pending".
async fn login_server(kind: &str) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/auth/sessions"))
        .respond_with(session_response(&server))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v1/auth/sessions/poll"))
        .respond_with(json(202, json!({ "status": "pending" })))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v1/auth/sessions/poll"))
        .respond_with(approved(kind))
        .with_priority(2)
        .mount(&server)
        .await;
    server
}

fn bodies(requests: &[wiremock::Request], endpoint: &str) -> Vec<Value> {
    requests
        .iter()
        .filter(|request| request.url.path() == endpoint)
        .map(|request| serde_json::from_slice(&request.body).unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn login_prints_an_export_line_and_keeps_the_rest_on_stderr() {
    let server = login_server("read").await;

    sreg(&server, &["login", "--no-browser"])
        .await
        .success()
        .stdout(predicate::eq(format!("export REGISTRY_TOKEN='{ISSUED}'\n")))
        .stderr(predicate::str::contains(
            "Requesting a token to download packages.",
        ))
        .stderr(predicate::str::contains(format!(
            "{}/authorize/signed-session-id",
            server.uri()
        )))
        .stderr(predicate::str::contains("signed in as reader (read)"))
        .stderr(predicate::str::contains("st.").not())
        .stderr(predicate::str::contains(POLL_TOKEN).not());

    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        bodies(&requests, "/api/v1/auth/sessions"),
        vec![json!({ "purpose": "pull" })]
    );
    let polls = bodies(&requests, "/api/v1/auth/sessions/poll");
    assert_eq!(polls.len(), 2);
    assert_eq!(
        polls[0],
        json!({ "session": "signed-session-id", "poll_token": POLL_TOKEN })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_environment_can_turn_the_browser_off_with_the_usual_spellings() {
    for value in ["1", "true", "yes"] {
        let server = login_server("read").await;

        sreg_with(&server, &["login"], &[("SREG_NO_BROWSER", value)])
            .await
            .success()
            .stdout(predicate::str::starts_with("export REGISTRY_TOKEN="));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn login_never_sends_the_static_token() {
    let server = login_server("read").await;

    sreg(&server, &["login", "--no-browser"]).await.success();

    for request in server.received_requests().await.unwrap() {
        assert!(
            !request.headers.contains_key("authorization"),
            "{} carried a credential",
            request.url.path()
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn login_json_is_the_only_stdout() {
    let server = login_server("read").await;

    let assert = sreg(&server, &["login", "--no-browser", "--json"])
        .await
        .success();

    let body = stdout_json(&assert);
    assert_eq!(body["token"], ISSUED);
    assert_eq!(body["expiresAt"], "2026-10-28T11:00:00.000Z");
    assert_eq!(body["project"], "reader");
    assert_eq!(body["kind"], "read");
}

#[tokio::test(flavor = "multi_thread")]
async fn login_asks_to_publish_the_listed_versions() {
    let server = login_server("publish").await;

    sreg(
        &server,
        &[
            "login",
            "--no-browser",
            "--publish",
            "composer:acme/sdk@1.4.0",
            "--publish",
            "npm:@acme/sdk@2.0.0",
        ],
    )
    .await
    .success()
    .stderr(predicate::str::contains("composer acme/sdk 1.4.0"))
    .stderr(predicate::str::contains("npm @acme/sdk 2.0.0"));

    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        bodies(&requests, "/api/v1/auth/sessions"),
        vec![json!({
            "purpose": "publish",
            "scopes": [
                { "eco": "composer", "package": "acme/sdk", "version": "1.4.0" },
                { "eco": "npm", "package": "@acme/sdk", "version": "2.0.0" }
            ]
        })]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn login_rejects_a_malformed_publish_spec_before_calling_the_registry() {
    let server = MockServer::start().await;

    sreg(&server, &["login", "--no-browser", "--publish", "acme/sdk"])
        .await
        .code(1)
        .stderr(predicate::str::contains(
            "expected <ecosystem>:<package>@<version>",
        ));

    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn login_refuses_an_ecosystem_this_version_does_not_know() {
    let server = MockServer::start().await;

    for args in [
        ["--publish", "deb:acme/app@1.0.0"],
        ["--yank", "deb:acme/app@1.0.0"],
        ["--unyank", "deb:acme/app@1.0.0"],
        ["--delete", "deb:acme/app@1.0.0"],
        ["--delete-package", "deb:acme/app"],
    ] {
        sreg(&server, &["login", "--no-browser", args[0], args[1]])
            .await
            .code(1)
            .stdout(predicate::str::is_empty())
            .stderr(predicate::str::contains(args[1]))
            .stderr(predicate::str::contains(
                "this version of sreg does not support the `deb` ecosystem",
            ))
            .stderr(predicate::str::contains("upgrade sreg"))
            .stderr(predicate::str::contains("hint: this is sreg"));
    }

    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_login_fails() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/auth/sessions"))
        .respond_with(session_response(&server))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v1/auth/sessions/poll"))
        .respond_with(error(403, "forbidden", "The login was refused."))
        .mount(&server)
        .await;

    sreg(&server, &["login", "--no-browser"])
        .await
        .code(1)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("The login was refused."));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_expired_session_fails() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/auth/sessions"))
        .respond_with(session_response(&server))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v1/auth/sessions/poll"))
        .respond_with(error(404, "not_found", "The login session has expired."))
        .mount(&server)
        .await;

    sreg(&server, &["login", "--no-browser"])
        .await
        .code(1)
        .stderr(predicate::str::contains("The login session has expired."));
}

#[tokio::test(flavor = "multi_thread")]
async fn auth_login_writes_the_issued_token_instead_of_the_static_one() {
    let server = login_server("read").await;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("auth.json");

    sreg(
        &server,
        &[
            "auth",
            "composer",
            "--login",
            "--no-browser",
            "--write",
            file.to_str().unwrap(),
        ],
    )
    .await
    .success()
    .stdout(predicate::str::contains(ISSUED).not())
    .stderr(predicate::str::contains(
        "Requesting a token to download packages.",
    ));

    let written = std::fs::read_to_string(&file).unwrap();
    assert!(written.contains(ISSUED), "{written}");
    assert!(!written.contains(TOKEN));
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        bodies(&requests, "/api/v1/auth/sessions"),
        vec![json!({ "purpose": "pull", "eco": "composer" })]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn auth_login_signs_docker_in_with_a_pull_token() {
    let server = login_server("read").await;

    let args = ["auth", "oci", "--login", "--no-browser", "--json"];
    let report = stdout_json(&sreg(&server, &args).await.success());

    assert_eq!(report["username"], "reader");
    assert_eq!(report["password"], ISSUED["reader:".len()..]);
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        bodies(&requests, "/api/v1/auth/sessions"),
        vec![json!({ "purpose": "pull", "eco": "oci" })]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn login_conflicts_with_oidc() {
    let server = MockServer::start().await;

    sreg(&server, &["auth", "composer", "--login", "--oidc"])
        .await
        .failure()
        .stderr(predicate::str::contains("cannot be used with"));
}

#[cfg(feature = "generic")]
#[tokio::test(flavor = "multi_thread")]
async fn generic_get_login_downloads_with_the_issued_token() {
    let server = login_server("read").await;
    Mock::given(method("GET"))
        .and(path("/generic/tools%2Fcli/latest"))
        .and(header("authorization", format!("Bearer {ISSUED}").as_str()))
        .respond_with(json(
            200,
            json!({
                "name": "tools/cli", "version": "1.0.0", "published": "2026-10-28T10:12:00Z",
                "yanked": false, "meta": {}, "files": []
            }),
        ))
        .expect(1)
        .mount(&server)
        .await;

    sreg(
        &server,
        &["generic", "get", "tools/cli", "--login", "--no-browser"],
    )
    .await
    // The version has no files: the command fails after it used the token.
    .code(1)
    .stderr(predicate::str::contains("has no files"));

    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        bodies(&requests, "/api/v1/auth/sessions"),
        vec![json!({ "purpose": "pull", "eco": "generic" })]
    );
}

#[cfg(feature = "generic")]
#[tokio::test(flavor = "multi_thread")]
async fn generic_publish_login_asks_for_exactly_the_published_version() {
    let server = login_server("publish").await;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("cli-linux.tar.gz");
    std::fs::write(&file, b"hello").unwrap();
    let spec = dir.path().join("files.json");
    std::fs::write(
        &spec,
        serde_json::to_string(&json!([{ "path": file }])).unwrap(),
    )
    .unwrap();
    Mock::given(method("POST"))
        .and(path("/api/v1/publish/init"))
        .and(header("authorization", format!("Bearer {ISSUED}").as_str()))
        .respond_with(common::init_responder(&server, "upload-login-0001"))
        .expect(1)
        .mount(&server)
        .await;

    sreg_with(
        &server,
        &[
            "generic",
            "publish",
            "tools/cli",
            "1.0.0",
            "--spec",
            spec.to_str().unwrap(),
            "--no-append",
            "--dry-run",
            "--login",
            "--no-browser",
        ],
        &[],
    )
    .await
    .success();

    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        bodies(&requests, "/api/v1/auth/sessions"),
        vec![json!({
            "purpose": "publish",
            "scopes": [{ "eco": "generic", "package": "tools/cli", "version": "1.0.0" }]
        })]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unauthorized_answer_suggests_signing_in_again() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/whoami"))
        .respond_with(error(401, "unauthorized", "Authentication required."))
        .mount(&server)
        .await;

    sreg(&server, &["whoami"])
        .await
        .code(1)
        .stderr(predicate::str::contains("sreg login"));
}

#[tokio::test(flavor = "multi_thread")]
async fn login_asks_for_a_yank_of_the_listed_versions() {
    let server = login_server("admin").await;

    sreg(
        &server,
        &["login", "--no-browser", "--yank", "npm:@acme/sdk@2.3.1"],
    )
    .await
    .success()
    .stdout(predicate::eq(format!("export REGISTRY_TOKEN='{ISSUED}'\n")))
    .stderr(predicate::str::contains("admin token to YANK"))
    .stderr(predicate::str::contains("npm @acme/sdk 2.3.1"));

    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        bodies(&requests, "/api/v1/auth/sessions"),
        vec![json!({
            "purpose": "yank",
            "scopes": [{ "eco": "npm", "package": "@acme/sdk", "version": "2.3.1" }]
        })]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn login_asks_for_an_unyank_of_the_listed_versions() {
    let server = login_server("admin").await;

    sreg(
        &server,
        &["login", "--no-browser", "--unyank", "npm:@acme/sdk@2.3.1"],
    )
    .await
    .success()
    .stdout(predicate::eq(format!("export REGISTRY_TOKEN='{ISSUED}'\n")))
    .stderr(predicate::str::contains("admin token to UNYANK"))
    .stderr(predicate::str::contains("npm @acme/sdk 2.3.1"));

    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        bodies(&requests, "/api/v1/auth/sessions"),
        vec![json!({
            "purpose": "unyank",
            "scopes": [{ "eco": "npm", "package": "@acme/sdk", "version": "2.3.1" }]
        })]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn login_unyank_on_an_older_registry_points_to_its_version() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/auth/sessions"))
        .respond_with(error(
            400,
            "invalid_request",
            "`purpose` must be `pull`, `publish`, `yank` or `delete`.",
        ))
        .mount(&server)
        .await;

    sreg(
        &server,
        &["login", "--no-browser", "--unyank", "npm:@acme/sdk@2.3.1"],
    )
    .await
    .code(1)
    .stderr(predicate::str::contains("older than the unyank support"));
}

#[tokio::test(flavor = "multi_thread")]
async fn login_asks_for_a_delete_of_versions_and_whole_packages() {
    let server = login_server("admin").await;

    sreg(
        &server,
        &[
            "login",
            "--no-browser",
            "--delete",
            "cargo:acme-core@1.4.2",
            "--delete-package",
            "composer:acme/sdk",
        ],
    )
    .await
    .success()
    .stderr(predicate::str::contains("admin token to DELETE"))
    .stderr(predicate::str::contains("the whole package"));

    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        bodies(&requests, "/api/v1/auth/sessions"),
        vec![json!({
            "purpose": "delete",
            "scopes": [
                { "eco": "cargo", "package": "acme-core", "version": "1.4.2" },
                { "eco": "composer", "package": "acme/sdk" }
            ]
        })]
    );
}

#[test]
fn login_purposes_exclude_each_other() {
    for args in [
        ["login", "--yank", "npm:a@1.0.0", "--delete", "npm:a@1.0.0"],
        ["login", "--yank", "npm:a@1.0.0", "--publish", "npm:a@1.0.0"],
        ["login", "--unyank", "npm:a@1.0.0", "--yank", "npm:a@1.0.0"],
        [
            "login",
            "--unyank",
            "npm:a@1.0.0",
            "--delete",
            "npm:a@1.0.0",
        ],
        [
            "login",
            "--unyank",
            "npm:a@1.0.0",
            "--publish",
            "npm:a@1.0.0",
        ],
        [
            "login",
            "--delete-package",
            "npm:a",
            "--publish",
            "npm:a@1.0.0",
        ],
    ] {
        assert_cmd::cargo::cargo_bin_cmd!("sreg")
            .args(args)
            .assert()
            .code(1)
            .stderr(predicate::str::contains("cannot be used with"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn yank_with_login_uses_the_approved_admin_token() {
    let server = login_server("admin").await;
    Mock::given(method("POST"))
        .and(path("/api/v1/packages/npm/@acme%2Fsdk/2.3.1/yank"))
        .and(header("authorization", format!("Bearer {ISSUED}").as_str()))
        .respond_with(json(
            200,
            json!({
                "eco": "npm", "name": "@acme/sdk", "version": "2.3.1",
                "published": "2026-10-28T10:12:00Z", "yanked": true, "files": []
            }),
        ))
        .expect(1)
        .mount(&server)
        .await;

    sreg(
        &server,
        &[
            "yank",
            "npm",
            "@acme/sdk",
            "2.3.1",
            "--login",
            "--no-browser",
        ],
    )
    .await
    .success()
    .stdout(predicate::str::contains("Yanked npm @acme/sdk 2.3.1"));

    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        bodies(&requests, "/api/v1/auth/sessions"),
        vec![json!({
            "purpose": "yank",
            "scopes": [{ "eco": "npm", "package": "@acme/sdk", "version": "2.3.1" }]
        })]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn unyank_with_login_uses_the_approved_admin_token() {
    let server = login_server("admin").await;
    Mock::given(method("POST"))
        .and(path("/api/v1/packages/npm/@acme%2Fsdk/2.3.1/unyank"))
        .and(header("authorization", format!("Bearer {ISSUED}").as_str()))
        .respond_with(json(
            200,
            json!({
                "eco": "npm", "name": "@acme/sdk", "version": "2.3.1",
                "published": "2026-10-28T10:12:00Z", "yanked": false, "files": []
            }),
        ))
        .expect(1)
        .mount(&server)
        .await;

    sreg(
        &server,
        &[
            "unyank",
            "npm",
            "@acme/sdk",
            "2.3.1",
            "--login",
            "--no-browser",
        ],
    )
    .await
    .success()
    .stdout(predicate::str::contains("Unyanked npm @acme/sdk 2.3.1"));

    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        bodies(&requests, "/api/v1/auth/sessions"),
        vec![json!({
            "purpose": "unyank",
            "scopes": [{ "eco": "npm", "package": "@acme/sdk", "version": "2.3.1" }]
        })]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_unyank_login_stops_before_any_unyank() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/auth/sessions"))
        .respond_with(session_response(&server))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v1/auth/sessions/poll"))
        .respond_with(error(403, "forbidden", "The login was refused."))
        .mount(&server)
        .await;

    sreg(
        &server,
        &[
            "unyank",
            "npm",
            "@acme/sdk",
            "2.3.1",
            "--login",
            "--no-browser",
        ],
    )
    .await
    .code(1)
    .stderr(predicate::str::contains("refused"));

    let requests = server.received_requests().await.unwrap();
    assert!(requests
        .iter()
        .all(|request| !request.url.path().contains("/packages/")));
}

#[tokio::test(flavor = "multi_thread")]
async fn delete_all_with_login_asks_for_the_whole_package() {
    let server = login_server("admin").await;
    Mock::given(method("DELETE"))
        .and(path("/api/v1/packages/composer/acme%2Fsdk"))
        .and(header("authorization", format!("Bearer {ISSUED}").as_str()))
        .respond_with(json(
            200,
            json!({ "eco": "composer", "name": "acme/sdk", "deletedVersions": ["1.2.0"] }),
        ))
        .expect(1)
        .mount(&server)
        .await;

    sreg(
        &server,
        &[
            "delete",
            "composer",
            "acme/sdk",
            "--all",
            "--yes",
            "--login",
            "--no-browser",
        ],
    )
    .await
    .success();

    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        bodies(&requests, "/api/v1/auth/sessions"),
        vec![json!({
            "purpose": "delete",
            "scopes": [{ "eco": "composer", "package": "acme/sdk" }]
        })]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_yank_login_stops_before_any_yank() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/auth/sessions"))
        .respond_with(session_response(&server))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v1/auth/sessions/poll"))
        .respond_with(error(403, "forbidden", "The login was refused."))
        .mount(&server)
        .await;

    sreg(
        &server,
        &[
            "yank",
            "npm",
            "@acme/sdk",
            "2.3.1",
            "--login",
            "--no-browser",
        ],
    )
    .await
    .code(1)
    .stderr(predicate::str::contains("refused"));

    let requests = server.received_requests().await.unwrap();
    assert!(requests
        .iter()
        .all(|request| !request.url.path().contains("/packages/")));
}

/// The versions a publish login asked to approve, as `package@version`.
#[cfg(feature = "oci")]
async fn approved_versions(server: &MockServer) -> Vec<String> {
    let requests = server.received_requests().await.unwrap();
    let sessions = bodies(&requests, "/api/v1/auth/sessions");
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["purpose"], "publish");
    sessions[0]["scopes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|scope| {
            assert_eq!(scope["eco"], "oci");
            let text = |key: &str| scope[key].as_str().unwrap().to_owned();
            format!("{}@{}", text("package"), text("version"))
        })
        .collect()
}

/// Lists `acme/api` for the configured token: `stable` is on 1.4.1.
#[cfg(feature = "oci")]
async fn mount_repository(server: &MockServer) {
    let version = |version: &str, tags: Value| {
        json!({
            "version": version, "published": "2026-10-28T10:12:00Z", "yanked": false,
            "files": [],
            "oci": {
                "digest": format!("sha256:{}", "a".repeat(64)), "mediaType": layouts::OCI_INDEX,
                "kind": "image", "tags": tags
            }
        })
    };
    let versions = [
        version("1.4.2", json!(["1", "1.4", "latest"])),
        version("1.4.1", json!(["stable"])),
        version("1.4.0", json!([])),
    ];
    Mock::given(method("GET"))
        .and(path("/api/v1/packages/oci/acme%2Fapi"))
        .and(header("authorization", format!("Bearer {TOKEN}").as_str()))
        .respond_with(json(
            200,
            json!({ "eco": "oci", "name": "acme/api", "versions": versions }),
        ))
        .mount(server)
        .await;
}

#[cfg(feature = "oci")]
#[tokio::test(flavor = "multi_thread")]
async fn oci_publish_login_also_approves_the_version_a_tag_moves_from() {
    let (layout, _) = layouts::TestLayout::single_arch();
    let dir = tempfile::tempdir().unwrap();
    let source = layout.write_tar(dir.path());
    let base = [
        "oci",
        "publish",
        source.to_str().unwrap(),
        "acme/api:1.5.0",
        "--dry-run",
        "--login",
        "--no-browser",
        "--tag",
        "stable",
    ];
    // Found with the configured token, named by hand, and not known at all.
    for (readable, extra, expected) in [
        (true, &[][..], &["acme/api@1.5.0", "acme/api@1.4.1"][..]),
        (
            false,
            &["--current", "1.3.0"],
            &["acme/api@1.5.0", "acme/api@1.3.0"],
        ),
        (false, &[], &["acme/api@1.5.0"]),
    ] {
        let server = login_server("publish").await;
        Mock::given(method("POST"))
            .and(path("/api/v1/publish/init"))
            .and(header("authorization", format!("Bearer {ISSUED}").as_str()))
            .respond_with(common::init_responder(&server, "upload-login-0001"))
            .expect(1)
            .mount(&server)
            .await;
        if readable {
            mount_repository(&server).await;
        }

        let assert = sreg(&server, &[&base[..], extra].concat()).await.success();

        let stderr = String::from_utf8_lossy(&assert.get_output().stderr).into_owned();
        let unknown = !readable && extra.is_empty();
        assert_eq!(stderr.contains("--current <VERSION>"), unknown, "{stderr}");
        assert_eq!(approved_versions(&server).await, expected);
    }
}

/// The approval of the image covers what is attached to it.
#[cfg(feature = "oci")]
#[tokio::test(flavor = "multi_thread")]
async fn oci_publish_login_asks_for_the_image_and_not_for_its_referrers() {
    let (mut layout, root) = layouts::TestLayout::single_arch();
    let sbom = layout.artifact("sbom", Some(&root));
    layout.list(&sbom, None);
    let dir = tempfile::tempdir().unwrap();
    let image = layout.write_tar(dir.path());
    layout.entries.remove(0);
    let alone = layout.write_dir(&dir.path().join("alone"));
    let login = ["--dry-run", "--login", "--no-browser"];
    for (args, expected) in [
        (
            &[image.to_str().unwrap(), "acme/api:1.5.0"][..],
            "acme/api@1.5.0",
        ),
        (
            &[alone.to_str().unwrap(), "acme/api", "--current", "1.4.0"],
            "acme/api@1.4.0",
        ),
    ] {
        let server = login_server("publish").await;
        Mock::given(method("POST"))
            .and(path("/api/v1/publish/init"))
            .respond_with(common::init_responder(&server, "upload-login-0001"))
            .expect(1)
            .mount(&server)
            .await;
        sreg(&server, &[&["oci", "publish"], args, &login].concat())
            .await
            .success();
        assert_eq!(approved_versions(&server).await, [expected]);
    }
}

#[cfg(feature = "oci")]
#[tokio::test(flavor = "multi_thread")]
async fn oci_tag_and_untag_login_approve_the_versions_involved() {
    let digest = format!("sha256:{}", "a".repeat(64));
    for (args, readable, expected) in [
        (
            &["tag", "acme/api", "stable", "1.4.2"][..],
            true,
            &["acme/api@1.4.2", "acme/api@1.4.1"][..],
        ),
        (
            &[
                "tag",
                "acme/api",
                "stable",
                "1.4.2",
                "--digest",
                &digest,
                "--current",
                "1.4.0",
            ],
            false,
            &["acme/api@1.4.2", "acme/api@1.4.0"],
        ),
        (&["untag", "acme/api", "stable"], true, &["acme/api@1.4.1"]),
        (
            &["untag", "acme/api", "stable", "--current", "1.4.0"],
            false,
            &["acme/api@1.4.0"],
        ),
    ] {
        let server = login_server("publish").await;
        if readable {
            mount_repository(&server).await;
        }
        let answer = json!({
            "eco": "oci", "name": "acme/api", "tag": "stable", "version": "1.4.2",
            "digest": digest, "deleted": true
        });
        Mock::given(path("/api/v1/packages/oci/acme%2Fapi/tags/stable"))
            .and(header("authorization", format!("Bearer {ISSUED}").as_str()))
            .respond_with(json(200, answer))
            .expect(1)
            .mount(&server)
            .await;

        let command = [&["oci"], args, &["--login", "--no-browser"]].concat();
        sreg(&server, &command).await.success();

        assert_eq!(approved_versions(&server).await, expected, "{args:?}");
    }

    // Without a way to learn the digest or the current version nobody is asked to approve.
    let server = MockServer::start().await;
    for (args, expected) in [
        (&["tag", "acme/api", "stable", "1.4.2"][..], "--digest"),
        (&["untag", "acme/api", "stable"], "--current"),
    ] {
        let command = [&["oci"], args, &["--login", "--no-browser"]].concat();
        sreg(&server, &command)
            .await
            .code(1)
            .stderr(predicate::str::contains(expected));
    }
    let requests = server.received_requests().await.unwrap();
    assert!(bodies(&requests, "/api/v1/auth/sessions").is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn login_takes_oci_versions() {
    let server = login_server("publish").await;

    let versions = ["oci:acme/team/api@1.4.2", "oci:acme/team/api@1.4.1"];
    let args = [
        "login",
        "--no-browser",
        "--publish",
        versions[0],
        "--publish",
        versions[1],
    ];
    sreg(&server, &args).await.success();

    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        bodies(&requests, "/api/v1/auth/sessions"),
        vec![json!({
            "purpose": "publish",
            "scopes": [
                { "eco": "oci", "package": "acme/team/api", "version": "1.4.2" },
                { "eco": "oci", "package": "acme/team/api", "version": "1.4.1" }
            ]
        })]
    );
}
