//! Tests of the registry API client against a local mock server.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use sreg_core::models::{
    AddSecretRequest, CreateCredentialRequest, Grant, Kind, SetTagRequest, UpdateCredentialRequest,
    UpdateSecretRequest,
};
use sreg_core::retry::RetryPolicy;
use sreg_core::{Client, Ecosystem, Error};
use url::Url;
use wiremock::matchers::{body_json, header, method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TOKEN: &str = "shop-frontend:k7Qx2mN9pLw4vR8sT1bYc3dF6hJ0aZ5e";

fn client(server: &MockServer, token: Option<&str>) -> Client {
    Client::new(
        Url::parse(&server.uri()).unwrap(),
        token.map(str::to_owned),
        "0.3.1",
    )
    .unwrap()
    .with_retry_policy(RetryPolicy {
        attempts: 3,
        base_delay: Duration::from_millis(1),
    })
}

fn ok(body: serde_json::Value) -> ResponseTemplate {
    ResponseTemplate::new(200)
        .insert_header("x-min-client-version", "0.1.0")
        .set_body_json(body)
}

fn error(status: u16, code: &str, message: &str) -> ResponseTemplate {
    ResponseTemplate::new(status)
        .insert_header("x-min-client-version", "0.2.0")
        .set_body_json(json!({ "error": code, "message": message }))
}

#[tokio::test]
async fn whoami_sends_identity_headers_and_parses_body() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/whoami"))
        .and(header("authorization", format!("Bearer {TOKEN}").as_str()))
        .and(header("x-client-version", "0.3.1"))
        .and(header("user-agent", "sreg/0.3.1"))
        .and(header("accept", "application/json"))
        .respond_with(ok(json!({
            "project": "shop-frontend",
            "kind": "read",
            "grants": [{ "eco": "npm", "package": "@acme/sdk", "versions": "^2.0" }]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server, Some(TOKEN));
    let whoami = client.whoami().await.unwrap();

    assert_eq!(whoami.project, "shop-frontend");
    assert_eq!(whoami.kind, Kind::Read);
    assert_eq!(whoami.grants[0].package, "@acme/sdk");
    assert_eq!(client.min_client_version().as_deref(), Some("0.1.0"));
}

#[tokio::test]
async fn requests_without_token_carry_no_authorization() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/version"))
        .respond_with(ok(
            json!({ "version": "0.4.0", "minClientVersion": "0.1.0", "schemaVersion": 1 }),
        ))
        .mount(&server)
        .await;

    let info = client(&server, None).version().await.unwrap();

    assert_eq!(info.version, "0.4.0");
    let requests = server.received_requests().await.unwrap();
    assert!(requests[0].headers.get("authorization").is_none());
    assert_eq!(requests[0].headers["x-client-version"], "0.3.1");
}

#[tokio::test]
async fn registry_url_path_prefix_is_kept() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/registry/api/v1/whoami"))
        .respond_with(ok(
            json!({ "project": "root", "kind": "admin", "grants": [] }),
        ))
        .expect(1)
        .mount(&server)
        .await;

    let url = Url::parse(&format!("{}/registry", server.uri())).unwrap();
    let client = Client::new(url, Some(TOKEN.into()), "0.3.1").unwrap();

    assert_eq!(client.whoami().await.unwrap().kind, Kind::Admin);
}

#[tokio::test]
async fn package_names_are_encoded_as_one_segment() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/packages/npm/@acme%2Fsdk/2.3.1/yank"))
        .respond_with(ok(json!({
            "eco": "npm", "name": "@acme/sdk", "version": "2.3.1",
            "published": "2026-10-28T10:12:00Z", "yanked": true,
            "files": [{ "name": "sdk-2.3.1.tgz", "size": 48213, "sha256": "9f2c", "role": "archive" }]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let response = client(&server, Some(TOKEN))
        .yank(Ecosystem::Npm, "@acme/sdk", "2.3.1")
        .await
        .unwrap();

    assert!(response.version.yanked);
    assert_eq!(response.name, "@acme/sdk");
}

#[tokio::test]
async fn error_envelope_maps_to_api_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v2/credentials"))
        .respond_with(error(403, "forbidden", "admin credential required"))
        .mount(&server)
        .await;

    let err = client(&server, Some(TOKEN))
        .credentials()
        .await
        .unwrap_err();

    match err {
        Error::Api {
            status,
            code,
            message,
        } => {
            assert_eq!(status, 403);
            assert_eq!(code, "forbidden");
            assert_eq!(message, "admin credential required");
        }
        other => panic!("unexpected error {other:?}"),
    }
}

#[tokio::test]
async fn non_json_error_body_still_maps_to_api_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/whoami"))
        .respond_with(ResponseTemplate::new(502).set_body_string("<html>bad gateway</html>"))
        .mount(&server)
        .await;

    let err = client(&server, Some(TOKEN)).whoami().await.unwrap_err();

    assert!(
        matches!(err, Error::Api { status: 502, ref code, .. } if code == "unknown"),
        "{err:?}"
    );
}

#[tokio::test]
async fn upgrade_required_maps_to_client_too_old() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/whoami"))
        .respond_with(error(426, "client_too_old", "upgrade sreg"))
        .mount(&server)
        .await;

    let err = client(&server, Some(TOKEN)).whoami().await.unwrap_err();

    assert!(
        matches!(err, Error::ClientTooOld { ref min, .. } if min == "0.2.0"),
        "{err:?}"
    );
}

#[tokio::test]
async fn version_exists_conflict_maps_to_its_own_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/publish/commit"))
        .and(body_json(
            json!({ "uploadId": "01JBX9T6Q4ZK3M8N2P5R7S9V0W" }),
        ))
        .respond_with(error(409, "version_exists", "already published"))
        .mount(&server)
        .await;

    let err = client(&server, Some(TOKEN))
        .publish_commit("01JBX9T6Q4ZK3M8N2P5R7S9V0W")
        .await
        .unwrap_err();

    assert!(matches!(err, Error::VersionExists), "{err:?}");
}

