//! `sreg yank`, `sreg unyank` and `sreg delete` against a mock registry.

mod common;

use common::{error, json, sreg, sreg_with, stdout_json};
use predicates::prelude::*;
use serde_json::json;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test(flavor = "multi_thread")]
async fn yank_posts_to_the_encoded_version_path() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/packages/npm/@acme%2Fsdk/2.3.1/yank"))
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

    sreg(&server, &["yank", "npm", "@acme/sdk", "2.3.1"])
        .await
        .success()
        .stdout(predicate::str::contains("Yanked npm @acme/sdk 2.3.1"));
}

#[tokio::test(flavor = "multi_thread")]
async fn yank_json_prints_the_response() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/packages/composer/acme%2Fsdk/1.2.0/yank"))
        .respond_with(json(
            200,
            json!({
                "eco": "composer", "name": "acme/sdk", "version": "1.2.0",
                "published": "2026-10-28T10:12:00Z", "yanked": true, "files": []
            }),
        ))
        .mount(&server)
        .await;

    let assert = sreg(
        &server,
        &["yank", "composer", "acme/sdk", "1.2.0", "--json"],
    )
    .await
    .success();

    let body = stdout_json(&assert);
    assert_eq!(body["yanked"], true);
    assert_eq!(body["version"], "1.2.0");
}

#[tokio::test(flavor = "multi_thread")]
async fn yank_of_unknown_version_fails() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(error(404, "not_found", "version not found"))
        .mount(&server)
        .await;

    sreg(&server, &["yank", "cargo", "acme-core", "9.9.9"])
        .await
        .code(1)
        .stderr(predicate::str::contains("version not found"));
}

#[tokio::test(flavor = "multi_thread")]
async fn delete_requires_confirmation_without_a_terminal() {
    let server = MockServer::start().await;

    for args in [
        &["delete", "cargo", "acme-core", "1.4.2"][..],
        &["delete", "cargo", "acme-core", "--all"][..],
    ] {
        sreg(&server, args)
            .await
            .code(1)
            .stderr(predicate::str::contains("--yes"));
    }

    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn delete_version_with_yes() {
    let server = MockServer::start().await;
    Mock::given(method("DELETE"))
        .and(path("/api/v1/packages/cargo/acme-core/1.4.2"))
        .respond_with(json(
            200,
            json!({ "eco": "cargo", "name": "acme-core", "version": "1.4.2", "deleted": true }),
        ))
        .expect(1)
        .mount(&server)
        .await;

    sreg(&server, &["delete", "cargo", "acme-core", "1.4.2", "--yes"])
        .await
        .success()
        .stdout(predicate::str::contains("Deleted cargo acme-core 1.4.2"));
}

#[tokio::test(flavor = "multi_thread")]
async fn delete_all_removes_the_whole_package() {
    let server = MockServer::start().await;
    Mock::given(method("DELETE"))
        .and(path("/api/v1/packages/composer/acme%2Fsdk"))
        .respond_with(json(
            200,
            json!({ "eco": "composer", "name": "acme/sdk", "deletedVersions": ["1.2.0", "1.1.0"] }),
        ))
        .expect(1)
        .mount(&server)
        .await;

    let assert = sreg(
        &server,
        &["delete", "composer", "acme/sdk", "--all", "--yes", "--json"],
    )
    .await
    .success();

    assert_eq!(
        stdout_json(&assert)["deletedVersions"],
        json!(["1.2.0", "1.1.0"])
    );
}

fn yanked(version: &str) -> wiremock::ResponseTemplate {
    json(
        200,
        json!({
            "eco": "npm", "name": "@acme/sdk", "version": version,
            "published": "2026-10-28T10:12:00Z", "yanked": true, "files": []
        }),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn yank_authenticates_with_a_github_token_for_a_named_project() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/oidc"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(json!({ "value": "eyJ.oidc.sig" })),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v1/packages/npm/@acme%2Fsdk/2.3.1/yank"))
        .and(header("authorization", "Bearer ci-admin:gh.eyJ.oidc.sig"))
        .respond_with(yanked("2.3.1"))
        .expect(1)
        .mount(&server)
        .await;
    let request_url = format!("{}/oidc?api-version=2.0", server.uri());

    sreg_with(
        &server,
        &[
            "yank",
            "npm",
            "@acme/sdk",
            "2.3.1",
            "--oidc",
            "--oidc-project",
            "ci-admin",
        ],
        &[
            ("ACTIONS_ID_TOKEN_REQUEST_URL", request_url.as_str()),
            ("ACTIONS_ID_TOKEN_REQUEST_TOKEN", "request-token"),
        ],
    )
    .await
    .success();
}

