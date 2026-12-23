//! `sreg oci publish` of images with signatures, SBOMs and other attached artifacts.

#![cfg(feature = "oci")]

mod common;
#[path = "../../eco-oci/tests/common/mod.rs"]
mod layouts;
mod oci_registry;

use std::path::PathBuf;

use common::{error, json, sreg, stdout_json};
use layouts::{hex, TestLayout};
use oci_registry::{calls, inits, on_init, published, registry, uploaded, COMMIT};
use predicates::prelude::*;
use serde_json::{json, Value};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer};

const REPOSITORY: &str = "/api/v1/packages/oci/acme%2Fapi";

/// An image with a legacy signature, an SBOM and a signature of the SBOM.
struct Signed {
    _dir: TempDir,
    source: PathBuf,
    root: Value,
    signature: Value,
    /// The version names of the artifacts, in the order in which they are published.
    names: [String; 3],
}

impl Signed {
    fn new() -> Self {
        let (mut layout, root) = TestLayout::single_arch();
        let signature = layout.artifact("signature", None);
        let sbom = layout.artifact("sbom", Some(&root));
        let sbom_signature = layout.artifact("signature of the sbom", Some(&sbom));
        let name = format!("sha256-{}.sig", hex(&root));
        layout.list(&signature, Some(&name));
        layout.list(&sbom, None);
        layout.list(&sbom_signature, None);
        let dir = tempfile::tempdir().unwrap();
        Signed {
            source: layout.write_tar(dir.path()),
            _dir: dir,
            names: [name, untagged(&sbom), untagged(&sbom_signature)],
            root,
            signature,
        }
    }

