//! `sreg oci publish` against a mock registry and storage.

#![cfg(feature = "oci")]

mod common;
#[path = "../../eco-oci/tests/common/mod.rs"]
mod layouts;
mod oci_registry;

use std::path::PathBuf;

use common::{error, init_body, json, sreg, stdout_json};
use layouts::{hex, image_manifest, TestLayout, LAYER, OCI_INDEX, OCI_MANIFEST};
use oci_registry::{calls, commit_body, on_init, registry, uploaded, COMMIT, INIT};
use predicates::prelude::*;
use serde_json::{json, Value};
use tempfile::TempDir;
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn blob_of(descriptor: &Value) -> String {
    format!("sha256-{}", hex(descriptor))
}

/// A single-platform image as a tar, with its root descriptor.
fn single_arch() -> (TempDir, PathBuf, Value) {
    let (layout, root) = TestLayout::single_arch();
    let dir = tempfile::tempdir().unwrap();
    let tar = layout.write_tar(dir.path());
    (dir, tar, root)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_multi_platform_image_uploads_only_what_the_registry_lacks() {
    let mut layout = TestLayout::new();
    let root = layout.multi_arch();
    layout.list(&root, None);
    let dir = tempfile::tempdir().unwrap();
    layout.write_dir(dir.path());
    let base = blob_of(&layout.blob(LAYER, &layouts::layer("base")));
    let server = registry(std::slice::from_ref(&base)).await;

    let source = dir.path().to_str().unwrap();
    let args = [
        "oci",
        "publish",
        source,
        "acme/api:1.4.2",
        "--tag",
        "stable",
    ];
    sreg(&server, &args)
        .await
        .success()
        .stdout(predicate::str::contains("Published oci acme/api 1.4.2"))
        .stdout(predicate::str::contains("sha256-cd").not())
        .stderr(predicate::str::contains("Uploading 7 file(s)"))
        .stderr(predicate::str::contains("already has 1"))
        .stderr(predicate::str::contains("[7/7]"))
        .stderr(predicate::str::contains("secret-signature").not());

    let requests = server.received_requests().await.unwrap();
    let body = init_body(&requests);
    assert_eq!(body["eco"], "oci");
    assert_eq!(body["name"], "acme/api");
    assert_eq!(body["version"], "1.4.2");
    assert_eq!(body["files"].as_array().unwrap().len(), 8);
    assert_eq!(body["manifest"]["root"], root["digest"]);
    assert_eq!(body["manifest"]["tags"], json!(["stable"]));
    let manifests = body["manifest"]["manifests"].as_array().unwrap();
    let types: Vec<_> = manifests.iter().map(|m| m["mediaType"].clone()).collect();
    assert_eq!(types, [OCI_INDEX, OCI_MANIFEST, OCI_MANIFEST]);

    // Every blob but the present one arrives with exactly the bytes of the layout.
    let uploads = uploaded(&server).await;
    assert_eq!(uploads.len(), 7);
    for (name, bytes) in uploads {
        assert_ne!(name, base);
        assert_eq!(bytes, layout.files[&format!("blobs/sha256/{}", &name[7..])]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tar_is_published_with_the_exact_bytes_and_json_prints_only_the_answer() {
    let (_dir, tar, root) = single_arch();
    let server = registry(&[]).await;

    let source = tar.to_str().unwrap();
    let assert = sreg(
        &server,
        &["oci", "publish", source, "acme/api:1.4.2", "--json"],
    )
    .await
    .success()
    .stderr(predicate::str::is_empty());
    assert_eq!(stdout_json(&assert), commit_body());

    let uploads = uploaded(&server).await;
    assert_eq!(uploads.len(), 4);
    let (_, manifest) = uploads
        .iter()
        .find(|(name, _)| *name == blob_of(&root))
        .unwrap();
    // The body in the request is the base64 of the very bytes that are uploaded.
    let body = init_body(&server.received_requests().await.unwrap());
    let sent = &body["manifest"]["manifests"][0]["body"];
    assert!(manifest.ends_with(b"}\n"));
    assert_eq!(*sent, base64(manifest));
}

/// Standard base64 with padding.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::new();
    for chunk in bytes.chunks(3) {
        let mut group = [0; 3];
        group[..chunk.len()].copy_from_slice(chunk);
        let bits = u32::from_be_bytes([0, group[0], group[1], group[2]]);
        for i in 0..4 {
            text.push(if i <= chunk.len() {
                ALPHABET[(bits >> (18 - 6 * i)) as usize & 63] as char
            } else {
                '='
            });
        }
    }
    text
}

#[tokio::test(flavor = "multi_thread")]
async fn a_manual_tag_alone_publishes_an_untagged_version() {
    let (_dir, tar, root) = single_arch();
    let server = registry(&[]).await;

    sreg(
        &server,
        &["oci", "publish", tar.to_str().unwrap(), "acme/api:stable"],
    )
    .await
    .success();

    let body = init_body(&server.received_requests().await.unwrap());
    assert_eq!(body["version"], format!("untagged-sha256-{}", hex(&root)));
    assert_eq!(body["manifest"]["tags"], json!(["stable"]));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dry_run_stops_after_init() {
    let (_dir, tar, root) = single_arch();
    let present = blob_of(&root);
    let server = registry(std::slice::from_ref(&present)).await;
    let source = tar.to_str().unwrap();

    let args = ["oci", "publish", source, "acme/api:1.4.2", "--dry-run"];
    sreg(&server, &args)
        .await
        .success()
        .stdout(predicate::str::contains("nothing was uploaded"))
        .stdout(predicate::str::is_match("(?m)config +yes$").unwrap())
        .stdout(predicate::str::is_match("(?m)manifest +no$").unwrap())
        .stdout(predicate::str::contains("secret-signature").not());

    let args = [&args[..], &["--json"]].concat();
    let report = stdout_json(&sreg(&server, &args).await.success());
    assert_eq!(report["dryRun"], true);
    assert_eq!(report["present"], json!([present]));
    assert_eq!(report["files"].as_array().unwrap().len(), 4);
    assert!(uploaded(&server).await.is_empty());
    assert_eq!(calls(&server, COMMIT).await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_busy_registry_gets_the_same_commit_again() {
    let (_dir, tar, _) = single_arch();
    let server = registry(&[]).await;
    Mock::given(path(COMMIT))
        .respond_with(error(429, "rate_limited", "busy").insert_header("retry-after", "0"))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    sreg(
        &server,
        &["oci", "publish", tar.to_str().unwrap(), "acme/api:1.4.2"],
    )
    .await
    .success();

    assert_eq!(calls(&server, INIT).await, 1);
    assert_eq!(calls(&server, COMMIT).await, 2);
    assert_eq!(uploaded(&server).await.len(), 4);
}

/// A registry where 1.4.2 exists; its tag endpoint gives `answer`.
async fn existing(answer: ResponseTemplate) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(path(INIT))
        .respond_with(error(
            409,
            "version_exists",
            "This version is already published.",
        ))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path_regex("^/api/v1/packages/oci/acme%2Fapi/tags/"))
        .respond_with(answer)
        .mount(&server)
        .await;
    server
}

#[tokio::test(flavor = "multi_thread")]
async fn an_existing_version_with_the_same_image_is_retagged() {
    let (_dir, tar, root) = single_arch();
    let server = existing(json(
        200,
        json!({
            "eco": "oci", "name": "acme/api", "tag": "stable", "version": "1.4.2",
            "digest": root["digest"]
        }),
    ))
    .await;
    let source = tar.to_str().unwrap();
    let args = [
        "oci",
        "publish",
        source,
        "acme/api:1.4.2",
        "--tag",
        "stable",
    ];

    sreg(&server, &args)
        .await
        .success()
        .stdout(predicate::str::contains("tagged stable"));
    let assert = sreg(&server, &[&args[..], &["--json"]].concat())
        .await
        .success();
    assert_eq!(
        stdout_json(&assert),
        json!({
            "retagged": true, "eco": "oci", "name": "acme/api", "version": "1.4.2",
            "tags": ["stable"]
        })
    );
    let requests = server.received_requests().await.unwrap();
    let request = requests
        .iter()
        .find(|r| r.method.as_str() == "PUT")
        .unwrap();
    assert_eq!(
        request.url.path(),
        "/api/v1/packages/oci/acme%2Fapi/tags/stable"
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&request.body).unwrap(),
        json!({ "version": "1.4.2", "digest": root["digest"] })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_existing_version_with_another_image_exits_with_two() {
    let (_dir, tar, _) = single_arch();
    let server = existing(error(409, "tag_conflict", "1.4.2 has another digest.")).await;
    let source = tar.to_str().unwrap();
    let args = [
        "oci",
        "publish",
        source,
        "acme/api:1.4.2",
        "--tag",
        "stable",
    ];

    // `--skip-existing` does not hide that the tag was not moved.
    for args in [args.to_vec(), [&args[..], &["--skip-existing"]].concat()] {
        sreg(&server, &args)
            .await
            .code(2)
            .stdout(predicate::str::is_empty())
            .stderr(predicate::str::contains("`stable` was not set"))
            .stderr(predicate::str::contains("another digest"));
    }

    // Without tags nothing is asked of the tag endpoint.
    sreg(&server, &args[..4]).await.code(2);
    sreg(&server, &[&args[..4], &["--skip-existing"]].concat())
        .await
        .success()
        .stdout(predicate::str::contains("already published, skipping"));
    let requests = server.received_requests().await.unwrap();
    let tagged = requests.iter().filter(|r| r.method.as_str() == "PUT");
    assert_eq!(tagged.count(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tag_conflict_is_a_generic_error() {
    let (_dir, tar, _) = single_arch();
    let server = MockServer::start().await;
    Mock::given(path(INIT))
        .respond_with(error(
            409,
            "tag_conflict",
            "main is a version of this repository.",
        ))
        .mount(&server)
        .await;

    sreg(
        &server,
        &["oci", "publish", tar.to_str().unwrap(), "acme/api:main"],
    )
    .await
    .code(1)
    .stderr(predicate::str::contains(
        "main is a version of this repository.",
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn what_cannot_be_published_fails_before_the_registry_is_contacted() {
    let (_dir, tar, _) = single_arch();
    let source = tar.to_str().unwrap();
    let mut attached = TestLayout::new();
    let config = attached.config("amd64");
    let mut manifest = image_manifest(config, Vec::new());
    manifest["subject"] = json!({
        "mediaType": OCI_MANIFEST, "digest": format!("sha256:{}", "a".repeat(64)), "size": 2
    });
    let root = attached.manifest(OCI_MANIFEST, &manifest);
    attached.list(&root, None);
    let dir = tempfile::tempdir().unwrap();
    attached.write_dir(dir.path());
    let attached = dir.path().to_str().unwrap();
    let mut saved = TestLayout::default();
    saved.files.insert("manifest.json".into(), b"[]".to_vec());
    let saved_dir = tempfile::tempdir().unwrap();
    let saved = saved.write_tar(saved_dir.path());

    let server = MockServer::start().await;
    for (args, expected) in [
        (&[source, "acme/api:latest"][..], "--version"),
        (&[source, "acme/api"], "nothing names the image"),
        (
            &[source, "acme/api:1.0.0", "--image", "nope"],
            "no image `nope`",
        ),
        (&[attached, "acme/api:1.0.0"], "without a version or tag"),
        (
            &[saved.to_str().unwrap(), "acme/api:1.0.0"],
            "--output type=oci",
        ),
        (&["/no/such/image.tar", "acme/api:1.0.0"], "cannot read"),
    ] {
        sreg(&server, &[&["oci", "publish"], args].concat())
            .await
            .code(1)
            .stdout(predicate::str::is_empty())
            .stderr(predicate::str::contains(expected));
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

/// Lists 1.4.2 of `acme/api` with the root digest `digest`.
async fn mount_listing(server: &MockServer, digest: &Value) {
    Mock::given(method("GET"))
        .and(path("/api/v1/packages/oci/acme%2Fapi"))
        .respond_with(json(
            200,
            json!({
                "eco": "oci", "name": "acme/api",
                "versions": [{
                    "version": "1.4.2", "published": "2026-10-28T10:12:00Z",
                    "yanked": false, "files": [],
                    "oci": {
                        "digest": digest, "mediaType": OCI_MANIFEST, "kind": "image", "tags": []
                    }
                }]
            }),
        ))
        .mount(server)
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn skipping_tells_another_image_from_the_same_one() {
    let (mut layout, root) = TestLayout::single_arch();
    let sbom = layout.artifact("sbom", Some(&root));
    layout.list(&sbom, None);
    let dir = tempfile::tempdir().unwrap();
    let tar = layout.write_tar(dir.path());
    let args = [
        "oci",
        "publish",
        tar.to_str().unwrap(),
        "acme/api:1.4.2",
        "--skip-existing",
    ];
    let json_args = [&args[..], &["--json"]].concat();
    let start = || async {
        let server = registry(&[]).await;
        let exists = error(409, "version_exists", "This version is already published.");
        on_init(&server, "1.4.2", 9, exists).await;
        server
    };

    let other = json!(format!("sha256:{}", "a".repeat(64)));
    let server = start().await;
    mount_listing(&server, &other).await;
    sreg(&server, &args)
        .await
        .success()
        .stdout(predicate::str::contains("already published, skipping"))
        .stderr(predicate::str::contains(
            "warning: acme/api 1.4.2 is published with another image",
        ))
        .stderr(predicate::str::contains(other.as_str().unwrap()))
        .stderr(predicate::str::contains(root["digest"].as_str().unwrap()));
    let report = stdout_json(&sreg(&server, &json_args).await.success());
    assert_eq!(report["skipped"], true);
    assert_eq!(report["digestMismatch"], true);
    assert_eq!(report["localDigest"], root["digest"]);
    assert_eq!(report["storedDigest"], other);
    // What is attached to the local image has nothing to be attached to.
    assert_eq!(report["referrers"][0]["status"], "skipped");
    assert_eq!(calls(&server, INIT).await, 2);

    let server = start().await;
    mount_listing(&server, &root["digest"]).await;
    let report = stdout_json(&sreg(&server, &json_args).await.success());
    assert_eq!(report["digestMismatch"], false);
    assert_eq!(report["referrers"][0]["status"], "published");
    sreg(&server, &args)
        .await
        .success()
        .stderr(predicate::str::contains("another image").not());

    // A token that may only publish cannot tell.
    let server = start().await;
    let report = stdout_json(&sreg(&server, &json_args).await.success());
    assert_eq!(report["localDigest"], root["digest"]);
    assert!(report.get("digestMismatch").is_none());
    sreg(&server, &args)
        .await
        .success()
        .stderr(predicate::str::contains("is unknown"));
}