#[tokio::test(flavor = "multi_thread")]
async fn delete_with_oidc_lets_the_registry_resolve_the_project() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/oidc"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(json!({ "value": "eyJ.oidc.sig" })),
        )
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/api/v1/packages/cargo/acme-core/1.4.2"))
        .and(header("authorization", "Bearer _:gh.eyJ.oidc.sig"))
        .respond_with(json(
            200,
            json!({ "eco": "cargo", "name": "acme-core", "version": "1.4.2", "deleted": true }),
        ))
        .expect(1)
        .mount(&server)
        .await;
    let request_url = format!("{}/oidc?api-version=2.0", server.uri());

    sreg_with(
        &server,
        &["delete", "cargo", "acme-core", "1.4.2", "--yes", "--oidc"],
        &[
            ("ACTIONS_ID_TOKEN_REQUEST_URL", request_url.as_str()),
            ("ACTIONS_ID_TOKEN_REQUEST_TOKEN", "request-token"),
        ],
    )
    .await
    .success();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_naming_an_unknown_ecosystem_is_printed_as_sent() {
    let server = MockServer::start().await;
    let body = json!({
        "eco": "deb", "name": "@acme/sdk", "version": "2.3.1",
        "published": "2026-10-28T10:12:00Z", "yanked": true, "files": []
    });
    Mock::given(method("POST"))
        .and(path("/api/v1/packages/npm/@acme%2Fsdk/2.3.1/yank"))
        .respond_with(json(200, body.clone()))
        .mount(&server)
        .await;

    sreg(&server, &["yank", "npm", "@acme/sdk", "2.3.1"])
        .await
        .success()
        .stdout(predicate::str::contains("Yanked deb @acme/sdk 2.3.1"));
    let assert = sreg(&server, &["yank", "npm", "@acme/sdk", "2.3.1", "--json"])
        .await
        .success();
    assert_eq!(stdout_json(&assert), body);
}

