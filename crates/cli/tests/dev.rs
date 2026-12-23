//! Dev builds end to end: `sreg dev-version`, `publish --dev` and `generic get --channel`
//! in temporary git repositories against a mock registry.

mod common;

use std::path::Path;

use common::{git, git_repo, BUILD_NUMBER};
use predicates::prelude::*;

/// `sreg` in `dir` without a registry and without the variables of GitHub Actions.
fn sreg_offline(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> assert_cmd::assert::Assert {
    let mut command = assert_cmd::cargo::cargo_bin_cmd!("sreg");
    command
        .args(args)
        .current_dir(dir)
        .env_remove("REGISTRY_URL")
        .env_remove("REGISTRY_TOKEN");
    for name in common::GITHUB_VARIABLES {
        command.env_remove(name);
    }
    for (name, value) in env {
        command.env(name, value);
    }
    command.assert()
}

#[test]
fn dev_version_prints_the_version_of_head() {
    let repo = tempfile::tempdir().unwrap();
    let sha = git_repo(repo.path());
    git(repo.path(), &["tag", "v1.4.2"]);
    git(repo.path(), &["tag", "sdk/v0.9.0"]);
    let short = &sha[..7];

    sreg_offline(repo.path(), &["dev-version"], &[])
        .success()
        .stdout(format!("1.4.3-alpha.0.main.{BUILD_NUMBER}.g{short}\n"));

    let assert = sreg_offline(repo.path(), &["dev-version", "--json"], &[]).success();
    assert_eq!(
        common::stdout_json(&assert),
        serde_json::json!({
            "version": format!("1.4.3-alpha.0.main.{BUILD_NUMBER}.g{short}"),
            "channel": "main",
            "base": "1.4.3",
            "number": BUILD_NUMBER,
            "sha": sha,
        })
    );

    sreg_offline(
        repo.path(),
        &[
            "dev-version",
            "--channel",
            "nightly",
            "--dev-base",
            "2.0.0",
            "--build-number",
            "42",
        ],
        &[],
    )
    .success()
    .stdout(format!("2.0.0-alpha.0.nightly.42.g{short}\n"));

    sreg_offline(repo.path(), &["dev-version", "--tag-prefix", "sdk/v"], &[])
        .success()
        .stdout(format!("0.9.1-alpha.0.main.{BUILD_NUMBER}.g{short}\n"));
}

#[test]
fn dev_version_follows_the_github_ref_and_checks_the_github_sha() {
    let repo = tempfile::tempdir().unwrap();
    let sha = git_repo(repo.path());
    git(repo.path(), &["tag", "v1.4.2"]);
    let short = &sha[..7];

    sreg_offline(
        repo.path(),
        &["dev-version"],
        &[("GITHUB_REF", "refs/pull/123/merge"), ("GITHUB_SHA", &sha)],
    )
    .success()
    .stdout(format!("0.0.0-alpha.0.pr-123.{BUILD_NUMBER}.g{short}\n"));

    sreg_offline(
        repo.path(),
        &["dev-version"],
        &[("GITHUB_REF", "refs/heads/feature/login")],
    )
    .success()
    .stdout(format!(
        "1.4.3-alpha.0.b-feature-login-3de6205b.{BUILD_NUMBER}.g{short}\n"
    ));

    sreg_offline(
        repo.path(),
        &["dev-version"],
        &[("GITHUB_SHA", "0123456789abcdef0123456789abcdef01234567")],
    )
    .code(1)
    .stdout("")
    .stderr(predicate::str::contains("GITHUB_SHA"));

    sreg_offline(
        repo.path(),
        &["dev-version"],
        &[("GITHUB_REF", "refs/tags/v1.4.2")],
    )
    .code(1)
    .stderr(predicate::str::contains("has no dev channel"));
}

#[test]
fn dev_version_fails_clearly_without_what_it_needs() {
    let outside = tempfile::tempdir().unwrap();
    sreg_offline(outside.path(), &["dev-version"], &[])
        .code(1)
        .stderr(predicate::str::contains("not inside a git repository"));

    let repo = tempfile::tempdir().unwrap();
    git_repo(repo.path());
    sreg_offline(repo.path(), &["dev-version", "--channel", "latest"], &[])
        .code(1)
        .stderr(predicate::str::contains("invalid dev channel `latest`"));
    sreg_offline(repo.path(), &["dev-version", "--dev-base", "1.2"], &[])
        .code(1)
        .stderr(predicate::str::contains("invalid --dev-base"));
    sreg_offline(repo.path(), &["dev-version", "--build-number", "007"], &[])
        .code(1)
        .stderr(predicate::str::contains("invalid --build-number"));

    git(repo.path(), &["checkout", "-q", "--detach"]);
    sreg_offline(repo.path(), &["dev-version"], &[])
        .code(1)
        .stderr(predicate::str::contains("HEAD is detached"));
}

#[test]
fn dev_version_refuses_a_shallow_clone_without_a_base() {
    let origin = tempfile::tempdir().unwrap();
    git_repo(origin.path());
    git(origin.path(), &["tag", "v1.4.2"]);
    git(
        origin.path(),
        &["commit", "-q", "--allow-empty", "-m", "second"],
    );
    let clone = tempfile::tempdir().unwrap();
    let url = format!("file://{}", origin.path().display());
    git(
        origin.path(),
        &[
            "clone",
            "-q",
            "--depth",
            "1",
            &url,
            clone.path().to_str().unwrap(),
        ],
    );

    sreg_offline(clone.path(), &["dev-version"], &[])
        .code(1)
        .stdout("")
        .stderr(predicate::str::contains("shallow clone"))
        .stderr(predicate::str::contains("fetch-depth: 0"))
        .stderr(predicate::str::contains("--dev-base"));
    sreg_offline(clone.path(), &["dev-version", "--dev-base", "1.4.3"], &[])
        .success()
        .stdout(predicate::str::starts_with("1.4.3-alpha.0.main."));
}

#[cfg(feature = "npm")]
mod npm {
    use std::io::Write;

    use common::{
        copy_dir, init_body, init_responder, json, mount_version, sreg_in, sreg_in_with,
        stdout_json, tool_available,
    };
    use serde_json::json;
    use wiremock::matchers::{method, path, path_regex};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn fixture() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../eco-npm/tests/fixtures/demo")
    }

    async fn mount_publish(server: &MockServer, version: &str) {
        Mock::given(method("POST"))
            .and(path("/api/v1/publish/init"))
            .respond_with(init_responder(server, "upload-dev-0001"))
            .mount(server)
            .await;
        Mock::given(method("PUT"))
            .and(path_regex("^/bucket/"))
            .respond_with(ResponseTemplate::new(200))
            .mount(server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/publish/commit"))
            .respond_with(json(
                201,
                json!({
                    "eco": "npm", "name": "@acme/demo", "version": version,
                    "url": "https://packages.example.com/npm/@acme/demo/-/demo.tgz",
                    "files": [{
                        "name": "demo.tgz",
                        "url": "https://packages.example.com/npm/@acme/demo/-/demo.tgz"
                    }]
                }),
            ))
            .mount(server)
            .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn publish_dev_sends_the_computed_version_and_the_dev_object() {
        if !tool_available("npm") {
            return;
        }
        let server = MockServer::start().await;
        let project = tempfile::tempdir().unwrap();
        copy_dir(&fixture(), project.path());
        let sha = git_repo(project.path());
        git(project.path(), &["tag", "v1.4.2"]);
        let version = format!("1.4.3-alpha.0.main.{BUILD_NUMBER}.g{}", &sha[..7]);
        mount_version(&server, "0.7.0").await;
        mount_publish(&server, &version).await;

        let assert = sreg_in_with(
            &server,
            project.path(),
            &["npm", "publish", "--dev", "--json"],
            &[
                ("GITHUB_REF", "refs/heads/main"),
                ("GITHUB_SHA", &sha),
                ("GITHUB_REPOSITORY", "acme/demo"),
                ("GITHUB_RUN_ID", "12345678901"),
                ("GITHUB_RUN_ATTEMPT", "2"),
            ],
        )
        .await
        .success()
        .stderr(predicate::str::contains(format!(
            "note: dev build {version}"
        )));
        let report = stdout_json(&assert);
        assert_eq!(report["version"], version.as_str());
        assert_eq!(report["channel"], "main");

        let requests = server.received_requests().await.unwrap();
        // The registry is asked for its version before anything else.
        assert_eq!(requests[0].url.path(), "/api/v1/version");
        assert!(requests[0].headers.get("authorization").is_none());
        let init = init_body(&requests);
        assert_eq!(init["version"], version.as_str());
        assert_eq!(init["manifest"]["version"], version.as_str());
        assert_eq!(
            init["dev"],
            json!({
                "channel": "main",
                "sha": sha,
                "ref": "refs/heads/main",
                "repository": "acme/demo",
                "runId": "12345678901",
                "runAttempt": "2"
            })
        );
        assert!(init.get("tag").is_none(), "{init}");
        assert!(init.get("append").is_none(), "{init}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn publish_dev_outside_ci_takes_the_ref_from_the_branch() {
        if !tool_available("npm") {
            return;
        }
        let server = MockServer::start().await;
        let project = tempfile::tempdir().unwrap();
        copy_dir(&fixture(), project.path());
        let sha = git_repo(project.path());
        git(project.path(), &["tag", "sdk/v2.0.0"]);
        git(project.path(), &["checkout", "-q", "-b", "feature/login"]);
        let version = format!("2.0.1-alpha.0.nightly.7.g{}", &sha[..7]);
        mount_version(&server, "0.7.0").await;
        mount_publish(&server, &version).await;

        // --tag-prefix chooses the tags of the base; the packager gets the version alone.
        sreg_in(
            &server,
            project.path(),
            &[
                "npm",
                "publish",
                "--channel",
                "nightly",
                "--build-number",
                "7",
                "--tag-prefix",
                "sdk/v",
            ],
        )
        .await
        .success()
        .stdout(predicate::str::contains(format!(
            "Published npm @acme/demo {version}"
        )));

        let init = init_body(&server.received_requests().await.unwrap());
        assert_eq!(init["version"], version.as_str());
        assert_eq!(
            init["dev"],
            json!({ "channel": "nightly", "sha": sha, "ref": "refs/heads/feature/login" })
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_older_registry_is_refused_before_anything_is_published() {
        let server = MockServer::start().await;
        let project = tempfile::tempdir().unwrap();
        copy_dir(&fixture(), project.path());
        git_repo(project.path());
        let manifest = std::fs::read(project.path().join("package.json")).unwrap();
        mount_version(&server, "0.6.2").await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;

        for args in [
            &["npm", "publish", "--dev"][..],
            &["npm", "publish", "--dev", "--dry-run"],
            &["npm", "publish", "--channel", "main"],
        ] {
            sreg_in(&server, project.path(), args)
                .await
                .code(1)
                .stdout("")
                .stderr(predicate::str::contains(
                    "this registry (Worker 0.6.2) does not support dev builds; it needs 0.7.0 \
                     or newer",
                ));
        }

        let requests = server.received_requests().await.unwrap();
        assert!(!requests.is_empty());
        assert!(
            requests
                .iter()
                .all(|request| request.url.path() == "/api/v1/version"),
            "only the version was asked for"
        );
        // Nothing was packaged either: package.json was not rewritten.
        assert_eq!(
            std::fs::read(project.path().join("package.json")).unwrap(),
            manifest
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn dev_conflicts_with_version_and_tag() {
        let server = MockServer::start().await;
        let project = tempfile::tempdir().unwrap();
        git_repo(project.path());
        for args in [
            &["npm", "publish", "--dev", "--version", "1.2.3"][..],
            &["npm", "publish", "--channel", "main", "--version", "1.2.3"],
            &["npm", "publish", "--dev", "--tag", "beta"],
            &["npm", "publish", "--channel", "main", "--tag", "beta"],
        ] {
            sreg_in(&server, project.path(), args)
                .await
                .code(1)
                .stderr(predicate::str::contains("cannot be used with"));
        }
        sreg_in(
            &server,
            project.path(),
            &["npm", "publish", "--dev-base", "1.0.0"],
        )
        .await
        .code(1)
        .stderr(predicate::str::contains("add --dev"));
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    fn write_tarball(path: &Path, manifest: &str) {
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
            std::fs::File::create(path).unwrap(),
            flate2::Compression::default(),
        ));
        let mut header = tar::Header::new_gnu();
        header.set_size(manifest.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, "package/package.json", manifest.as_bytes())
            .unwrap();
        builder
            .into_inner()
            .unwrap()
            .finish()
            .unwrap()
            .flush()
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_archive_must_carry_the_dev_build_version() {
        let server = MockServer::start().await;
        let project = tempfile::tempdir().unwrap();
        let sha = git_repo(project.path());
        let version = format!("0.0.1-alpha.0.main.{BUILD_NUMBER}.g{}", &sha[..7]);
        mount_version(&server, "0.7.0").await;
        mount_publish(&server, &version).await;
        let archives = tempfile::tempdir().unwrap();

        let stale = archives.path().join("stale.tgz");
        write_tarball(&stale, r#"{"name":"@acme/demo","version":"1.2.3"}"#);
        sreg_in(
            &server,
            project.path(),
            &[
                "npm",
                "publish",
                "--dev",
                "--archive",
                stale.to_str().unwrap(),
            ],
        )
        .await
        .code(1)
        .stderr(predicate::str::contains("contains @acme/demo 1.2.3"))
        .stderr(predicate::str::contains(format!(
            "the dev build of HEAD is {version}"
        )))
        .stderr(predicate::str::contains("sreg dev-version"));

        let built = archives.path().join("built.tgz");
        write_tarball(
            &built,
            &format!(r#"{{"name":"@acme/demo","version":"{version}"}}"#),
        );
        sreg_in(
            &server,
            project.path(),
            &[
                "npm",
                "publish",
                "--dev",
                "--archive",
                built.to_str().unwrap(),
            ],
        )
        .await
        .success();

        let requests = server.received_requests().await.unwrap();
        let inits: Vec<_> = requests
            .iter()
            .filter(|request| request.url.path() == "/api/v1/publish/init")
            .collect();
        assert_eq!(inits.len(), 1, "the stale archive never reached init");
        let init = init_body(&requests);
        assert_eq!(init["version"], version.as_str());
        assert_eq!(init["dev"]["channel"], "main");
        assert_eq!(init["dev"]["sha"], sha.as_str());
    }
}

#[cfg(feature = "composer")]
mod composer {
    use common::sreg_in;
    use wiremock::MockServer;

    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn dev_builds_are_refused_for_composer_before_any_request() {
        let server = MockServer::start().await;
        let project = tempfile::tempdir().unwrap();
        std::fs::write(
            project.path().join("composer.json"),
            r#"{"name":"acme/sdk"}"#,
        )
        .unwrap();
        git_repo(project.path());
        for args in [
            &["composer", "publish", "--dev"][..],
            &["composer", "publish", "--channel", "main"],
            &["composer", "publish", "--dev", "--dry-run"],
        ] {
            sreg_in(&server, project.path(), args)
                .await
                .code(1)
                .stdout("")
                .stderr(predicate::str::contains(
                    "dev builds are not supported yet for Composer",
                ));
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }
}

#[cfg(feature = "maven")]
mod maven {
    use common::{mount_version, sreg_in};
    use wiremock::MockServer;

    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn a_missing_dev_build_points_at_dev_version() {
        let server = MockServer::start().await;
        mount_version(&server, "0.7.0").await;
        let project = tempfile::tempdir().unwrap();
        let sha = git_repo(project.path());
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../eco-maven/tests/fixtures/repo");

        sreg_in(
            &server,
            project.path(),
            &[
                "maven",
                "publish",
                "--dev",
                "--from-dir",
                repo.to_str().unwrap(),
                "--coords",
                "com.acme:sdk",
            ],
        )
        .await
        .code(1)
        .stderr(predicate::str::contains(format!(
            "has no version 0.0.1-alpha.0.main.{BUILD_NUMBER}.g{} of com.acme:sdk",
            &sha[..7]
        )))
        .stderr(predicate::str::contains(
            "mvn -Drevision=$(sreg dev-version) deploy",
        ));

        let requests = server.received_requests().await.unwrap();
        assert!(requests
            .iter()
            .all(|request| request.url.path() == "/api/v1/version"));
    }
}

#[cfg(feature = "generic")]
mod generic {
    use common::{
        error, init_body, init_responder, json, mount_version, sreg, sreg_in, stdout_json,
    };
    use serde_json::json;
    use wiremock::matchers::{method, path, path_regex, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    const HELLO_SHA256: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

    async fn mount_publish(server: &MockServer) {
        Mock::given(method("POST"))
            .and(path("/api/v1/publish/init"))
            .respond_with(init_responder(server, "upload-dev-0002"))
            .mount(server)
            .await;
        Mock::given(method("PUT"))
            .and(path_regex("^/bucket/"))
            .respond_with(ResponseTemplate::new(200))
            .mount(server)
            .await;
        let base = format!("{}/generic/tools%2Fcli/x", server.uri());
        Mock::given(method("POST"))
            .and(path("/api/v1/publish/commit"))
            .respond_with(json(
                201,
                json!({
                    "eco": "generic", "name": "tools/cli", "version": "x", "url": base,
                    "files": [{ "name": "cli-linux.tar.gz", "url": format!("{base}/cli-linux.tar.gz") }]
                }),
            ))
            .mount(server)
            .await;
    }

    /// A repository with two files to publish; returns the commit.
    fn project(dir: &Path) -> String {
        std::fs::write(dir.join("cli-linux.tar.gz"), b"hello").unwrap();
        std::fs::write(dir.join("cli-macos.tar.gz"), b"world").unwrap();
        let sha = git_repo(dir);
        git(dir, &["tag", "v1.4.2"]);
        sha
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn publish_dev_takes_files_only_and_never_appends() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let sha = project(dir.path());
        let version = format!("1.4.3-alpha.0.main.{BUILD_NUMBER}.g{}", &sha[..7]);
        mount_version(&server, "0.7.0").await;
        mount_publish(&server).await;

        // The flag before the files, between them and after them; --channel alone.
        for args in [
            &[
                "generic",
                "publish",
                "tools/cli",
                "--dev",
                "cli-linux.tar.gz",
                "cli-macos.tar.gz",
            ][..],
            &[
                "generic",
                "publish",
                "tools/cli",
                "cli-linux.tar.gz",
                "--dev",
                "cli-macos.tar.gz",
            ],
            &[
                "generic",
                "publish",
                "tools/cli",
                "cli-linux.tar.gz",
                "cli-macos.tar.gz",
                "--dev",
            ],
            &[
                "generic",
                "publish",
                "--channel",
                "main",
                "tools/cli",
                "cli-linux.tar.gz",
                "cli-macos.tar.gz",
            ],
        ] {
            server.reset().await;
            mount_version(&server, "0.7.0").await;
            mount_publish(&server).await;
            sreg_in(&server, dir.path(), args).await.success();
            let init = init_body(&server.received_requests().await.unwrap());
            assert_eq!(init["version"], version.as_str(), "{args:?}");
            let names: Vec<&str> = init["files"]
                .as_array()
                .unwrap()
                .iter()
                .map(|file| file["name"].as_str().unwrap())
                .collect();
            assert_eq!(names, ["cli-linux.tar.gz", "cli-macos.tar.gz"], "{args:?}");
            assert_eq!(init["append"], false, "{args:?}");
            assert_eq!(
                init["dev"],
                json!({ "channel": "main", "sha": sha, "ref": "refs/heads/main" }),
                "{args:?}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn publish_dev_with_one_file_or_a_spec() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("spec.json"),
            r#"[{"path":"cli-linux.tar.gz","labels":{"os":"linux"}}]"#,
        )
        .unwrap();
        let sha = project(dir.path());
        let version = format!("1.4.3-alpha.0.main.{BUILD_NUMBER}.g{}", &sha[..7]);

        for args in [
            &[
                "generic",
                "publish",
                "tools/cli",
                "--dev",
                "cli-linux.tar.gz",
            ][..],
            &[
                "generic",
                "publish",
                "tools/cli",
                "--dev",
                "--spec",
                "spec.json",
            ],
        ] {
            server.reset().await;
            mount_version(&server, "0.7.0").await;
            mount_publish(&server).await;
            let assert = sreg_in(
                &server,
                dir.path(),
                &[args, &["--dry-run", "--json"]].concat(),
            )
            .await
            .success();
            let report = stdout_json(&assert);
            assert_eq!(report["version"], version.as_str(), "{args:?}");
            assert_eq!(report["channel"], "main", "{args:?}");
            let init = init_body(&server.received_requests().await.unwrap());
            assert_eq!(init["files"].as_array().unwrap().len(), 1, "{args:?}");
            assert_eq!(init["files"][0]["name"], "cli-linux.tar.gz", "{args:?}");
            assert_eq!(init["append"], false, "{args:?}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn publish_dev_refuses_a_version_no_files_and_an_older_registry() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        project(dir.path());
        mount_version(&server, "0.6.2").await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;

        sreg_in(
            &server,
            dir.path(),
            &[
                "generic",
                "publish",
                "tools/cli",
                "1.2.3",
                "--dev",
                "cli-linux.tar.gz",
            ],
        )
        .await
        .code(1)
        .stderr(predicate::str::contains(
            "--dev computes the version, but the version 1.2.3 was given",
        ));
        sreg_in(
            &server,
            dir.path(),
            &["generic", "publish", "tools/cli", "--dev"],
        )
        .await
        .code(1)
        .stderr(predicate::str::contains("no files to publish"));
        sreg_in(
            &server,
            dir.path(),
            &[
                "generic",
                "publish",
                "tools/cli",
                "--dev",
                "cli-linux.tar.gz",
                "--spec",
                "spec.json",
            ],
        )
        .await
        .code(1)
        .stderr(predicate::str::contains("not both"));
        assert!(server.received_requests().await.unwrap().is_empty());

        // Without --dev the version stays required.
        sreg_in(&server, dir.path(), &["generic", "publish", "tools/cli"])
            .await
            .code(1)
            .stderr(predicate::str::contains("required"));

        sreg_in(
            &server,
            dir.path(),
            &[
                "generic",
                "publish",
                "tools/cli",
                "--dev",
                "cli-linux.tar.gz",
            ],
        )
        .await
        .code(1)
        .stderr(predicate::str::contains(
            "this registry (Worker 0.6.2) does not support dev builds",
        ));
    }

    fn feed_entry(server: &MockServer, version: &str) -> serde_json::Value {
        json!({
            "name": "tools/cli", "version": version, "published": "2026-12-23T10:16:00Z",
            "yanked": false, "meta": {},
            "build": { "channel": "main", "sha": "3f2a1bc0d5e6f708192a3b4c5d6e7f8091a2b3c4",
                       "number": "20261223101502", "verified": true },
            "files": [{
                "name": "cli-linux.tar.gz", "size": 5, "sha256": HELLO_SHA256,
                "labels": { "os": "linux" },
                "url": format!("{}/generic/tools%2Fcli/{version}/cli-linux.tar.gz", server.uri())
            }]
        })
    }

    const DEV_VERSION: &str = "1.4.3-alpha.0.main.20261223101502.g3f2a1bc";

    #[tokio::test(flavor = "multi_thread")]
    async fn get_channel_asks_for_the_newest_build_of_the_channel() {
        let registry = MockServer::start().await;
        mount_version(&registry, "0.7.0").await;
        Mock::given(method("GET"))
            .and(path("/generic/tools%2Fcli/latest"))
            .and(query_param("channel", "main"))
            .respond_with(json(200, feed_entry(&registry, DEV_VERSION)))
            .expect(2)
            .mount(&registry)
            .await;
        Mock::given(method("GET"))
            .and(path(format!(
                "/generic/tools%2Fcli/{DEV_VERSION}/cli-linux.tar.gz"
            )))
            .respond_with(ResponseTemplate::new(302).insert_header(
                "location",
                format!("{}/bucket/cli-linux.tar.gz", registry.uri()).as_str(),
            ))
            .mount(&registry)
            .await;
        Mock::given(method("GET"))
            .and(path("/bucket/cli-linux.tar.gz"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"hello".to_vec()))
            .mount(&registry)
            .await;
        let out = tempfile::tempdir().unwrap();

        sreg(
            &registry,
            &[
                "generic",
                "get",
                "tools/cli",
                "--channel",
                "main",
                "--out",
                out.path().to_str().unwrap(),
            ],
        )
        .await
        .success()
        .stderr(predicate::str::contains(format!(
            "Resolved tools/cli channel main to {DEV_VERSION}"
        )));
        assert_eq!(
            std::fs::read(out.path().join("cli-linux.tar.gz")).unwrap(),
            b"hello"
        );

        // An explicit `latest` is the same request; --json keeps the build of the entry.
        let assert = sreg(
            &registry,
            &[
                "generic",
                "get",
                "tools/cli",
                "latest",
                "--channel",
                "main",
                "--json",
            ],
        )
        .await
        .success();
        let entry = stdout_json(&assert);
        assert_eq!(entry["version"], DEV_VERSION);
        assert_eq!(entry["build"]["channel"], "main");

        let requests = registry.received_requests().await.unwrap();
        let feed: Vec<_> = requests
            .iter()
            .filter(|request| request.url.path().ends_with("/latest"))
            .collect();
        assert_eq!(feed.len(), 2);
        for request in feed {
            assert_eq!(request.url.query(), Some("channel=main"));
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn get_channel_with_sole_sends_the_channel_to_the_download() {
        let registry = MockServer::start().await;
        mount_version(&registry, "0.7.0").await;
        Mock::given(method("GET"))
            .and(path("/generic/tools%2Fcli/latest/-/download"))
            .and(query_param("channel", "pr-7"))
            .and(query_param("label", "os:linux"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header(
                        "location",
                        format!("{}/bucket/cli-linux.tar.gz", registry.uri()).as_str(),
                    )
                    .insert_header("x-resolved-version", DEV_VERSION)
                    .insert_header("x-resolved-file", "cli-linux.tar.gz"),
            )
            .expect(1)
            .mount(&registry)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/generic/tools%2Fcli/{DEV_VERSION}")))
            .respond_with(json(200, feed_entry(&registry, DEV_VERSION)))
            .expect(1)
            .mount(&registry)
            .await;
        Mock::given(method("GET"))
            .and(path(format!(
                "/generic/tools%2Fcli/{DEV_VERSION}/cli-linux.tar.gz"
            )))
            .respond_with(ResponseTemplate::new(302).insert_header(
                "location",
                format!("{}/bucket/cli-linux.tar.gz", registry.uri()).as_str(),
            ))
            .mount(&registry)
            .await;
        Mock::given(method("GET"))
            .and(path("/bucket/cli-linux.tar.gz"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"hello".to_vec()))
            .mount(&registry)
            .await;
        let out = tempfile::tempdir().unwrap();
        let target = out.path().join("cli");

        sreg(
            &registry,
            &[
                "generic",
                "get",
                "tools/cli",
                "--channel",
                "pr-7",
                "--sole",
                "--label",
                "os=linux",
                "--out",
                target.to_str().unwrap(),
            ],
        )
        .await
        .success();
        assert_eq!(std::fs::read(&target).unwrap(), b"hello");

        // The exact version of the second request carries no channel.
        let requests = registry.received_requests().await.unwrap();
        let exact = requests
            .iter()
            .find(|request| request.url.path().ends_with(DEV_VERSION))
            .unwrap();
        assert!(!exact.url.query().unwrap_or_default().contains("channel"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn get_channel_is_validated_before_the_feed_is_asked() {
        let registry = MockServer::start().await;
        mount_version(&registry, "0.6.2").await;
        Mock::given(path_regex("^/(public/)?generic/"))
            .respond_with(error(404, "not_found", "Not found."))
            .expect(0)
            .mount(&registry)
            .await;

        sreg(
            &registry,
            &[
                "generic",
                "get",
                "tools/cli",
                "--channel",
                "main",
                "--prerelease",
            ],
        )
        .await
        .code(1)
        .stderr(predicate::str::contains("cannot be used with"));
        for version in ["1.2.3", "^1.2"] {
            sreg(
                &registry,
                &["generic", "get", "tools/cli", version, "--channel", "main"],
            )
            .await
            .code(1)
            .stderr(predicate::str::contains(
                "cannot be combined with the version",
            ));
        }
        for channel in ["Main", "prerelease", "latest", "a.b"] {
            sreg(
                &registry,
                &["generic", "get", "tools/cli", "--channel", channel],
            )
            .await
            .code(1)
            .stderr(predicate::str::contains("invalid dev channel"));
        }
        assert!(registry.received_requests().await.unwrap().is_empty());

        // An older registry would ignore the channel and answer with the latest release.
        sreg(
            &registry,
            &["generic", "get", "tools/cli", "--channel", "main"],
        )
        .await
        .code(1)
        .stderr(predicate::str::contains(
            "this registry (Worker 0.6.2) does not support dev builds",
        ));
    }
}
