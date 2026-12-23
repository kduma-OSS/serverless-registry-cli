//! `sreg oci publish --from-registry` between two mock registries.

#![cfg(feature = "oci")]

mod common;
#[path = "../../eco-oci/tests/common/mod.rs"]
mod layouts;
mod oci_registry;
#[path = "../../eco-oci/tests/source/mod.rs"]
mod source;

use assert_cmd::assert::Assert;
use assert_cmd::cargo::cargo_bin_cmd;
use common::stdout_json;
use layouts::hex;
use oci_registry::{inits, published, registry, uploaded};
use predicates::prelude::*;
use serde_json::{json, Value};
use source::{Auth, Running, Signed, BASIC, PASSWORD, USERNAME};
use tempfile::TempDir;
use wiremock::MockServer;

/// Runs `sreg oci publish <args>` with the Docker configuration `docker`.
async fn publish(
    server: &MockServer,
    args: &[&str],
    env: &[(&str, &str)],
    stdin: &str,
    docker: Option<Value>,
) -> Assert {
    let home = TempDir::new().unwrap();
    if let Some(config) = docker {
        std::fs::write(home.path().join("config.json"), config.to_string()).unwrap();
    }
    let mut command = cargo_bin_cmd!("sreg");
    command
        .args(["-vv", "oci", "publish"])
        .args(args)
        .env("REGISTRY_URL", server.uri())
        .env("REGISTRY_TOKEN", common::TOKEN)
        .env("DOCKER_CONFIG", home.path())
        .env_remove("SREG_FROM_USERNAME")
        .env_remove("SREG_FROM_PASSWORD")
        .write_stdin(stdin);
    for (name, value) in env {
        command.env(name, value);
    }
    let assert = tokio::task::spawn_blocking(move || command.assert())
        .await
        .unwrap();
    // Not even the most verbose log has a secret in it.
    for output in [&assert.get_output().stdout, &assert.get_output().stderr] {
        let output = String::from_utf8_lossy(output);
        for secret in [PASSWORD, &BASIC[6..], source::TOKEN, "secret-signature"] {
            assert!(!output.contains(secret), "{output}");
        }
    }
    assert
}

fn untagged(descriptor: &Value) -> String {
    format!("untagged-sha256-{}", hex(descriptor))
}

async fn start(auth: Auth) -> (Signed, Running) {
    let signed = Signed::new();
    let running = signed.source.clone().auth(auth).start().await;
    (signed, running)
}