#[tokio::test(flavor = "multi_thread")]
async fn acting_on_an_unknown_ecosystem_is_refused_before_calling_the_registry() {
    let server = MockServer::start().await;

    for args in [
        &["yank", "deb", "acme/app", "1.0.0"][..],
        &["unyank", "deb", "acme/app", "1.0.0"],
        &["delete", "deb", "acme/app", "1.0.0", "--yes"],
        &["delete", "deb", "acme/app", "--all", "--yes"],
        &["auth", "deb"],
    ] {
        sreg(&server, args)
            .await
            .code(1)
            .stdout(predicate::str::is_empty())
            .stderr(predicate::str::contains("invalid value 'deb'"))
            .stderr(predicate::str::contains(
                "this version of sreg does not support the `deb` ecosystem",
            ))
            .stderr(predicate::str::contains("upgrade sreg"))
            .stderr(predicate::str::contains(
                "https://github.com/kduma-OSS/serverless-registry-cli/releases",
            ));
    }

    // Publishing is a command per ecosystem, so there the unknown one is an unknown command.
    sreg(&server, &["deb", "publish", "--dry-run"])
        .await
        .code(1)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("unrecognized subcommand 'deb'"))
        .stderr(predicate::str::contains(
            "this version of sreg does not support the `deb` ecosystem",
        ))
        .stderr(predicate::str::contains("upgrade sreg"));

    // An ecosystem this version knows is not reported as unsupported, even where it is not
    // an accepted value.
    sreg(&server, &["auth", "generic"])
        .await
        .code(1)
        .stderr(predicate::str::contains("invalid value 'generic'"))
        .stderr(predicate::str::contains("does not support").not());

    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unyank_answer_naming_an_unknown_ecosystem_is_printed_as_sent() {
    let server = MockServer::start().await;
    let body = json!({
        "eco": "deb", "name": "@acme/sdk", "version": "2.3.1",
        "published": "2026-10-28T10:12:00Z", "yanked": false, "files": []
    });
    Mock::given(method("POST"))
        .and(path("/api/v1/packages/npm/@acme%2Fsdk/2.3.1/unyank"))
        .respond_with(json(200, body.clone()))
        .mount(&server)
        .await;

    sreg(&server, &["unyank", "npm", "@acme/sdk", "2.3.1"])
        .await
        .success()
        .stdout(predicate::str::contains("Unyanked deb @acme/sdk 2.3.1"));
    let assert = sreg(&server, &["unyank", "npm", "@acme/sdk", "2.3.1", "--json"])
        .await
        .success();
    assert_eq!(stdout_json(&assert), body);
}

fn unyanked(version: &str) -> wiremock::ResponseTemplate {
    json(
        200,
        json!({
            "eco": "npm", "name": "@acme/sdk", "version": version,
            "published": "2026-10-28T10:12:00Z", "yanked": false, "files": []
        }),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn unyank_posts_to_the_encoded_version_path() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/packages/npm/@acme%2Fsdk/2.3.1/unyank"))
        .respond_with(unyanked("2.3.1"))
        .expect(1)
        .mount(&server)
        .await;

    sreg(&server, &["unyank", "npm", "@acme/sdk", "2.3.1"])
        .await
        .success()
        .stdout(predicate::str::contains(
            "Unyanked npm @acme/sdk 2.3.1; it is offered for new installs again.",
        ));
}

#[tokio::test(flavor = "multi_thread")]
async fn unyank_json_prints_the_response() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/packages/npm/@acme%2Fsdk/2.3.1/unyank"))
        .respond_with(unyanked("2.3.1"))
        .mount(&server)
        .await;

    let assert = sreg(&server, &["unyank", "npm", "@acme/sdk", "2.3.1", "--json"])
        .await
        .success();

    let body = stdout_json(&assert);
    assert_eq!(body["yanked"], false);
    assert_eq!(body["version"], "2.3.1");
}

#[tokio::test(flavor = "multi_thread")]
async fn unyank_of_unknown_version_fails_without_a_hint() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(error(404, "not_found", "Version not found."))
        .mount(&server)
        .await;

    sreg(&server, &["unyank", "cargo", "acme-core", "9.9.9"])
        .await
        .code(1)
        .stderr(predicate::str::contains("Version not found."))
        .stderr(predicate::str::contains("older").not());
}

#[tokio::test(flavor = "multi_thread")]
async fn unyank_on_an_older_registry_points_to_its_version() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(error(404, "not_found", "Not found."))
        .mount(&server)
        .await;

    sreg(&server, &["unyank", "cargo", "acme-core", "1.0.0"])
        .await
        .code(1)
        .stderr(predicate::str::contains(
            "hint: the registry may be older than the unyank support; check its version with \
             `sreg version --registry <url>`",
        ));
}

#[tokio::test(flavor = "multi_thread")]
async fn unyank_behind_a_proxy_html_404_has_no_hint() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(404).set_body_raw(
            "<html><body><h1>404 Not Found</h1></body></html>",
            "text/html",
        ))
        .mount(&server)
        .await;

    sreg(&server, &["unyank", "cargo", "acme-core", "1.0.0"])
        .await
        .code(1)
        .stderr(predicate::str::contains("older than the unyank").not());
}

