//! Copying images from a mock of another registry.

#[path = "common/mod.rs"]
mod layouts;
mod source;

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use layouts::*;
use serde_json::{json, Value};
use source::{Auth, Running, Signed, Source, PASSWORD, USERNAME};
use sreg_core::retry::RetryPolicy;
use sreg_core::{Error, PackageOptions};
use sreg_eco_oci::remote::{
    CopyOptions, Credentials, ImageReference, LocalImage, Platform, RemoteRegistry,
};
use sreg_eco_oci::{OciImage, OciPackager};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const NO_DELAY: RetryPolicy = RetryPolicy {
    attempts: 3,
    base_delay: Duration::ZERO,
};

const OPTIONS: CopyOptions = CopyOptions {
    referrers: true,
    parallel: 3,
};

fn credentials() -> Option<Credentials> {
    Some(Credentials {
        username: USERNAME.into(),
        password: PASSWORD.into(),
    })
}

async fn copy(
    reference: &str,
    credentials: Option<Credentials>,
    platform: Option<&str>,
    options: CopyOptions,
) -> Result<LocalImage, Error> {
    let reference = ImageReference::parse(reference)?;
    let platform = platform.map(Platform::parse).transpose()?;
    RemoteRegistry::new(&reference, credentials, false)?
        .with_retry_policy(NO_DELAY)
        .image(&reference.reference, platform.as_ref())
        .await?
        .copy(options, &mut |_| {})
        .await
}

/// Reads the copy as `sreg oci publish` does.
fn read(image: &LocalImage) -> OciImage {
    OciPackager::new("acme/api")
        .image(Some(image.digest.clone()))
        .package_image(&PackageOptions {
            path: image.layout.path().to_path_buf(),
            version: Some("1.4.2".into()),
            ..PackageOptions::default()
        })
        .unwrap()
}

fn versions(image: &OciImage) -> Vec<String> {
    let referrers = image.referrers.iter();
    let mut versions: Vec<_> = referrers.map(|r| r.package.version.clone()).collect();
    versions.sort();
    versions
}

fn untagged(descriptor: &Value) -> String {
    format!("untagged-sha256-{}", hex(descriptor))
}

/// Every blob in the copy has exactly the bytes of the source.
fn assert_same_bytes(copy: &Path, layout: &TestLayout) -> usize {
    let mut count = 0;
    for entry in std::fs::read_dir(copy.join("blobs/sha256")).unwrap() {
        let entry = entry.unwrap();
        let name = format!("blobs/sha256/{}", entry.file_name().to_str().unwrap());
        assert_eq!(std::fs::read(entry.path()).unwrap(), layout.files[&name]);
        count += 1;
    }
    count
}

#[tokio::test]
async fn an_image_is_copied_whole_with_what_is_attached_to_it() {
    for referrers_api in [true, false] {
        let mut signed = Signed::new();
        signed.source.referrers_api = referrers_api;
        if !referrers_api {
            for (subject, referrer) in [
                (&signed.root, &signed.sbom),
                (&signed.sbom, &signed.sbom_signature),
            ] {
                // One that is attached to something else is left out.
                let listed = vec![referrer.clone(), signed.signature.clone()];
                let index = signed
                    .source
                    .layout
                    .manifest(OCI_INDEX, &index_manifest(listed));
                let tag = format!("sha256-{}", hex(subject));
                signed.source = signed.source.tag(&tag, &index);
            }
        }
        let layout = signed.source.layout.clone();
        let running = signed.source.start().await;
        let copied = copy(&running.reference("1.4.2"), None, None, OPTIONS)
            .await
            .unwrap();

        assert_eq!(copied.digest, signed.root["digest"]);
        assert_same_bytes(copied.layout.path(), &layout);
        let image = read(&copied);
        assert_eq!(
            image.package.manifest["manifests"]
                .as_array()
                .unwrap()
                .len(),
            4
        );
        let mut expected = vec![
            format!("sha256-{}.sig", hex(&signed.amd64)),
            untagged(&signed.sbom),
            untagged(&signed.sbom_signature),
        ];
        expected.sort();
        assert_eq!(versions(&image), expected);
        // Every blob is downloaded once: two configs, three layers, those of the four
        // artifacts and the empty config they share.
        let downloads = running.downloads().await;
        assert_eq!(downloads.len(), 2 + 3 + 4 + 1);
    }
}