#[tokio::test(flavor = "multi_thread")]
async fn an_image_is_copied_with_its_referrers() {
    let (signed, other) = start(Auth::AnonymousToken).await;
    let server = registry(&[]).await;
    let reference = other.reference("1.4.2");
    let args = ["--from-registry", &reference, "acme/api:1.4.2"];
    let assert = publish(&server, &args, &[], "", None)
        .await
        .success()
        .stdout(predicate::str::contains("Published oci acme/api 1.4.2"))
        .stderr(predicate::str::contains("Downloading 10 blob(s)"))
        .stderr(predicate::str::contains("3 artifact(s) are attached"));
    let stdout = String::from_utf8_lossy(&assert.get_output().stdout).into_owned();
    assert_eq!(stdout.matches("Attached ").count(), 3, "{stdout}");

    let versions = published(&server).await;
    assert_eq!(versions[0], "1.4.2");
    let mut referrers = versions[1..].to_vec();
    referrers.sort();
    let mut expected = [
        format!("sha256-{}.sig", hex(&signed.amd64)),
        untagged(&signed.sbom),
        untagged(&signed.sbom_signature),
    ];
    expected.sort();
    assert_eq!(referrers, expected);
    let bodies = inits(&server).await;
    assert_eq!(bodies[0]["manifest"]["root"], signed.root["digest"]);
    for (name, bytes) in uploaded(&server).await {
        let blob = format!("blobs/sha256/{}", &name["sha256-".len()..]);
        assert_eq!(bytes, signed.source.layout.files[&blob]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn one_platform_can_be_copied_without_referrers() {
    let (signed, other) = start(Auth::None).await;
    let server = registry(&[]).await;
    let reference = other.reference("1.4.2");
    let args = [
        "--from-registry",
        &reference,
        "--platform",
        "linux/arm64",
        "--no-referrers",
        "acme/api",
        "--version",
        "1.4.2-arm64",
        "--json",
    ];
    let report = stdout_json(&publish(&server, &args, &[], "", None).await.success());
    assert!(report.get("referrers").is_none());
    let bodies = inits(&server).await;
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["files"].as_array().unwrap().len(), 4);
    assert_ne!(bodies[0]["manifest"]["root"], signed.root["digest"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn credentials_come_from_flags_the_environment_or_docker() {
    let docker = |running: &Running| {
        let host = running.server.address().to_string();
        json!({ "auths": { host: { "auth": &BASIC[6..] } } })
    };
    let user = ["--from-username", USERNAME, "--from-password-stdin"];
    let both = [
        ("SREG_FROM_USERNAME", USERNAME),
        ("SREG_FROM_PASSWORD", PASSWORD),
    ];
    let wrong = [
        ("SREG_FROM_USERNAME", "someone"),
        ("SREG_FROM_PASSWORD", "wrong"),
    ];
    let password = format!("{PASSWORD}\n");
    for auth in [Auth::Basic, Auth::Token] {
        let (_, other) = start(auth).await;
        let reference = other.reference("1.4.2");
        let base = ["--from-registry", &reference, "acme/api:1.4.2"];
        let with_user = [&base[..], &user].concat();
        let server = registry(&[]).await;
        let run = |args, env, stdin, docker| publish(&server, args, env, stdin, docker);

        run(&base, &both[..], "", None).await.success();
        run(&base, &[][..], "", Some(docker(&other)))
            .await
            .success();
        // The flags win over the environment, and that over Docker.
        run(&with_user, &wrong[..], &password, None).await.success();
        run(&base, &wrong[..], "", Some(docker(&other)))
            .await
            .code(1)
            .stderr(predicate::str::contains("credentials may not be valid"));

        run(&base, &[][..], "", None)
            .await
            .code(1)
            .stderr(predicate::str::contains("needs credentials"));
        let host = other.server.address().to_string();
        let helper = json!({ "auths": { host: {} }, "credsStore": "desktop" });
        run(&base, &[][..], "", Some(helper))
            .await
            .code(1)
            .stderr(predicate::str::contains("credential helper"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mistakes_are_found_before_anything_is_downloaded() {
    let (_, other) = start(Auth::None).await;
    let server = registry(&[]).await;
    let reference = other.reference("1.4.2");
    let from = ["--from-registry", &reference];
    for (args, stdin, expected) in [
        (&["acme/api"][..], "", "nothing names the image"),
        (&["acme/api:latest"], "", "--version"),
        (&["image.tar", "acme/api:1.0.0"], "", "cannot be used with"),
        (
            &["acme/api:1.0.0", "--platform", "linux/s390x"],
            "",
            "not available for linux/s390x",
        ),
        (
            &["acme/api:1.0.0", "--from-username", "x"],
            "",
            "needs a password",
        ),
        (
            &["acme/api:1.0.0", "--from-password-stdin"],
            "x",
            "needs a user name",
        ),
        (
            &["acme/api:1.0.0", "--from-password-stdin"],
            "\n",
            "standard input is empty",
        ),
    ] {
        publish(&server, &[&from[..], args].concat(), &[], stdin, None)
            .await
            .code(1)
            .stderr(predicate::str::contains(expected));
    }
    for (args, expected) in [
        (&["acme/api:1.0.0"][..], "<SOURCE>"),
        (
            &["image.tar", "acme/api:1.0.0", "--platform", "linux/amd64"],
            "cannot be used with",
        ),
        (
            &["image.tar", "acme/api:1.0.0", "--from-password-stdin"],
            "cannot be used with",
        ),
    ] {
        publish(&server, args, &[], "", None)
            .await
            .code(1)
            .stderr(predicate::str::contains(expected));
    }
    assert!(other.downloads().await.is_empty());
    assert!(server.received_requests().await.unwrap().is_empty());
}
