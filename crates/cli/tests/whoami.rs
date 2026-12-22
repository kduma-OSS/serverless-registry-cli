//! `sreg whoami` and `sreg version` against a mock registry.

mod common;

use common::{error, json, sreg, stdout_json, TOKEN};
use predicates::prelude::*;
use serde_json::json;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer};

async fn whoami_server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/whoami"))
        .and(header("authorization", format!("Bearer {TOKEN}").as_str()))
        .and(header("x-client-version", env!("CARGO_PKG_VERSION")))
        .respond_with(json(
            200,
            json!({
                "project": "shop-frontend",
                "kind": "read",
                "grants": [
                    { "eco": "npm", "package": "@acme/sdk", "versions": "^2.0", "transitive": true },
                    { "eco": "composer", "package": "acme/*", "versions": "*", "transitive": false }
                ]
            }),
        ))
        .mount(&server)
        .await;
    server
}

#[tokio::test(flavor = "multi_thread")]
async fn whoami_prints_project_roles_and_grants() {
    let server = whoami_server().await;

    sreg(&server, &["whoami"])
        .await
        .success()
        .stdout(predicate::str::contains("Project: shop-frontend"))
        .stdout(predicate::str::contains("Roles:   read"))
        .stdout(predicate::str::contains(
            "npm       @acme/sdk  ^2.0      yes",
        ))
        .stdout(predicate::str::contains(
            "composer  acme/*     *         no",
        ))
        .stdout(predicate::str::contains("k7Qx2mN9").not());
}

#[tokio::test(flavor = "multi_thread")]
async fn whoami_json_is_the_only_stdout() {
    let server = whoami_server().await;

    let assert = sreg(&server, &["whoami", "--json"]).await.success();

    let body = stdout_json(&assert);
    assert_eq!(body["project"], "shop-frontend");
    assert_eq!(body["grants"][1]["package"], "acme/*");
    assert_eq!(body["grants"][1]["transitive"], false);
}

#[tokio::test(flavor = "multi_thread")]
async fn api_errors_exit_with_one_and_report_the_message() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/whoami"))
        .respond_with(error(401, "unauthorized", "invalid credential"))
        .mount(&server)
        .await;

    sreg(&server, &["whoami", "--json"])
        .await
        .code(1)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("invalid credential"));
}

#[tokio::test(flavor = "multi_thread")]
async fn client_too_old_exits_with_three_and_links_the_releases() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/whoami"))
        .respond_with(
            error(426, "client_too_old", "upgrade").insert_header("x-min-client-version", "9.1.0"),
        )
        .mount(&server)
        .await;

    sreg(&server, &["whoami"])
        .await
        .code(3)
        .stderr(predicate::str::contains("9.1.0"))
        .stderr(predicate::str::contains(
            "https://github.com/kduma-OSS/serverless-registry-cli/releases",
        ));
}

#[tokio::test(flavor = "multi_thread")]
async fn version_reports_the_registry_without_a_token() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/version"))
        .respond_with(json(
            200,
            json!({ "version": "0.4.0", "minClientVersion": "0.0.1", "schemaVersion": 1 }),
        ))
        .mount(&server)
        .await;

    let assert = sreg(&server, &["version", "--json"]).await.success();

    let body = stdout_json(&assert);
    assert_eq!(body["clientVersion"], env!("CARGO_PKG_VERSION"));
    assert_eq!(body["registry"]["version"], "0.4.0");
    assert_eq!(body["compatible"], true);
    let requests = server.received_requests().await.unwrap();
    assert!(requests[0].headers.get("authorization").is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn whoami_lists_the_grants_of_each_role_of_a_token() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/whoami"))
        .respond_with(json(
            200,
            json!({
                "project": "acme-sdk",
                "kind": "read",
                "grants": [
                    { "eco": "composer", "package": "acme/*", "versions": "*", "transitive": true }
                ],
                "roles": ["read", "publish"],
                "access": {
                    "read": [
                        { "eco": "composer", "package": "acme/*", "versions": "*", "transitive": true }
                    ],
                    "publish": [
                        { "eco": "composer", "package": "acme/acme-sdk", "versions": "*", "transitive": true }
                    ]
                }
            }),
        ))
        .mount(&server)
        .await;

    let assert = sreg(&server, &["whoami"]).await.success();
    assert
        .stdout(predicate::str::contains("Roles:   read, publish"))
        .stdout(predicate::str::contains("Read grants:"))
        .stdout(predicate::str::contains("composer  acme/*   *         yes"))
        .stdout(predicate::str::contains("Publish grants:"))
        // `transitive` means nothing for publishing, so the publish list has no column.
        .stdout(predicate::str::contains("composer  acme/acme-sdk  *\n"));

    let json_out = sreg(&server, &["whoami", "--json"]).await.success();
    let body = stdout_json(&json_out);
    assert_eq!(body["roles"], json!(["read", "publish"]));
    assert_eq!(body["access"]["publish"][0]["package"], "acme/acme-sdk");
}

