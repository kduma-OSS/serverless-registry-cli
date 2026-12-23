//! `sreg oci tag`, `untag`, `gc` and `prune` against a mock registry.

#![cfg(feature = "oci")]

mod common;

use common::{error, json, sreg, stdout_json};
use predicates::prelude::*;
use serde_json::{json, Value};
use wiremock::matchers::{body_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const REPOSITORY: &str = "/api/v1/packages/oci/acme%2Fapi";
const HEX: &str = "05b3abf2579a5eb66403cd78be557fd860633a1fe2103c7642030defe32c657f";

fn tag_answer(version: &str) -> Value {
    json!({
        "eco": "oci", "name": "acme/api", "tag": "stable", "version": version,
        "digest": format!("sha256:{HEX}")
    })
}

/// A registry that lets `stable` be pointed at `version` with the digest above.
async fn tag_server(version: &str) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .and(path(format!("{REPOSITORY}/tags/stable")))
        .and(body_json(
            json!({ "version": version, "digest": format!("sha256:{HEX}") }),
        ))
        .respond_with(json(200, tag_answer(version)))
        .expect(1)
        .mount(&server)
        .await;
    server
}

#[tokio::test(flavor = "multi_thread")]
async fn tag_sends_the_digest_the_registry_shows_for_the_version() {
    let server = tag_server("1.4.2").await;
    let version = |version: &str, hex: &str| {
        json!({
            "version": version, "published": "2026-10-28T10:12:00Z", "yanked": false,
            "files": [],
            "oci": {
                "digest": format!("sha256:{hex}"),
                "mediaType": "application/vnd.oci.image.index.v1+json",
                "kind": "image", "tags": []
            }
        })
    };
    let versions = [version("1.4.3", &"a".repeat(64)), version("1.4.2", HEX)];
    Mock::given(method("GET"))
        .and(path(REPOSITORY))
        .respond_with(json(
            200,
            json!({ "eco": "oci", "name": "acme/api", "versions": versions }),
        ))
        .mount(&server)
        .await;

    sreg(&server, &["oci", "tag", "acme/api", "stable", "1.4.2"])
        .await
        .success()
        .stdout(predicate::str::contains("Tagged acme/api 1.4.2 as stable"));
    sreg(&server, &["oci", "tag", "acme/api", "stable", "9.9.9"])
        .await
        .code(1)
        .stderr(predicate::str::contains("has no version 9.9.9"));
}