#[tokio::test]
async fn without_referrers_none_are_looked_for() {
    let signed = Signed::new();
    let running = signed.source.start().await;
    let options = CopyOptions {
        referrers: false,
        ..OPTIONS
    };
    let copied = copy(&running.reference("1.4.2"), None, None, options)
        .await
        .unwrap();
    assert!(read(&copied).referrers.is_empty());
    let paths = running.paths().await;
    assert!(paths
        .iter()
        .all(|path| !path.contains("referrers") && !path.contains("sha256-")));
}

#[tokio::test]
async fn one_platform_is_copied_with_its_own_referrers() {
    let signed = Signed::new();
    let single = signed.source.clone().tag("amd64", &signed.amd64);
    let index = &single.layout.files[&format!("blobs/sha256/{}", hex(&signed.root))];
    let index: Value = serde_json::from_slice(index).unwrap();
    let arm64 = index["manifests"][1]["digest"].as_str().unwrap().to_owned();
    let running = single.start().await;
    for tag in ["1.4.2", "amd64"] {
        let reference = running.reference(tag);
        let copied = copy(&reference, None, Some("linux/amd64"), OPTIONS)
            .await
            .unwrap();
        assert_eq!(copied.digest, signed.amd64["digest"]);
        let image = read(&copied);
        assert_eq!(image.package.files.len(), 4);
        // The manifests of the other platforms are not even read.
        let paths = running.paths().await;
        assert!(!paths.iter().any(|path| path.ends_with(&arm64)));
        assert_eq!(
            versions(&image),
            [format!("sha256-{}.sig", hex(&signed.amd64))]
        );
    }
    for (tag, platform, expected) in [
        ("1.4.2", "linux/s390x", "it has: linux/amd64, linux/arm64"),
        ("amd64", "linux/arm64", "it has: linux/amd64"),
        ("1.4.2", "linux", "invalid platform"),
    ] {
        let reference = running.reference(tag);
        let err = copy(&reference, None, Some(platform), OPTIONS).await;
        let err = err.unwrap_err().to_string();
        assert!(err.contains(expected), "{err}");
    }
}

#[tokio::test]
async fn unusual_answers_that_list_no_referrers_are_understood() {
    let (layout, root) = TestLayout::single_arch();
    let mut source = Source::new(layout)
        .tag("1", &root)
        .tag(&format!("sha256-{}", hex(&root)), &root);
    source.referrers_api = false;
    let running = source.start().await;
    let empty = r#"{"schemaVersion":2,"manifests":null}"#;
    let list = format!(
        "/v2/acme/api/referrers/{}",
        root["digest"].as_str().unwrap()
    );
    for null_list in [false, true] {
        if null_list {
            let answer = ResponseTemplate::new(200).set_body_raw(empty, OCI_INDEX);
            at_first(&running.server, 1, &list, answer).await;
        }
        let copied = copy(&running.reference("1"), None, None, OPTIONS)
            .await
            .unwrap();
        assert!(read(&copied).referrers.is_empty());
    }
}

#[tokio::test]
async fn an_ambiguous_platform_lists_the_choices() {
    let mut layout = TestLayout::new();
    let mut children = Vec::new();
    for variant in ["v6", "v7"] {
        let mut child = layout.image("arm", &[variant]);
        child["platform"] = json!({ "os": "linux", "architecture": "arm", "variant": variant });
        children.push(child);
    }
    let v7 = children[1].clone();
    let root = layout.manifest(OCI_INDEX, &index_manifest(children));
    let running = Source::new(layout).tag("1", &root).start().await;
    let reference = running.reference("1");
    let err = copy(&reference, None, Some("linux/arm"), OPTIONS)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("linux/arm/v6") && err.contains("linux/arm/v7"),
        "{err}"
    );
    let copied = copy(&reference, None, Some("linux/arm/v7"), OPTIONS)
        .await
        .unwrap();
    assert_eq!(copied.digest, v7["digest"]);
}