#[tokio::test(flavor = "multi_thread")]
async fn whoami_shows_a_token_that_may_only_publish() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/whoami"))
        .respond_with(json(
            200,
            json!({
                "project": "acme-sdk",
                "kind": "publish",
                "grants": [{ "eco": "npm", "package": "@acme/sdk", "versions": "*", "transitive": true }],
                "roles": ["publish"],
                "access": {
                    "publish": [{ "eco": "npm", "package": "@acme/sdk", "versions": "*", "transitive": true }]
                }
            }),
        ))
        .mount(&server)
        .await;

    sreg(&server, &["whoami"])
        .await
        .success()
        .stdout(predicate::str::contains("Roles:   publish"))
        .stdout(predicate::str::contains("Grants:"))
        .stdout(predicate::str::contains("Read grants").not())
        .stdout(predicate::str::contains("TRANSITIVE").not());
}

#[tokio::test(flavor = "multi_thread")]
async fn whoami_for_admin_has_no_grants() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/whoami"))
        .respond_with(json(
            200,
            json!({
                "project": "root", "kind": "admin", "grants": [],
                "roles": ["admin"], "access": {}
            }),
        ))
        .mount(&server)
        .await;

    sreg(&server, &["whoami"])
        .await
        .success()
        .stdout(predicate::str::contains("Roles:   admin"))
        .stdout(predicate::str::contains(
            "none (admin credentials have no grants)",
        ));
}

#[tokio::test(flavor = "multi_thread")]
async fn whoami_for_an_admin_that_also_reads_shows_both_roles_and_its_grants() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/whoami"))
        .respond_with(json(
            200,
            json!({
                "project": "ops", "kind": "admin", "grants": [],
                "roles": ["read", "admin"],
                "access": { "read": [
                    { "eco": "npm", "package": "@acme/sdk", "versions": "*", "transitive": true }
                ] }
            }),
        ))
        .mount(&server)
        .await;

    sreg(&server, &["whoami"])
        .await
        .success()
        .stdout(predicate::str::contains("Roles:   read, admin"))
        .stdout(predicate::str::contains("@acme/sdk"))
        .stdout(predicate::str::contains("admin credentials have no grants").not());
}

#[tokio::test(flavor = "multi_thread")]
async fn whoami_of_a_yank_or_delete_login_lists_the_approved_operations() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/whoami"))
        .respond_with(json(
            200,
            json!({
                "project": "root", "kind": "admin", "grants": [], "roles": ["admin"],
                "access": {},
                "ops": [
                    { "op": "yank", "eco": "npm", "package": "@acme/sdk", "version": "2.3.1" },
                    { "op": "delete", "eco": "cargo", "package": "acme-core" }
                ]
            }),
        ))
        .mount(&server)
        .await;

    sreg(&server, &["whoami"])
        .await
        .success()
        .stdout(predicate::str::contains("Roles:   admin"))
        .stdout(predicate::str::contains("this token may do only these"))
        .stdout(predicate::str::contains("yank npm @acme/sdk 2.3.1"))
        .stdout(predicate::str::contains(
            "delete cargo acme-core (the whole package, every version)",
        ))
        .stdout(predicate::str::contains("admin credentials have no grants").not());

    let assert = sreg(&server, &["whoami", "--json"]).await.success();
    let body = stdout_json(&assert);
    assert_eq!(body["ops"][0]["op"], "yank");
    assert_eq!(body["ops"][1]["package"], "acme-core");
}