    fn args<'a>(&'a self, more: &[&'a str]) -> Vec<&'a str> {
        let source = self.source.to_str().unwrap();
        [&["oci", "publish", source, "acme/api:1.4.2"], more].concat()
    }

    fn statuses(report: &Value) -> Vec<String> {
        let referrers = report["referrers"].as_array().unwrap().iter();
        referrers
            .map(|referrer| referrer["status"].as_str().unwrap().to_owned())
            .collect()
    }
}

fn untagged(descriptor: &Value) -> String {
    format!("untagged-sha256-{}", hex(descriptor))
}

#[tokio::test(flavor = "multi_thread")]
async fn referrers_are_published_after_the_image() {
    let signed = Signed::new();
    let server = registry(&[]).await;
    let assert = sreg(&server, &signed.args(&["--tag", "stable", "--json"]))
        .await
        .success();

    let report = stdout_json(&assert);
    assert_eq!(report["version"], "1.4.2");
    assert_eq!(Signed::statuses(&report), ["published"; 3]);
    assert_eq!(report["referrers"][0]["version"], signed.names[0]);
    assert_eq!(report["referrers"][0]["digest"], signed.signature["digest"]);
    assert_eq!(report["referrers"][0]["subject"], signed.root["digest"]);

    let [signature, sbom, sbom_signature] = &signed.names;
    let versions = ["1.4.2", signature, sbom, sbom_signature];
    assert_eq!(published(&server).await, versions);
    assert_eq!(calls(&server, COMMIT).await, 4);
    let bodies = inits(&server).await;
    assert_eq!(bodies[0]["manifest"]["tags"], json!(["stable"]));
    let image = format!("sha256-{}", hex(&signed.root));
    for body in &bodies[1..] {
        assert!(body["manifest"].get("tags").is_none());
        // The subject is not a part of the artifact.
        let files = body["files"].as_array().unwrap();
        assert_eq!(files.len(), 3);
        assert!(files.iter().all(|file| file["name"] != *image));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn no_referrers_publishes_the_image_alone() {
    let signed = Signed::new();
    let server = registry(&[]).await;
    let assert = sreg(&server, &signed.args(&["--no-referrers", "--json"]))
        .await
        .success();
    assert!(stdout_json(&assert).get("referrers").is_none());
    assert_eq!(published(&server).await, ["1.4.2"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dry_run_only_lists_the_referrers() {
    let signed = Signed::new();
    let server = registry(&[]).await;
    sreg(&server, &signed.args(&["--dry-run"]))
        .await
        .success()
        .stdout(predicate::str::contains(format!(
            "Would then attach {}",
            signed.names[2]
        )));
    assert_eq!(published(&server).await, ["1.4.2"]);
    assert!(uploaded(&server).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn publishing_again_completes_the_referrers() {
    let signed = Signed::new();
    let server = registry(&[]).await;
    let exists = || error(409, "version_exists", "This version is already published.");
    on_init(&server, "1.4.2", 9, exists()).await;
    on_init(&server, &signed.names[1], 9, exists()).await;

    let assert = sreg(&server, &signed.args(&["--skip-existing", "--json"]))
        .await
        .success();
    let report = stdout_json(&assert);
    assert_eq!(report["skipped"], true);
    assert_eq!(
        Signed::statuses(&report),
        ["published", "exists", "published"]
    );

    // Without --skip-existing the existing image is an error, and nothing is attached to it.
    sreg(&server, &signed.args(&[])).await.code(2);
    assert_eq!(inits(&server).await.len(), 5);
}

/// A registry with the signature under its cosign name, listed with `digest` if any.
async fn with_signature(signed: &Signed, digest: Option<&Value>) -> MockServer {
    let server = registry(&[]).await;
    let exists = error(409, "version_exists", "This version is already published.");
    on_init(&server, &signed.names[0], 1, exists).await;
    let answer = match digest {
        None => error(403, "forbidden", "This credential may not list packages."),
        Some(digest) => json(
            200,
            json!({
                "eco": "oci", "name": "acme/api",
                "versions": [{
                    "version": signed.names[0], "published": "2026-10-28T10:12:00Z",
                    "yanked": false, "files": [],
                    "oci": {
                        "digest": digest, "mediaType": layouts::OCI_MANIFEST,
                        "kind": "referrer", "tags": []
                    }
                }]
            }),
        ),
    };
    Mock::given(method("GET"))
        .and(path(REPOSITORY))
        .respond_with(answer)
        .mount(&server)
        .await;
    server
}

#[tokio::test(flavor = "multi_thread")]
async fn an_existing_cosign_artifact_is_compared() {
    let signed = Signed::new();
    let server = with_signature(&signed, Some(&signed.signature["digest"])).await;
    let assert = sreg(&server, &signed.args(&["--json"])).await.success();
    assert_eq!(
        Signed::statuses(&stdout_json(&assert)),
        ["exists", "published", "published"]
    );

    let other = json!(format!("sha256:{}", "a".repeat(64)));
    for (digest, expected) in [
        (Some(&other), "it is another artifact (sha256:aaaa"),
        (None, "whether it is the same artifact is unknown"),
    ] {
        let server = with_signature(&signed, digest).await;
        sreg(&server, &signed.args(&[]))
            .await
            .code(2)
            .stdout(predicate::str::contains("Published oci acme/api 1.4.2"))
            .stderr(predicate::str::contains(expected))
            .stderr(predicate::str::contains(
                "the image is published, but 1 of the 3",
            ))
            .stderr(predicate::str::contains("--replace-signatures"));
        // The other artifacts are published nevertheless.
        assert_eq!(published(&server).await.len(), 4);

        let server = with_signature(&signed, digest).await;
        let args = signed.args(&["--skip-existing", "--json"]);
        let report = stdout_json(&sreg(&server, &args).await.success());
        assert_eq!(
            Signed::statuses(&report),
            ["skipped", "published", "published"]
        );
        let skipped = &report["referrers"][0];
        assert_eq!(skipped.get("storedDigest"), digest);
        assert_eq!(skipped.get("digestMismatch"), digest.map(|_| &json!(true)));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn replacing_a_signature_deletes_the_published_one_first() {
    let signed = Signed::new();
    let other = json!(format!("sha256:{}", "a".repeat(64)));
    let version = format!("{REPOSITORY}/{}", signed.names[0]);
    let args = signed.args(&["--replace-signatures", "--json"]);

    let server = with_signature(&signed, Some(&other)).await;
    Mock::given(method("DELETE"))
        .and(path(version.as_str()))
        .respond_with(json(
            200,
            json!({
                "eco": "oci", "name": "acme/api", "version": signed.names[0], "deleted": true
            }),
        ))
        .expect(1)
        .mount(&server)
        .await;
    let report = stdout_json(&sreg(&server, &args).await.success());
    assert_eq!(
        Signed::statuses(&report),
        ["replaced", "published", "published"]
    );
    let versions = published(&server).await;
    assert_eq!(versions[1..3], [&*signed.names[0], &*signed.names[0]]);

    // Without the right to delete nothing is lost.
    let server = with_signature(&signed, Some(&other)).await;
    Mock::given(method("DELETE"))
        .and(path(version.as_str()))
        .respond_with(error(403, "forbidden", "This credential may not delete."))
        .mount(&server)
        .await;
    sreg(&server, &args)
        .await
        .code(1)
        .stderr(predicate::str::contains("needs the `delete` role"));

    // The same artifact is not replaced.
    let server = with_signature(&signed, Some(&signed.signature["digest"])).await;
    sreg(&server, &args).await.success();
    let requests = server.received_requests().await.unwrap();
    assert!(requests.iter().all(|r| r.method.as_str() != "DELETE"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_referrer_does_not_stop_the_others() {
    let signed = Signed::new();
    let server = registry(&[]).await;
    let message = "The subject has 16 referrers already, which is the limit.";
    on_init(
        &server,
        &signed.names[1],
        1,
        error(409, "referrer_limit", message),
    )
    .await;

    let assert = sreg(&server, &signed.args(&["--json"]))
        .await
        .code(1)
        .stderr(predicate::str::contains("16 referrers already"))
        .stderr(predicate::str::contains("2 of the 3 artifact(s)"));
    let report = stdout_json(&assert);
    // What is attached to the refused one has no subject in the registry.
    assert_eq!(Signed::statuses(&report), ["published", "failed", "failed"]);
    let messages = &report["referrers"];
    assert!(messages[1]["message"].as_str().unwrap().contains(message));
    assert!(messages[2]["message"]
        .as_str()
        .unwrap()
        .contains("was not published"));
    assert_eq!(published(&server).await.len(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_artifact_is_attached_to_a_published_image() {
    let (mut layout, root) = TestLayout::single_arch();
    let sbom = layout.artifact("sbom", Some(&root));
    layout.entries.clear();
    layout.list(&sbom, None);
    let dir = tempfile::tempdir().unwrap();
    let source = layout.write_dir(dir.path());
    let args = ["oci", "publish", source.to_str().unwrap(), "acme/api"];

    let server = registry(&[]).await;
    let exists = error(409, "version_exists", "This version is already published.");
    sreg(&server, &args).await.success();
    on_init(&server, &untagged(&sbom), 1, exists).await;
    sreg(&server, &args)
        .await
        .success()
        .stdout(predicate::str::contains("already published, skipping"));
    assert_eq!(published(&server).await, vec![untagged(&sbom); 2]);

    // A login has to approve the image; which one it is only the user knows.
    sreg(&server, &[&args[..], &["--login", "--no-browser"]].concat())
        .await
        .code(1)
        .stderr(predicate::str::contains("--current <VERSION>"));
}
