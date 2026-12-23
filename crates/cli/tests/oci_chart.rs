//! `sreg oci publish --chart` against a mock registry.

#![cfg(feature = "oci")]

mod common;
mod oci_registry;

use common::{sreg, stdout_json};
use oci_registry::{inits, registry, uploaded};
use predicates::prelude::*;
use serde_json::json;
use tempfile::TempDir;
use wiremock::MockServer;

/// What `helm package` 3.19.0 made of the chart `app` 1.4.2+build.7.
const ARCHIVE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../eco-oci/tests/fixtures/chart/app-1.4.2.tgz"
);

#[tokio::test(flavor = "multi_thread")]
async fn a_chart_is_published_below_the_repository_under_its_version() {
    let server = registry(&[]).await;
    let args = [
        "oci",
        "publish",
        "--chart",
        ARCHIVE,
        "acme/charts",
        "--tag",
        "stable",
    ];
    sreg(&server, &args).await.success();

    let bodies = inits(&server).await;
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["name"], "acme/charts/app");
    assert_eq!(bodies[0]["version"], "1.4.2_build.7");
    assert_eq!(bodies[0]["manifest"]["tags"], json!(["stable"]));
    let uploads = uploaded(&server).await;
    // The manifest, the config, the archive and its provenance.
    assert_eq!(uploads.len(), 4);
    let archive = std::fs::read(ARCHIVE).unwrap();
    assert!(uploads.iter().any(|(_, bytes)| *bytes == archive));
    let root = bodies[0]["manifest"]["root"].as_str().unwrap();
    let root = root.replace(':', "-");
    let (_, manifest) = uploads.iter().find(|(name, _)| *name == root).unwrap();
    let manifest: serde_json::Value = serde_json::from_slice(manifest).unwrap();
    assert_eq!(
        manifest["config"]["mediaType"],
        "application/vnd.cncf.helm.config.v1+json"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chart_directory_can_be_checked_with_a_dry_run() {
    let server = registry(&[]).await;
    let chart = TempDir::new().unwrap();
    let write = |text: &str| std::fs::write(chart.path().join("Chart.yaml"), text).unwrap();
    write("apiVersion: v2\nname: web\nversion: 0.3.0\n");
    let path = chart.path().to_str().unwrap();
    let args = [
        "oci",
        "publish",
        "charts",
        "--chart",
        path,
        "--dry-run",
        "--json",
    ];
    stdout_json(&sreg(&server, &args).await.success());
    let bodies = inits(&server).await;
    assert_eq!(bodies[0]["name"], "charts/web");
    assert_eq!(bodies[0]["version"], "0.3.0");
    assert!(uploaded(&server).await.is_empty());

    write("apiVersion: v2\nname: Web\nversion: 0.3.0\n");
    sreg(&server, &args)
        .await
        .code(1)
        .stderr(predicate::str::contains(
            "the chart `Web` cannot be published",
        ));
}

#[tokio::test(flavor = "multi_thread")]
async fn what_contradicts_a_chart_is_refused() {
    let server = MockServer::start().await;
    for (args, expected) in [
        (&["charts:1.4.2"][..], "the version comes from the chart"),
        (&["charts", "--version", "1.4.2"], "cannot be used with"),
        (&["charts", "--image", "x"], "cannot be used with"),
        (&["layout", "charts"], "cannot be used with"),
        (&["charts", "--from-registry", "x"], "cannot be used with"),
        (
            &["charts", "--platform", "linux/amd64"],
            "cannot be used with",
        ),
        (&["charts", "--tag", "1.4"], "computes this tag"),
    ] {
        sreg(
            &server,
            &[&["oci", "publish", "--chart", ARCHIVE], args].concat(),
        )
        .await
        .code(1)
        .stderr(predicate::str::contains(expected));
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}