#[tokio::test(flavor = "multi_thread")]
async fn whoami_of_a_publish_login_lists_the_approved_versions() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/whoami"))
        .respond_with(json(
            200,
            json!({
                "project": "ci", "kind": "publish",
                "grants": [{ "eco": "composer", "package": "acme/*", "versions": "*" }],
                "roles": ["publish"],
                "access": { "publish": [{ "eco": "composer", "package": "acme/*", "versions": "*" }] },
                "scopes": [{ "eco": "composer", "package": "acme/sdk", "version": "1.4.0" }]
            }),
        ))
        .mount(&server)
        .await;

    sreg(&server, &["whoami"])
        .await
        .success()
        .stdout(predicate::str::contains(
            "this token may publish only these",
        ))
        .stdout(predicate::str::contains("composer acme/sdk 1.4.0"))
        .stdout(predicate::str::contains("acme/*"));

    let assert = sreg(&server, &["whoami", "--json"]).await.success();
    assert_eq!(stdout_json(&assert)["scopes"][0]["package"], "acme/sdk");
}

#[tokio::test(flavor = "multi_thread")]
async fn whoami_shows_what_belongs_to_an_ecosystem_this_version_does_not_know() {
    let server = MockServer::start().await;
    let grants = json!([
        { "eco": "npm", "package": "@acme/sdk", "versions": "^2.0", "transitive": true },
        { "eco": "oci", "package": "acme/*", "versions": "*", "transitive": false, "dependency": true }
    ]);
    let body = json!({
        "project": "ci", "kind": "read", "grants": grants,
        "roles": ["read", "publish"],
        "access": {
            "read": grants,
            "publish": [{ "eco": "oci", "package": "acme/app", "versions": "*", "transitive": true }]
        },
        "scopes": [
            { "eco": "oci", "package": "acme/app", "version": "1.4.0" },
            { "eco": "composer", "package": "acme/sdk", "version": "1.4.0" }
        ],
        "ops": [
            { "op": "yank", "eco": "oci", "package": "acme/app", "version": "1.4.0" },
            { "op": "unyank", "eco": "oci", "package": "acme/app", "version": "1.3.0" },
            { "op": "delete", "eco": "oci", "package": "acme/old" },
            { "op": "delete", "eco": "cargo", "package": "acme-core" }
        ]
    });
    Mock::given(method("GET"))
        .and(path("/api/v1/whoami"))
        .respond_with(json(200, body.clone()))
        .mount(&server)
        .await;

    sreg(&server, &["whoami"])
        .await
        .success()
        .stdout(predicate::str::contains("Roles:   read, publish"))
        .stdout(predicate::str::contains("npm  @acme/sdk  ^2.0      yes"))
        .stdout(predicate::str::contains("oci  acme/*     *         no"))
        .stdout(predicate::str::contains("oci  acme/app  *\n"))
        .stdout(predicate::str::contains("oci acme/app 1.4.0"))
        .stdout(predicate::str::contains("composer acme/sdk 1.4.0"))
        .stdout(predicate::str::contains("yank oci acme/app 1.4.0"))
        .stdout(predicate::str::contains("unyank oci acme/app 1.3.0"))
        .stdout(predicate::str::contains(
            "delete oci acme/old (the whole package, every version)",
        ))
        .stdout(predicate::str::contains(
            "delete cargo acme-core (the whole package, every version)",
        ));

    // `--json` gives back exactly what the registry sent.
    let assert = sreg(&server, &["whoami", "--json"]).await.success();
    assert_eq!(stdout_json(&assert), body);
}

#[tokio::test(flavor = "multi_thread")]
async fn whoami_prints_full_version_expressions() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/whoami"))
        .respond_with(json(
            200,
            json!({
                "project": "shop-frontend",
                "kind": "read",
                "grants": [
                    { "eco": "npm", "package": "@acme/sdk", "versions": "1.* || 2.0.0-beta.*", "transitive": false },
                    { "eco": "composer", "package": "acme/sdk", "versions": "1.2.* || 1.5.* @pre", "transitive": true }
                ]
            }),
        ))
        .mount(&server)
        .await;

    sreg(&server, &["whoami"])
        .await
        .success()
        .stdout(predicate::str::contains(
            "npm       @acme/sdk  1.* || 2.0.0-beta.*  no",
        ))
        .stdout(predicate::str::contains(
            "composer  acme/sdk   1.2.* || 1.5.* @pre  yes",
        ));
}

#[tokio::test(flavor = "multi_thread")]
async fn whoami_response_of_a_0_5_worker_without_new_fields_parses() {
    let server = whoami_server().await;
    sreg(&server, &["whoami", "--json"]).await.success();
}