/// The `Authorization` headers the registry got.
async fn authorizations(server: &MockServer) -> Vec<Option<String>> {
    let requests = server.received_requests().await.unwrap();
    requests
        .iter()
        .map(|r| Some(r.headers.get("authorization")?.to_str().unwrap().to_owned()))
        .collect()
}

#[tokio::test]
async fn every_way_to_authenticate_works_and_stays_with_the_registry() {
    for (auth, credentials) in [
        (Auth::None, None),
        (Auth::Basic, credentials()),
        (Auth::AnonymousToken, None),
        (Auth::Token, credentials()),
    ] {
        let signed = Signed::new();
        let running = signed.source.auth(auth).start().await;
        let copied = copy(&running.reference("1.4.2"), credentials, None, OPTIONS)
            .await
            .unwrap();
        assert_eq!(read(&copied).referrers.len(), 3);
        // The storage got no credentials; `downloads` checks that.
        assert_eq!(running.downloads().await.len(), 10);
        // Only the first request is sent without, and nothing before it is asked for.
        let sent = authorizations(&running.server).await;
        assert_eq!(sent[0], None);
        assert!(sent[1..]
            .iter()
            .all(|a| a.is_some() == (auth != Auth::None)));
        let tokens = authorizations(&running.other).await;
        let with_password = tokens.iter().flatten().count();
        assert_eq!(with_password, usize::from(auth == Auth::Token));
    }
}

#[tokio::test]
async fn a_refusal_says_what_is_missing_and_no_secret() {
    for (auth, credentials, expected) in [
        (Auth::Basic, None, "it needs credentials"),
        (Auth::Token, None, "it needs credentials"),
        (
            Auth::Token,
            Some(Credentials {
                username: USERNAME.into(),
                password: "wrong-password".into(),
            }),
            "credentials may not be valid",
        ),
    ] {
        let running = Signed::new().source.auth(auth).start().await;
        let err = copy(&running.reference("1.4.2"), credentials, None, OPTIONS)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::SourceRegistry { .. }));
        let err = err.to_string();
        assert!(err.contains(expected), "{err}");
        assert!(!err.contains("password"), "{err}");
        assert!(running.paths().await.len() <= 2);
    }

    let running = Signed::new().source.start().await;
    let err = copy(&running.reference("9.9.9"), None, None, OPTIONS)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("has no image `9.9.9`"), "{err}");
}

#[tokio::test]
async fn content_that_does_not_match_its_digest_is_refused() {
    // A layer.
    let (layout, root) = TestLayout::single_arch();
    let manifest: Value = {
        let bytes = &layout.files[&format!("blobs/sha256/{}", hex(&root))];
        serde_json::from_slice(bytes).unwrap()
    };
    let mut broken = layout.clone();
    let name = format!("blobs/sha256/{}", hex(&manifest["layers"][0]));
    *broken.files.get_mut(&name).unwrap().last_mut().unwrap() ^= 1;
    let running = Source::new(broken).tag("1", &root).start().await;
    let err = copy(&running.reference("1"), None, None, OPTIONS)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("does not match its digest"),
        "{err}"
    );

    // A manifest, by digest and by tag.
    let mut broken = layout.clone();
    let name = format!("blobs/sha256/{}", hex(&root));
    broken.files.get_mut(&name).unwrap().push(b' ');
    let running = Source::new(broken).tag("1", &root).start().await;
    let by_tag = running.reference("1");
    let by_digest = format!(
        "{}@{}",
        by_tag.trim_end_matches(":1"),
        root["digest"].as_str().unwrap()
    );
    for reference in [by_tag, by_digest] {
        let err = copy(&reference, None, None, OPTIONS).await.unwrap_err();
        assert!(
            err.to_string().contains("does not match its digest"),
            "{err}"
        );
    }
}