#[tokio::test(flavor = "multi_thread")]
async fn yank_on_a_registry_answering_not_found_has_no_unyank_hint() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(error(404, "not_found", "Not found."))
        .mount(&server)
        .await;

    sreg(&server, &["yank", "cargo", "acme-core", "1.0.0"])
        .await
        .code(1)
        .stderr(predicate::str::contains("older than the unyank").not());
}

#[tokio::test(flavor = "multi_thread")]
async fn unyank_authenticates_with_a_github_token() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/oidc"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(json!({ "value": "eyJ.oidc.sig" })),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v1/packages/npm/@acme%2Fsdk/2.3.1/unyank"))
        .and(header("authorization", "Bearer _:gh.eyJ.oidc.sig"))
        .respond_with(unyanked("2.3.1"))
        .expect(1)
        .mount(&server)
        .await;
    let request_url = format!("{}/oidc?api-version=2.0", server.uri());

    sreg_with(
        &server,
        &["unyank", "npm", "@acme/sdk", "2.3.1", "--oidc"],
        &[
            ("ACTIONS_ID_TOKEN_REQUEST_URL", request_url.as_str()),
            ("ACTIONS_ID_TOKEN_REQUEST_TOKEN", "request-token"),
        ],
    )
    .await
    .success();
}

#[tokio::test(flavor = "multi_thread")]
async fn oci_versions_and_repositories_are_yanked_unyanked_and_deleted() {
    let server = MockServer::start().await;
    let route = "/api/v1/packages/oci/acme%2Fteam%2Fapi";
    let version = |yanked: bool| {
        json!({
            "eco": "oci", "name": "acme/team/api", "version": "1.4.2",
            "published": "2026-10-28T10:12:00Z", "yanked": yanked,
            "files": [{ "name": "sha256-ab", "size": 2, "sha256": "ab", "role": "manifest" }],
            "oci": {
                "digest": "sha256:ab", "mediaType": "application/vnd.oci.image.index.v1+json",
                "kind": "image", "tags": []
            }
        })
    };
    let deleted = json!({
        "eco": "oci", "name": "acme/team/api", "version": "1.4.2", "deleted": true
    });
    let all = json!({ "eco": "oci", "name": "acme/team/api", "deletedVersions": ["1.4.2"] });
    // The repository is busy at first; the same request is repeated.
    Mock::given(method("DELETE"))
        .and(path(route))
        .respond_with(error(429, "rate_limited", "busy").insert_header("retry-after", "0"))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    for (verb, suffix, body, args) in [
        ("POST", "/1.4.2/yank", version(true), &["yank", "1.4.2"][..]),
        (
            "POST",
            "/1.4.2/unyank",
            version(false),
            &["unyank", "1.4.2"],
        ),
        ("DELETE", "/1.4.2", deleted, &["delete", "1.4.2", "--yes"]),
        ("DELETE", "", all, &["delete", "--all", "--yes"]),
    ] {
        Mock::given(method(verb))
            .and(path(format!("{route}{suffix}")))
            .respond_with(json(200, body.clone()))
            .expect(1)
            .mount(&server)
            .await;

        let command = [&[args[0], "oci", "acme/team/api"], &args[1..], &["--json"]].concat();
        let assert = sreg(&server, &command).await.success();
        assert_eq!(stdout_json(&assert), body);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repository_without_its_state_points_to_the_reindex() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(error(
            503,
            "repository_unavailable",
            "Its state is missing.",
        ))
        .expect(1)
        .mount(&server)
        .await;

    sreg(&server, &["yank", "oci", "acme/api", "1.4.2"])
        .await
        .code(1)
        .stderr(predicate::str::contains(
            "hint: an administrator has to recover",
        ));
}