#[tokio::test(flavor = "multi_thread")]
async fn tag_needs_no_lookup_when_the_digest_is_known() {
    let digest = format!("sha256:{HEX}");
    let untagged = format!("untagged-sha256-{HEX}");
    for (version, extra) in [
        ("1.4.2", &["--digest", digest.as_str()][..]),
        (untagged.as_str(), &[]),
    ] {
        let server = tag_server(version).await;
        let args = [
            &["oci", "tag", "acme/api", "stable", version],
            extra,
            &["--json"],
        ]
        .concat();
        let assert = sreg(&server, &args).await.success();
        assert_eq!(stdout_json(&assert), tag_answer(version));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_publish_only_token_is_told_to_pass_the_digest() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(error(
            403,
            "forbidden",
            "This credential may not list packages.",
        ))
        .mount(&server)
        .await;

    sreg(&server, &["oci", "tag", "acme/api", "stable", "1.4.2"])
        .await
        .code(1)
        .stderr(predicate::str::contains("--digest"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tag_conflict_is_reported() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .respond_with(error(409, "tag_conflict", "1.4.2 has another digest."))
        .mount(&server)
        .await;

    let digest = format!("sha256:{HEX}");
    let args = [
        "oci", "tag", "acme/api", "stable", "1.4.2", "--digest", &digest,
    ];
    sreg(&server, &args)
        .await
        .code(1)
        .stderr(predicate::str::contains("1.4.2 has another digest."));
}

#[tokio::test(flavor = "multi_thread")]
async fn names_that_cannot_be_tags_are_refused_locally() {
    let server = MockServer::start().await;
    for (args, expected) in [
        (
            &["tag", "acme/api", "latest", "1.4.2"][..],
            "computes this tag",
        ),
        (&["tag", "acme/api", "1.4.3", "1.4.2"], "is a version"),
        (
            &["tag", "Acme", "stable", "1.4.2"],
            "invalid repository name",
        ),
        (
            &["tag", "acme/api", "stable", "1.4.2", "--digest", "abc"],
            "invalid --digest",
        ),
        (&["untag", "acme/api", "1.4"], "computes this tag"),
        (&["gc", "acme/api", "--login"], "unexpected argument"),
        (&["prune", "acme/api", "--login"], "unexpected argument"),
        (&["prune", "Acme"], "invalid repository name"),
        (
            &["prune", "acme/api", "--older-than-days", "-1"],
            "unexpected argument",
        ),
    ] {
        sreg(&server, &[&["oci"], args].concat())
            .await
            .code(1)
            .stderr(predicate::str::contains(expected));
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn untag_removes_the_tag() {
    let server = MockServer::start().await;
    let answer = json!({ "eco": "oci", "name": "acme/api", "tag": "stable", "deleted": true });
    Mock::given(method("DELETE"))
        .and(path(format!("{REPOSITORY}/tags/stable")))
        .respond_with(json(200, answer.clone()))
        .expect(2)
        .mount(&server)
        .await;

    let args = ["oci", "untag", "acme/api", "stable", "--json"];
    sreg(&server, &args[..4])
        .await
        .success()
        .stdout("Removed the tag stable of acme/api.\n");
    let assert = sreg(&server, &args).await.success();
    assert_eq!(stdout_json(&assert), answer);
}

fn gc_step(dry_run: bool, counts: [u64; 3], cursor: Option<&str>) -> ResponseTemplate {
    json(
        200,
        json!({
            "eco": "oci", "name": "acme/api", "dryRun": dry_run, "scanned": counts[0],
            "candidates": counts[1], "deleted": counts[2], "cursor": cursor
        }),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn gc_follows_the_cursor_and_adds_the_steps_up() {
    for dry_run in [false, true] {
        let server = MockServer::start().await;
        for (request, answer) in [
            (
                json!({ "dryRun": dry_run }),
                gc_step(dry_run, [1000, 2, 0], Some("a%22b")),
            ),
            (
                json!({ "dryRun": dry_run, "cursor": "a%22b" }),
                gc_step(dry_run, [500, 1, 0], Some("c")),
            ),
            (
                json!({ "dryRun": dry_run, "cursor": "c" }),
                gc_step(dry_run, [7, 0, 3], None),
            ),
        ] {
            Mock::given(method("POST"))
                .and(path(format!("{REPOSITORY}/gc")))
                .and(body_json(request))
                .respond_with(answer)
                .expect(2)
                .mount(&server)
                .await;
        }

        let mut args = vec!["oci", "gc", "acme/api"];
        if dry_run {
            args.push("--dry-run");
        }
        let text = sreg(&server, &args)
            .await
            .success()
            .stdout(predicate::str::contains("1507 object(s) of acme/api"));
        let stdout = String::from_utf8_lossy(&text.get_output().stdout).into_owned();
        assert_eq!(stdout.starts_with("Dry run"), dry_run);

        args.push("--json");
        let assert = sreg(&server, &args)
            .await
            .success()
            .stderr(predicate::str::is_empty());
        assert_eq!(
            stdout_json(&assert),
            json!({
                "eco": "oci", "name": "acme/api", "dryRun": dry_run, "scanned": 1507,
                "candidates": 3, "deleted": 3, "cursor": null
            })
        );
    }
}

const PRUNED: [&str; 3] = [
    "untagged-sha256-aa",
    "untagged-sha256-bb",
    "untagged-sha256-cc",
];

fn prune_answer(dry_run: bool, versions: &[&str], cursor: Option<&str>) -> Value {
    json!({
        "eco": "oci", "name": "acme/api", "dryRun": dry_run, "olderThanDays": 30,
        "deletedVersions": versions, "cursor": cursor
    })
}

async fn on_prune(server: &MockServer, request: Value, answer: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path(format!("{REPOSITORY}/prune")))
        .and(body_json(request))
        .respond_with(answer)
        .mount(server)
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn prune_follows_the_cursor_and_lists_every_version() {
    for dry_run in [false, true] {
        let server = MockServer::start().await;
        // The second step finds nothing, although there is a third one.
        for (cursor, versions, next) in [
            (None, &PRUNED[..2], Some("a%22b")),
            (Some("a%22b"), &[], Some("c")),
            (Some("c"), &PRUNED[2..], None),
        ] {
            let mut request = json!({ "olderThanDays": 30, "dryRun": dry_run });
            if let Some(cursor) = cursor {
                request["cursor"] = json!(cursor);
            }
            let answer = json(200, prune_answer(dry_run, versions, next));
            on_prune(&server, request, answer).await;
        }

        let mut args = vec!["oci", "prune", "acme/api", "--older-than-days", "30"];
        if dry_run {
            args.push("--dry-run");
        }
        let (line, sum) = if dry_run {
            ("Would delete", "Dry run: would delete")
        } else {
            ("Deleted", "Deleted")
        };
        let mut expected: String = PRUNED.map(|name| format!("{line} {name}\n")).concat();
        expected +=
            &format!("{sum} 3 untagged version(s) of acme/api published at least 30 day(s) ago.\n");
        sreg(&server, &args).await.success().stdout(expected);

        args.push("--json");
        let assert = sreg(&server, &args).await.success();
        assert_eq!(stdout_json(&assert), prune_answer(dry_run, &PRUNED, None));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn prune_leaves_the_period_to_the_registry() {
    let server = MockServer::start().await;
    let request = json!({ "dryRun": false });
    on_prune(&server, request, json(200, prune_answer(false, &[], None))).await;
    sreg(&server, &["oci", "prune", "acme/api"])
        .await
        .success()
        .stdout(predicate::str::contains("Deleted 0 untagged version(s)"));
}

#[tokio::test(flavor = "multi_thread")]
async fn prune_errors_say_what_happened() {
    for (status, code, expected) in [
        (400, "invalid_request", "`olderThanDays` is needed."),
        (403, "forbidden", "failed to prune acme/api"),
        (404, "not_found", "too old to prune"),
    ] {
        let server = MockServer::start().await;
        let answer = error(status, code, "`olderThanDays` is needed.");
        on_prune(&server, json!({ "dryRun": false }), answer).await;
        sreg(&server, &["oci", "prune", "acme/api"])
            .await
            .code(1)
            .stderr(predicate::str::contains(expected));
    }

    let server = MockServer::start().await;
    let first = json(200, prune_answer(false, &PRUNED[..2], Some("c")));
    on_prune(&server, json!({ "dryRun": false }), first).await;
    let second = json!({ "dryRun": false, "cursor": "c" });
    on_prune(
        &server,
        second,
        error(403, "forbidden", "No longer allowed."),
    )
    .await;
    sreg(&server, &["oci", "prune", "acme/api"])
        .await
        .code(1)
        .stdout(predicate::str::contains("Deleted untagged-sha256-bb"))
        .stderr(predicate::str::contains("after deleting 2 version(s)"));
}