/// Answers the first requests for `path` on `server` with `answer`.
async fn at_first(server: &MockServer, times: u64, at: &str, answer: ResponseTemplate) {
    Mock::given(method("GET"))
        .and(path(at))
        .respond_with(answer)
        .up_to_n_times(times)
        .with_priority(1)
        .mount(server)
        .await;
}

#[tokio::test]
async fn passing_failures_are_retried() {
    let (layout, root) = TestLayout::single_arch();
    let running: Running = Source::new(layout).tag("1", &root).start().await;
    let manifest = "/v2/acme/api/manifests/1";
    let busy = ResponseTemplate::new(429).insert_header("retry-after", "0");
    at_first(&running.server, 4, manifest, busy).await;
    copy(&running.reference("1"), None, None, OPTIONS)
        .await
        .unwrap();

    at_first(&running.server, 2, manifest, ResponseTemplate::new(503)).await;
    copy(&running.reference("1"), None, None, OPTIONS)
        .await
        .unwrap();

    at_first(&running.server, 3, manifest, ResponseTemplate::new(502)).await;
    let err = copy(&running.reference("1"), None, None, OPTIONS)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("502"), "{err}");
}

#[tokio::test]
async fn an_expired_token_is_renewed() {
    let signed = Signed::new();
    let running = signed.source.auth(Auth::AnonymousToken).start().await;
    // The registry forgets the token while blobs are downloaded; the service gives another.
    let config = {
        let bytes = &signed_blob(&running, &signed.amd64).await;
        let value: Value = serde_json::from_slice(bytes).unwrap();
        value["config"]["digest"].as_str().unwrap().to_owned()
    };
    let expired = ResponseTemplate::new(401).insert_header(
        "www-authenticate",
        format!(
            "Bearer realm=\"{}/other-token\",service=\"registry.example\"",
            running.other.uri()
        )
        .as_str(),
    );
    let blob = format!("/v2/acme/api/blobs/{config}");
    at_first(&running.server, 1, &blob, expired).await;
    at_first(
        &running.other,
        9,
        "/other-token",
        ResponseTemplate::new(200).set_body_json(json!({ "access_token": "renewed" })),
    )
    .await;
    Mock::given(path(blob.as_str()))
        .and(wiremock::matchers::header(
            "authorization",
            "Bearer renewed",
        ))
        .respond_with(ResponseTemplate::new(307).insert_header(
            "location",
            format!("{}/{config}", running.other.uri()).as_str(),
        ))
        .with_priority(2)
        .expect(1)
        .mount(&running.server)
        .await;

    let options = CopyOptions {
        parallel: 1,
        ..OPTIONS
    };
    copy(&running.reference("1.4.2"), None, None, options)
        .await
        .unwrap();
}

async fn signed_blob(running: &Running, descriptor: &Value) -> Vec<u8> {
    // The storage serves manifests as well.
    let url = format!(
        "{}/{}",
        running.other.uri(),
        descriptor["digest"].as_str().unwrap()
    );
    let host = running.other.address().to_string();
    let path = url.split_once(&host).unwrap().1.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut stream = std::net::TcpStream::connect(&host).unwrap();
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n"
        )
        .unwrap();
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).unwrap();
        let start = answer.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        answer.split_off(start)
    })
    .await
    .unwrap()
}