#[tokio::test]
async fn file_exists_conflict_maps_to_its_own_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/publish/init"))
        .respond_with(error(409, "file_exists", "cli-linux.tar.gz already exists"))
        .mount(&server)
        .await;

    let request: sreg_core::models::PublishInitRequest = serde_json::from_value(json!({
        "eco": "generic", "name": "cli", "version": "1.0.0", "files": [], "manifest": {}
    }))
    .unwrap();
    let err = client(&server, Some(TOKEN))
        .publish_init(&request)
        .await
        .unwrap_err();

    assert!(
        matches!(err, Error::FileExists { ref message } if message.contains("cli-linux")),
        "{err:?}"
    );
}

#[tokio::test]
async fn other_conflicts_stay_api_errors() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/publish/commit"))
        .respond_with(error(409, "upload_mismatch", "size differs"))
        .mount(&server)
        .await;

    let err = client(&server, Some(TOKEN))
        .publish_commit("01JBX9T6Q4ZK3M8N2P5R7S9V0W")
        .await
        .unwrap_err();

    assert!(
        matches!(err, Error::Api { status: 409, ref code, .. } if code == "upload_mismatch"),
        "{err:?}"
    );
}

#[tokio::test]
async fn get_requests_are_retried_on_server_errors() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/whoami"))
        .respond_with(error(503, "internal_error", "try again"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/whoami"))
        .respond_with(ok(
            json!({ "project": "root", "kind": "admin", "grants": [] }),
        ))
        .mount(&server)
        .await;

    let whoami = client(&server, Some(TOKEN)).whoami().await.unwrap();

    assert_eq!(whoami.project, "root");
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn get_requests_honour_retry_after_on_rate_limit() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/whoami"))
        .respond_with(error(429, "rate_limited", "slow down").insert_header("retry-after", "0"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/whoami"))
        .respond_with(ok(
            json!({ "project": "root", "kind": "admin", "grants": [] }),
        ))
        .mount(&server)
        .await;

    assert!(client(&server, Some(TOKEN)).whoami().await.is_ok());
}

#[tokio::test]
async fn non_idempotent_requests_are_not_retried() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v2/credentials"))
        .respond_with(error(500, "internal_error", "boom"))
        .expect(1)
        .mount(&server)
        .await;

    let request = CreateCredentialRequest::single(
        "shop-frontend",
        Kind::Read,
        vec![Grant::parse_shorthand("composer:acme/*").unwrap()],
    );
    let err = client(&server, Some(TOKEN))
        .create_credential(&request)
        .await
        .unwrap_err();

    assert!(matches!(err, Error::Api { status: 500, .. }));
}

#[tokio::test]
async fn credential_endpoints_use_documented_paths_and_bodies() {
    let server = MockServer::start().await;
    let credential = json!({
        "project": "shop-frontend",
        "kind": "read",
        "auth": [{ "id": "3f9a1c0b7d2e", "type": "key", "created": "2026-10-28T09:00:00Z", "expires": null }],
        "grants": []
    });
    Mock::given(method("GET"))
        .and(path("/api/v2/credentials/shop-frontend"))
        .respond_with(ok(credential.clone()))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/api/v2/credentials/shop-frontend"))
        .and(body_json(json!({ "grants": [] })))
        .respond_with(ok(credential))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v1/credentials/shop-frontend/secrets"))
        .and(body_json(json!({ "type": "key" })))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "secret": { "id": "7c21de4490ab", "type": "key", "created": "2026-10-28T09:10:00Z", "expires": null },
            "token": "shop-frontend:Q2w9Er7Ty5Ui3Op1As8Df6Gh4Jk2Lz0X"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path(
            "/api/v1/credentials/shop-frontend/secrets/3f9a1c0b7d2e",
        ))
        .and(body_json(json!({ "description": "CI of the shop" })))
        .respond_with(ok(json!({
            "secret": { "id": "3f9a1c0b7d2e", "type": "key", "created": "2026-10-28T09:00:00Z",
                        "expires": null, "description": "CI of the shop" }
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path(
            "/api/v1/credentials/shop-frontend/secrets/3f9a1c0b7d2e",
        ))
        .and(body_json(
            json!({ "description": null, "scope": ["read", "publish"] }),
        ))
        .respond_with(ok(json!({
            "secret": { "id": "3f9a1c0b7d2e", "type": "key", "created": "2026-10-28T09:00:00Z",
                        "expires": null, "scope": ["read", "publish"] }
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path(
            "/api/v1/credentials/shop-frontend/secrets/3f9a1c0b7d2e",
        ))
        .and(body_json(json!({ "expires": "2026-11-11T00:00:00Z" })))
        .respond_with(ok(json!({
            "secret": { "id": "3f9a1c0b7d2e", "type": "key", "created": "2026-10-28T09:00:00Z",
                        "expires": "2026-11-11T00:00:00Z" }
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/api/v2/credentials/shop-frontend"))
        .respond_with(ok(json!({ "project": "shop-frontend", "deleted": true })))
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server, Some(TOKEN));
    assert_eq!(
        client.credential("shop-frontend").await.unwrap().auth.len(),
        1
    );
    assert!(client
        .update_grants("shop-frontend", &[])
        .await
        .unwrap()
        .grants
        .is_empty());
    let added = client
        .add_secret("shop-frontend", &AddSecretRequest::key(None))
        .await
        .unwrap();
    assert!(added.token.is_some());
    let described = client
        .describe_secret(
            "shop-frontend",
            "3f9a1c0b7d2e",
            Some("CI of the shop".into()),
        )
        .await
        .unwrap();
    assert_eq!(
        described.secret.description.as_deref(),
        Some("CI of the shop")
    );
    let rescoped = client
        .update_secret(
            "shop-frontend",
            "3f9a1c0b7d2e",
            &UpdateSecretRequest {
                description: Some(None),
                scope: Some(vec![Kind::Read, Kind::Publish]),
            },
        )
        .await
        .unwrap();
    assert_eq!(rescoped.secret.scope, [Kind::Read, Kind::Publish]);
    let expired = client
        .expire_secret(
            "shop-frontend",
            "3f9a1c0b7d2e",
            Some("2026-11-11T00:00:00Z".into()),
        )
        .await
        .unwrap();
    assert_eq!(
        expired.secret.expires.as_deref(),
        Some("2026-11-11T00:00:00Z")
    );
    assert!(
        client
            .delete_credential("shop-frontend")
            .await
            .unwrap()
            .deleted
    );
}

#[tokio::test]
async fn package_endpoints_use_documented_paths() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/packages"))
        .respond_with(ok(json!({ "packages": [] })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/packages/composer/acme%2Fsdk"))
        .respond_with(ok(
            json!({ "eco": "composer", "name": "acme/sdk", "versions": [] }),
        ))
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/api/v1/packages/composer/acme%2Fsdk/1.2.0"))
        .respond_with(ok(
            json!({ "eco": "composer", "name": "acme/sdk", "version": "1.2.0", "deleted": true }),
        ))
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/api/v1/packages/composer/acme%2Fsdk"))
        .respond_with(ok(
            json!({ "eco": "composer", "name": "acme/sdk", "deletedVersions": ["1.1.0"] }),
        ))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v1/packages/cargo/acme-core/reindex"))
        .respond_with(ok(
            json!({ "eco": "cargo", "name": "acme-core", "manifests": 2 }),
        ))
        .mount(&server)
        .await;

    let client = client(&server, Some(TOKEN));
    assert!(client.packages().await.unwrap().packages.is_empty());
    assert_eq!(
        client
            .package(Ecosystem::Composer, "acme/sdk")
            .await
            .unwrap()
            .name,
        "acme/sdk"
    );
    assert!(
        client
            .delete_version(Ecosystem::Composer, "acme/sdk", "1.2.0")
            .await
            .unwrap()
            .deleted
    );
    assert_eq!(
        client
            .delete_package(Ecosystem::Composer, "acme/sdk")
            .await
            .unwrap()
            .deleted_versions,
        ["1.1.0"]
    );
    assert_eq!(
        client
            .reindex(Ecosystem::Cargo, "acme-core")
            .await
            .unwrap()
            .manifests,
        2
    );
}

#[test]
fn rejects_non_http_registry_urls() {
    let err = Client::new(Url::parse("ftp://example.com").unwrap(), None, "0.3.1").unwrap_err();
    assert!(matches!(err, Error::InvalidInput(_)));
}

#[test]
fn debug_output_hides_the_token() {
    let client = Client::new(
        Url::parse("https://packages.example.com").unwrap(),
        Some(TOKEN.into()),
        "0.3.1",
    )
    .unwrap();
    assert!(!format!("{client:?}").contains("k7Qx2mN9"));
}

#[tokio::test]
async fn lists_keep_items_of_an_ecosystem_this_build_does_not_know() {
    let server = MockServer::start().await;
    let packages = json!({ "packages": [
        { "eco": "composer", "name": "acme/sdk", "versions": [] },
        { "eco": "deb", "name": "acme/app", "versions": [] }
    ] });
    let grants = json!([
        { "eco": "npm", "package": "@acme/*", "versions": "*", "transitive": true },
        { "eco": "deb", "package": "acme/*", "versions": "*", "transitive": true }
    ]);
    let credential = json!({
        "project": "ci", "kind": "read", "roles": ["read", "publish"], "auth": [],
        "grants": grants, "read_grants": grants, "publish_grants": grants,
        "migrationIssues": [{
            "id": "read-1", "role": "read", "status": "narrowed",
            "original": grants[1], "result": grants[1], "reason": "narrower"
        }]
    });
    let unyanked = json!({
        "eco": "deb", "name": "@acme/sdk", "version": "1.0.0",
        "published": "2026-10-28T10:12:00Z", "yanked": false, "files": []
    });
    let whoami = json!({
        "project": "ci", "kind": "read", "grants": grants,
        "roles": ["read", "publish"],
        "access": { "read": grants, "publish": grants },
        "scopes": [{ "eco": "deb", "package": "acme/app", "version": "1.0.0" }],
        "ops": [{ "op": "delete", "eco": "deb", "package": "acme/app" }]
    });
    for (route, body) in [
        ("/api/v1/packages", packages.clone()),
        (
            "/api/v2/credentials",
            json!({ "credentials": [credential.clone()] }),
        ),
        ("/api/v2/credentials/ci", credential.clone()),
        ("/api/v1/whoami", whoami.clone()),
    ] {
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(ok(body))
            .mount(&server)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/api/v2/credentials"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "credential": credential,
            "token": "ci:Q2w9Er7Ty5Ui3Op1As8Df6Gh4Jk2Lz0X"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v1/packages/npm/@acme%2Fsdk/1.0.0/unyank"))
        .respond_with(ok(unyanked.clone()))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/api/v2/credentials/ci"))
        .and(body_json(json!({ "read_grants": grants })))
        .respond_with(ok(credential.clone()))
        .expect(1)
        .mount(&server)
        .await;
    // Writing the grants back sends the unknown ecosystem as it was read.
    Mock::given(method("PATCH"))
        .and(path("/api/v2/credentials/ci"))
        .and(body_json(json!({ "grants": grants })))
        .respond_with(ok(credential.clone()))
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server, Some(TOKEN));

    let list = client.packages().await.unwrap();
    assert_eq!(list.packages[0].eco, Ecosystem::Composer);
    assert_eq!(list.packages[1].eco.as_str(), "deb");
    assert_eq!(serde_json::to_value(&list).unwrap(), packages);

    let list = client.credentials().await.unwrap();
    assert_eq!(list.credentials[0].publish_grants[1].eco.as_str(), "deb");
    let one = client.credential("ci").await.unwrap();
    assert_eq!(serde_json::to_value(&one).unwrap(), credential);
    let updated = client.update_grants("ci", &one.grants).await.unwrap();
    assert_eq!(updated.grants[1].to_string(), "deb:acme/*:*:true");
    let update = UpdateCredentialRequest {
        read_grants: Some(one.read_grants.clone()),
        ..Default::default()
    };
    let updated = client.update_credential("ci", &update).await.unwrap();
    assert_eq!(updated, one);
    let create = CreateCredentialRequest::single("ci", Kind::Read, vec![]);
    let created = client.create_credential(&create).await.unwrap();
    assert_eq!(created.credential, one);

    let answer = client
        .unyank(Ecosystem::Npm, "@acme/sdk", "1.0.0")
        .await
        .unwrap();
    assert_eq!(serde_json::to_value(&answer).unwrap(), unyanked);

    let me = client.whoami().await.unwrap();
    assert_eq!(me.grants[0].eco, Ecosystem::Npm);
    assert_eq!(me.scopes[0].eco.as_str(), "deb");
    assert_eq!(serde_json::to_value(&me).unwrap(), whoami);
    assert!(matches!(
        me.ops[0].eco.supported(),
        Err(Error::UnsupportedEcosystem { eco }) if eco == "deb"
    ));
}

fn credential_json(extra: serde_json::Value) -> serde_json::Value {
    let mut value = json!({
        "project": "shop-frontend",
        "kind": "read",
        "roles": ["read"],
        "auth": [],
        "grants": [],
        "read_grants": []
    });
    if let (Some(base), Some(extra)) = (value.as_object_mut(), extra.as_object()) {
        base.extend(extra.clone());
    }
    value
}

#[tokio::test]
async fn every_switched_method_uses_api_v2() {
    let server = MockServer::start().await;
    let credential = credential_json(json!({}));
    for (verb, p, body) in [
        (
            "GET",
            "/api/v2/credentials",
            json!({ "credentials": [credential.clone()] }),
        ),
        (
            "GET",
            "/api/v2/credentials/shop-frontend",
            credential.clone(),
        ),
        (
            "PATCH",
            "/api/v2/credentials/shop-frontend",
            credential.clone(),
        ),
        (
            "DELETE",
            "/api/v2/credentials/shop-frontend",
            json!({ "project": "shop-frontend", "deleted": true }),
        ),
    ] {
        Mock::given(method(verb))
            .and(path(p))
            .respond_with(ok(body))
            .expect(if verb == "PATCH" { 2 } else { 1 })
            .mount(&server)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/api/v2/credentials"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "credential": credential,
            "token": "shop-frontend:Q2w9Er7Ty5Ui3Op1As8Df6Gh4Jk2Lz0X"
        })))
        .expect(1)
        .mount(&server)
        .await;
    // Nothing of the moved operations may be requested under v1.
    Mock::given(path("/api/v1/credentials"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    Mock::given(path("/api/v1/credentials/shop-frontend"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;

    let client = client(&server, Some(TOKEN));
    client.credentials().await.unwrap();
    client.credential("shop-frontend").await.unwrap();
    client.update_grants("shop-frontend", &[]).await.unwrap();
    client
        .update_credential("shop-frontend", &UpdateCredentialRequest::default())
        .await
        .unwrap();
    client.delete_credential("shop-frontend").await.unwrap();
    client
        .create_credential(&CreateCredentialRequest::single(
            "shop-frontend",
            Kind::Read,
            vec![],
        ))
        .await
        .unwrap();
}

#[tokio::test]
async fn secrets_whoami_and_version_stay_on_v1() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/whoami"))
        .respond_with(ok(json!({ "project": "p", "kind": "read", "grants": [] })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/version"))
        .respond_with(ok(json!({
            "version": "0.6.0", "minClientVersion": "0.1.0", "schemaVersion": 5,
            "apiVersions": ["v1", "v2"]
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v1/credentials/p/secrets"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "secret": { "id": "7c21de4490ab", "type": "key", "created": "2026-10-28T09:10:00Z", "expires": null },
            "token": "p:Q2w9Er7Ty5Ui3Op1As8Df6Gh4Jk2Lz0X"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path_regex("^/api/v2/"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;

    let client = client(&server, Some(TOKEN));
    client.whoami().await.unwrap();
    let info = client.version().await.unwrap();
    assert_eq!(
        info.api_versions.as_deref(),
        Some(&["v1".to_owned(), "v2".to_owned()][..])
    );
    client
        .add_secret("p", &AddSecretRequest::key(None))
        .await
        .unwrap();
}

#[tokio::test]
async fn old_worker_is_detected_after_a_v2_404_without_touching_v1_credentials() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v2/credentials/shop-frontend"))
        .respond_with(error(404, "not_found", "no such route"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/version"))
        .respond_with(ok(
            json!({ "version": "0.5.2", "minClientVersion": "0.1.0", "schemaVersion": 4 }),
        ))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path_regex("^/api/v1/credentials"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;

    let err = client(&server, Some(TOKEN))
        .credential("shop-frontend")
        .await
        .unwrap_err();

    assert!(matches!(&err, Error::WorkerTooOld { version } if version == "0.5.2"));
    let text = err.to_string();
    assert!(text.contains("Worker 0.5.2 is too old"), "{text}");
    assert!(text.contains("Worker 0.6.0 or newer (/api/v2)"), "{text}");
}

#[tokio::test]
async fn version_without_v2_in_api_versions_also_means_old_worker() {
    let server = MockServer::start().await;
    Mock::given(method("DELETE"))
        .and(path("/api/v2/credentials/x"))
        .respond_with(error(404, "not_found", "no such route"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/version"))
        .respond_with(ok(json!({
            "version": "0.5.9", "minClientVersion": "0.1.0", "schemaVersion": 4,
            "apiVersions": ["v1"]
        })))
        .mount(&server)
        .await;

    let err = client(&server, Some(TOKEN))
        .delete_credential("x")
        .await
        .unwrap_err();
    assert!(matches!(err, Error::WorkerTooOld { .. }));
}

#[tokio::test]
async fn plain_html_404_on_v2_path_of_an_old_worker_means_old_worker() {
    let server = MockServer::start().await;
    Mock::given(path_regex("^/api/v2/credentials"))
        .respond_with(ResponseTemplate::new(404).set_body_string("<html>not found</html>"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/version"))
        .respond_with(ok(
            json!({ "version": "0.5.2", "minClientVersion": "0.1.0", "schemaVersion": 4 }),
        ))
        .expect(1)
        .mount(&server)
        .await;

    let err = client(&server, Some(TOKEN))
        .credential("x")
        .await
        .unwrap_err();
    assert!(matches!(&err, Error::WorkerTooOld { version } if version == "0.5.2"));
}

#[tokio::test]
async fn genuine_404_on_a_v2_capable_worker_stays_not_found() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v2/credentials/ghost"))
        .respond_with(error(404, "not_found", "credential not found"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/version"))
        .respond_with(ok(json!({
            "version": "0.6.0", "minClientVersion": "0.1.0", "schemaVersion": 5,
            "apiVersions": ["v1", "v2"]
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path_regex("^/api/v1/credentials"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;

    let err = client(&server, Some(TOKEN))
        .credential("ghost")
        .await
        .unwrap_err();
    match err {
        Error::Api {
            status: 404,
            code,
            message,
        } => {
            assert_eq!(code, "not_found");
            assert_eq!(message, "credential not found");
        }
        other => panic!("unexpected error {other:?}"),
    }
}

#[tokio::test]
async fn other_v2_errors_do_not_probe_the_version() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v2/credentials"))
        .respond_with(error(403, "forbidden", "admin credential required"))
        .mount(&server)
        .await;
    Mock::given(path("/api/v1/version"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;

    let err = client(&server, Some(TOKEN))
        .credentials()
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Api { status: 403, .. }));
}

#[tokio::test]
async fn migration_issues_round_trip() {
    let server = MockServer::start().await;
    let narrowed_original =
        json!({ "eco": "npm", "package": "@acme/sdk", "versions": "^2.0", "transitive": true });
    let narrowed_result = json!({ "eco": "npm", "package": "@acme/sdk", "versions": ">=2.0.0 <3.0.0", "transitive": true });
    let unsupported_original = json!({ "eco": "composer", "package": "acme/*", "versions": "~2.1 || dev-main", "transitive": true });
    let body = credential_json(json!({
        "read_grants": [narrowed_result],
        "migrationIssues": [
            {
                "id": "read-0", "role": "read", "status": "narrowed",
                "original": narrowed_original, "result": narrowed_result,
                "reason": "pre-releases are not matched"
            },
            {
                "id": "read-1", "role": "read", "status": "unsupported",
                "original": unsupported_original, "result": null,
                "reason": "branch constraints are not supported"
            }
        ]
    }));
    Mock::given(method("GET"))
        .and(path("/api/v2/credentials/shop-frontend"))
        .respond_with(ok(body.clone()))
        .mount(&server)
        .await;

    let credential = client(&server, Some(TOKEN))
        .credential("shop-frontend")
        .await
        .unwrap();

    assert_eq!(credential.migration_issues.len(), 2);
    let narrowed = &credential.migration_issues[0];
    assert_eq!(narrowed.id, "read-0");
    assert_eq!(narrowed.role, "read");
    assert_eq!(narrowed.status, "narrowed");
    assert_eq!(narrowed.original.versions, "^2.0");
    assert_eq!(
        narrowed.result.as_ref().map(|g| g.versions.as_str()),
        Some(">=2.0.0 <3.0.0")
    );
    let unsupported = &credential.migration_issues[1];
    assert_eq!(unsupported.status, "unsupported");
    assert!(unsupported.result.is_none());
    assert_eq!(unsupported.reason, "branch constraints are not supported");

    let again = serde_json::to_value(&credential).unwrap();
    assert_eq!(again["migrationIssues"], body["migrationIssues"]);
}

#[tokio::test]
async fn resolve_migration_issues_is_sent_on_writes_only_when_set() {
    let server = MockServer::start().await;
    Mock::given(method("PATCH"))
        .and(path("/api/v2/credentials/shop-frontend"))
        .and(body_json(json!({
            "read_grants": [{ "eco": "npm", "package": "@acme/sdk", "versions": "1.* || 2.0.0-beta.*" }],
            "resolveMigrationIssues": ["read-0", "read-1"]
        })))
        .respond_with(ok(credential_json(json!({ "migrationIssues": [] }))))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/api/v2/credentials/shop-frontend"))
        .and(body_json(json!({ "roles": ["read"] })))
        .respond_with(ok(credential_json(json!({}))))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v2/credentials"))
        .and(body_json(json!({
            "project": "shop-frontend",
            "kind": "read",
            "grants": [{ "eco": "npm", "package": "*", "versions": "*" }],
            "resolveMigrationIssues": ["read-2"]
        })))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "credential": credential_json(json!({})),
            "token": "shop-frontend:Q2w9Er7Ty5Ui3Op1As8Df6Gh4Jk2Lz0X"
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server, Some(TOKEN));
    let mut update = UpdateCredentialRequest {
        read_grants: Some(vec![Grant::parse_shorthand(
            "npm:@acme/sdk:1.* || 2.0.0-beta.*",
        )
        .unwrap()]),
        resolve_migration_issues: Some(vec!["read-0".into(), "read-1".into()]),
        ..Default::default()
    };
    client
        .update_credential("shop-frontend", &update)
        .await
        .unwrap();
    update = UpdateCredentialRequest {
        roles: Some(vec![Kind::Read]),
        ..Default::default()
    };
    client
        .update_credential("shop-frontend", &update)
        .await
        .unwrap();

    let mut create = CreateCredentialRequest::single(
        "shop-frontend",
        Kind::Read,
        vec![Grant::parse_shorthand("npm:*").unwrap()],
    );
    create.resolve_migration_issues = Some(vec!["read-2".into()]);
    client.create_credential(&create).await.unwrap();
}

#[tokio::test]
async fn gone_maps_to_its_own_error_with_the_replacement() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/whoami"))
        .respond_with(
            ResponseTemplate::new(410).set_body_json(json!({
                "error": "gone",
                "message": "`GET /api/v1/credentials/x` moved to `/api/v2/credentials/x` in Worker 0.6.0.",
                "details": { "replacement": "/api/v2/credentials/x" }
            })),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/version"))
        .respond_with(
            ResponseTemplate::new(410)
                .set_body_json(json!({ "error": "gone", "message": "moved" })),
        )
        .mount(&server)
        .await;

    let client = client(&server, Some(TOKEN));
    match client.whoami().await.unwrap_err() {
        Error::Gone {
            message,
            replacement,
        } => {
            assert!(message.contains("moved to"));
            assert_eq!(replacement.as_deref(), Some("/api/v2/credentials/x"));
        }
        other => panic!("unexpected error {other:?}"),
    }
    assert!(matches!(
        client.version().await.unwrap_err(),
        Error::Gone {
            replacement: None,
            ..
        }
    ));
}

#[tokio::test]
async fn a_0_5_credential_without_migration_issues_still_parses() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v2/credentials/shop-frontend"))
        .respond_with(ok(json!({
            "project": "shop-frontend", "kind": "read", "auth": [],
            "grants": [{ "eco": "npm", "package": "*", "versions": "^2.0" }]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/version"))
        .respond_with(ok(
            json!({ "version": "0.5.0", "minClientVersion": "0.1.0", "schemaVersion": 4 }),
        ))
        .mount(&server)
        .await;

    let client = client(&server, Some(TOKEN));
    let credential = client.credential("shop-frontend").await.unwrap();
    assert!(credential.migration_issues.is_empty());
    assert!(serde_json::to_value(&credential)
        .unwrap()
        .get("migrationIssues")
        .is_none());
    assert!(client.version().await.unwrap().api_versions.is_none());
}

const DIGEST: &str = "sha256:05b3abf2579a5eb66403cd78be557fd860633a1fe2103c7642030defe32c657f";

fn busy() -> ResponseTemplate {
    error(429, "rate_limited", "busy").insert_header("retry-after", "0")
}

#[tokio::test]
async fn a_change_is_repeated_while_the_registry_is_busy() {
    let server = MockServer::start().await;
    let tag_path = "/api/v1/packages/oci/acme%2Fapi/tags/stable";
    let request = json!({ "version": "1.4.2", "digest": DIGEST });
    let answer = json!({
        "eco": "oci", "name": "acme/api", "tag": "stable", "version": "1.4.2", "digest": DIGEST
    });
    Mock::given(path(tag_path))
        .respond_with(busy())
        .up_to_n_times(2)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path(tag_path))
        .and(body_json(request))
        .respond_with(ok(answer.clone()))
        .mount(&server)
        .await;

    let request = SetTagRequest {
        version: "1.4.2".into(),
        digest: DIGEST.into(),
    };
    let response = client(&server, Some(TOKEN))
        .set_tag("acme/api", "stable", &request)
        .await
        .unwrap();

    assert_eq!(serde_json::to_value(&response).unwrap(), answer);
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests.iter().all(|r| r.body == requests[0].body));
}

#[tokio::test]
async fn a_busy_registry_is_given_up_after_a_bounded_number_of_attempts() {
    let server = MockServer::start().await;
    Mock::given(method("DELETE"))
        .respond_with(busy())
        .expect(6)
        .mount(&server)
        .await;

    let err = client(&server, Some(TOKEN))
        .delete_package(Ecosystem::Oci, "acme/api")
        .await
        .unwrap_err();

    assert!(matches!(err, Error::Api { status: 429, .. }), "{err:?}");
}

#[tokio::test]
async fn an_unavailable_repository_is_not_retried() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(error(503, "repository_unavailable", "lost"))
        .expect(1)
        .mount(&server)
        .await;

    let result = client(&server, Some(TOKEN))
        .package(Ecosystem::Oci, "acme/api")
        .await;

    assert!(result.is_err());
}

#[tokio::test]
async fn a_reindex_follows_the_cursor_and_collects_the_damaged_versions() {
    let server = MockServer::start().await;
    let route = "/api/v1/packages/oci/acme%2Fapi/reindex";
    Mock::given(method("POST"))
        .and(path(route))
        .and(body_json(json!({ "cursor": "next" })))
        .respond_with(ok(json!({
            "eco": "oci", "name": "acme/api", "manifests": 60, "damaged": ["1.1.0"], "cursor": null
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(route))
        .respond_with(ok(json!({
            "eco": "oci", "name": "acme/api", "manifests": 40, "damaged": ["1.0.0"],
            "cursor": "next"
        })))
        .expect(1)
        .mount(&server)
        .await;

    let response = client(&server, Some(TOKEN))
        .reindex(Ecosystem::Oci, "acme/api")
        .await
        .unwrap();

    assert_eq!(response.manifests, 60);
    assert_eq!(response.damaged.unwrap(), ["1.0.0", "1.1.0"]);
    assert_eq!(response.cursor, None);
}

#[tokio::test]
async fn an_operation_that_needs_a_newer_client_keeps_the_message_of_the_registry() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(426)
                .insert_header("x-min-client-version", "0.1.0")
                .set_body_json(json!({
                    "error": "client_too_old", "message": "oci needs sreg 0.7.0 or newer."
                })),
        )
        .mount(&server)
        .await;

    let err = client(&server, Some(TOKEN))
        .yank(Ecosystem::Oci, "acme/api", "1.0.0")
        .await
        .unwrap_err();

    assert!(matches!(
        &err,
        Error::ClientTooOld {
            message: Some(_),
            ..
        }
    ));
    assert!(err.to_string().contains("0.7.0"), "{err}");
}

/// Answers `commit` with `201` for `token` and with `401` for any other.
async fn commits_with(token: &str) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/packages"))
        .respond_with(ok(json!({ "packages": [] })))
        .mount(&server)
        .await;
    Mock::given(path("/api/v1/publish/commit"))
        .and(header("authorization", format!("Bearer {token}").as_str()))
        .respond_with(ok(json!({
            "eco": "oci", "name": "acme/api", "version": "1.4.2",
            "url": "https://packages.example.com/v2/acme/api/manifests/sha256:ab", "files": []
        })))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(path("/api/v1/publish/commit"))
        .respond_with(error(401, "unauthorized", "The token has expired."))
        .mount(&server)
        .await;
    server
}

fn renewing(
    client: Client,
    answer: Result<&'static str, &'static str>,
) -> (Client, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let client = client.with_renewal(move || {
        counter.fetch_add(1, Ordering::SeqCst);
        async move { answer.map(str::to_owned).map_err(str::to_owned) }
    });
    (client, calls)
}

#[tokio::test]
async fn an_expired_token_is_renewed_and_the_request_repeated() {
    let server = commits_with("shop:new").await;
    let (client, renewals) = renewing(client(&server, Some("shop:old")), Ok("shop:new"));
    client.packages().await.unwrap();

    client.publish_commit("upload-1").await.unwrap();
    client.publish_commit("upload-2").await.unwrap();

    assert_eq!(renewals.load(Ordering::SeqCst), 1);
    assert_eq!(client.token().as_deref(), Some("shop:new"));
    assert_eq!(server.received_requests().await.unwrap().len(), 4);
}

#[tokio::test]
async fn a_token_the_registry_never_accepted_is_not_renewed() {
    let server = commits_with("shop:new").await;
    let (client, renewals) = renewing(client(&server, Some("shop:old")), Ok("shop:new"));

    let err = client.publish_commit("upload-1").await.unwrap_err();

    assert!(matches!(err, Error::Api { status: 401, .. }), "{err:?}");
    assert_eq!(renewals.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_renewal_is_tried_once_when_it_does_not_help() {
    let server = commits_with("shop:new").await;
    for (answer, refused) in [(Ok("shop:bad"), false), (Err("refused by the user"), true)] {
        let (client, renewals) = renewing(client(&server, Some("shop:old")), answer);
        client.packages().await.unwrap();

        let first = client.publish_commit("upload-1").await.unwrap_err();
        let second = client.publish_commit("upload-1").await.unwrap_err();

        match first {
            Error::RenewalFailed { message } if refused => {
                assert_eq!(message, "refused by the user")
            }
            Error::Api { status: 401, .. } if !refused => {}
            other => panic!("{other:?}"),
        }
        assert!(matches!(second, Error::Api { status: 401, .. }));
        assert_eq!(renewals.load(Ordering::SeqCst), 1);
    }
}