/// A storage that ends every answer after `step` bytes; returns its address and the `Range`
/// headers it gets.
fn flaky_storage(
    content: Vec<u8>,
    step: usize,
    ranges: bool,
) -> (String, Arc<Mutex<Vec<Option<String>>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for (i, stream) in listener.incoming().enumerate() {
            let mut stream = stream.unwrap();
            let mut request = Vec::new();
            let mut byte = [0];
            while !request.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap() == 1 {
                request.push(byte[0]);
            }
            let request = String::from_utf8(request).unwrap().to_lowercase();
            let range = request
                .lines()
                .find_map(|line| line.strip_prefix("range: "));
            log.lock().unwrap().push(range.map(str::to_owned));
            let start: usize = range
                .filter(|_| ranges)
                .and_then(|r| r.strip_prefix("bytes=")?.strip_suffix('-')?.parse().ok())
                .unwrap_or(0);
            let head = if start > 0 {
                let (last, size) = (content.len() - 1, content.len());
                format!("206 Partial Content\r\ncontent-range: bytes {start}-{last}/{size}")
            } else {
                "200 OK".to_owned()
            };
            let rest = &content[start..];
            write!(
                stream,
                "HTTP/1.1 {head}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                rest.len()
            )
            .unwrap();
            // Without ranges the third answer is complete.
            let whole = !ranges && i == 2;
            let end = if whole {
                rest.len()
            } else {
                step.min(rest.len())
            };
            stream.write_all(&rest[..end]).unwrap();
        }
    });
    (address, seen)
}

#[tokio::test]
async fn an_interrupted_download_continues_or_starts_again() {
    for ranges in [true, false] {
        let mut layout = TestLayout::new();
        let config = layout.config("amd64");
        let content: Vec<u8> = (0..50_000u32).flat_map(u32::to_be_bytes).collect();
        let big = layout.blob(LAYER, &content);
        let manifest = image_manifest(config, vec![big.clone()]);
        let root = layout.manifest(OCI_MANIFEST, &manifest);
        let running = Source::new(layout).tag("1", &root).start().await;
        // More interruptions than attempts, as long as each gets further.
        let (address, seen) = flaky_storage(content.clone(), 45_000, ranges);
        let digest = big["digest"].as_str().unwrap();
        at_first(
            &running.server,
            9,
            &format!("/v2/acme/api/blobs/{digest}"),
            ResponseTemplate::new(307)
                .insert_header("location", format!("http://{address}/blob").as_str()),
        )
        .await;

        let copied = copy(&running.reference("1"), None, None, OPTIONS)
            .await
            .unwrap();
        let path = copied.layout.path().join("blobs/sha256").join(hex(&big));
        assert!(std::fs::read(path).unwrap() == content);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), if ranges { 5 } else { 3 });
        assert_eq!(seen[0], None);
        assert!(seen[1..].iter().all(Option::is_some), "{seen:?}");
    }
}

#[tokio::test]
async fn lists_of_referrers_have_pages() {
    let (mut layout, root) = TestLayout::single_arch();
    let first = layout.artifact("first", Some(&root));
    let second = layout.artifact("second", Some(&root));
    let running = Source::new(layout).tag("1", &root).start().await;
    let at = format!(
        "/v2/acme/api/referrers/{}",
        root["digest"].as_str().unwrap()
    );
    let page = |artifact: &Value| {
        let index = index_manifest(vec![artifact.clone()]).to_string();
        ResponseTemplate::new(200).set_body_raw(index, OCI_INDEX)
    };
    let link = "</v2/acme/api/referrers/page-2>; rel=\"next\"";
    let first_page = page(&first).insert_header("link", link);
    at_first(&running.server, 1, &at, first_page).await;
    at_first(
        &running.server,
        1,
        "/v2/acme/api/referrers/page-2",
        page(&second),
    )
    .await;

    let copied = copy(&running.reference("1"), None, None, OPTIONS)
        .await
        .unwrap();
    let mut expected = [untagged(&first), untagged(&second)];
    expected.sort();
    assert_eq!(versions(&read(&copied)), expected);
}

#[test]
fn a_client_never_shows_its_password() {
    let reference = ImageReference::parse("ghcr.io/acme/api:1").unwrap();
    let registry = RemoteRegistry::new(&reference, credentials(), false).unwrap();
    let shown = format!("{registry:?}");
    assert!(
        shown.contains(USERNAME) && !shown.contains(PASSWORD),
        "{shown}"
    );
}
