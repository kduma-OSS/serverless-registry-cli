//! Packaging of images from layouts built in the tests.

mod common;

use std::path::Path;

use base64::prelude::{Engine, BASE64_STANDARD};
use common::*;
use serde_json::{json, Value};
use sreg_core::digest::sha256_file;
use sreg_core::{Ecosystem, Error, Package, PackageOptions, Packager};
use sreg_eco_oci::{root_digest, OciImage, OciPackager};

fn package(source: &Path, image: Option<&str>) -> Result<Package, Error> {
    OciPackager::new("acme/api")
        .image(image.map(str::to_owned))
        .package(&PackageOptions {
            path: source.to_path_buf(),
            version: Some("1.4.2".into()),
            ..PackageOptions::default()
        })
}

/// Packages the layout from a directory and from a tar, which must agree.
fn package_both(layout: &TestLayout, image: Option<&str>) -> Result<Package, String> {
    let dir = tempfile::tempdir().unwrap();
    let from_dir = package(&layout.write_dir(&dir.path().join("layout")), image);
    let from_tar = package(&layout.write_tar(dir.path()), image);
    match (from_dir, from_tar) {
        (Ok(a), Ok(b)) => {
            assert_eq!(a.manifest, b.manifest);
            assert_eq!(a.files.len(), b.files.len());
            for (a, b) in a.files.iter().zip(&b.files) {
                assert_eq!(
                    (&a.name, a.size, &a.sha256, &a.role),
                    (&b.name, b.size, &b.sha256, &b.role)
                );
                for file in [a, b] {
                    let on_disk = sha256_file(&file.path).unwrap();
                    assert_eq!(on_disk, (file.sha256.clone(), file.size));
                }
            }
            Ok(b)
        }
        (Err(a), Err(b)) => {
            // The messages name the source.
            let plain = |err: Error, path: &str| err.to_string().replace(path, "");
            let base = dir.path().to_str().unwrap();
            let (a, b) = (plain(a, base), plain(b, base));
            assert_eq!(a.replace("/layout", ""), b.replace("/image.tar", ""));
            Err(b)
        }
        (a, b) => panic!("directory: {a:?}\ntar: {b:?}"),
    }
}

fn roles(package: &Package) -> Vec<&str> {
    assert!(package.files.iter().all(|file| file.role.is_some()));
    package
        .files
        .iter()
        .filter_map(|file| file.role.as_deref())
        .collect()
}

#[test]
fn a_single_platform_image_is_described_with_its_exact_manifest() {
    let (layout, root) = TestLayout::single_arch();
    let package = package_both(&layout, None).unwrap();

    assert_eq!(package.eco, Ecosystem::Oci);
    assert_eq!(package.version, "1.4.2");
    assert_eq!(roles(&package), ["manifest", "config", "layer", "layer"]);
    assert_eq!(package.files[0].name, format!("sha256-{}", hex(&root)));
    assert_eq!(root_digest(&package).unwrap(), root["digest"]);
    let stored = &layout.files[&format!("blobs/sha256/{}", hex(&root))];
    assert_eq!(
        package.manifest,
        json!({
            "root": root["digest"],
            "manifests": [{
                "digest": root["digest"], "mediaType": OCI_MANIFEST,
                "body": BASE64_STANDARD.encode(stored)
            }]
        })
    );
}

#[test]
fn a_multi_platform_image_has_each_shared_blob_once() {
    let mut layout = TestLayout::new();
    let root = layout.multi_arch();
    layout.list(&root, None);
    let package = package_both(&layout, None).unwrap();

    // The index, two images with a config each, the shared layer and one more for each.
    assert_eq!(
        roles(&package),
        ["manifest", "manifest", "manifest", "config", "layer", "layer", "config", "layer"]
    );
    assert_eq!(package.manifest["manifests"].as_array().unwrap().len(), 3);
}

#[test]
fn docker_media_types_and_artifacts_are_accepted() {
    let mut layout = TestLayout::new();
    let config = layout.blob("application/vnd.docker.container.image.v1+json", b"{ }");
    let rootfs = layout.blob(
        "application/vnd.docker.image.rootfs.diff.tar.gzip",
        &layer("docker"),
    );
    let mut value = image_manifest(config, vec![rootfs]);
    value["mediaType"] = json!(DOCKER_MANIFEST);
    let child = layout.manifest(DOCKER_MANIFEST, &value);
    let mut list = index_manifest(vec![child]);
    list["mediaType"] = json!(DOCKER_LIST);
    let root = layout.manifest(DOCKER_LIST, &list);
    layout.list(&root, None);
    assert_eq!(package_both(&layout, None).unwrap().files.len(), 4);

    // One blob as both config and layer, and no `mediaType` in the manifest.
    let mut layout = TestLayout::new();
    let empty = layout.blob("application/vnd.oci.empty.v1+json", b"{}");
    let mut value = image_manifest(empty.clone(), vec![empty]);
    value.as_object_mut().unwrap().remove("mediaType");
    value["artifactType"] = json!("application/vnd.acme.policy.v1");
    let root = layout.manifest(OCI_MANIFEST, &value);
    layout.list(&root, None);
    let package = package_both(&layout, None).unwrap();
    assert_eq!(roles(&package), ["manifest", "config"]);
}

#[test]
fn without_a_version_the_image_is_an_untagged_version() {
    let (layout, root) = TestLayout::single_arch();
    let dir = tempfile::tempdir().unwrap();
    let package = OciPackager::new("acme/api")
        .tags(vec!["stable".into()])
        .package(&PackageOptions {
            path: layout.write_dir(dir.path()),
            ..PackageOptions::default()
        })
        .unwrap();
    assert_eq!(package.version, format!("untagged-sha256-{}", hex(&root)));
    assert_eq!(package.manifest["tags"], json!(["stable"]));
}

#[test]
fn an_image_is_chosen_by_name_or_digest() {
    let (mut layout, first) = TestLayout::single_arch();
    let second = layout.image("arm64", &["other"]);
    layout.list(&second, Some("edge"));
    // A second name of the same image does not make it ambiguous.
    layout.list(&second, Some("docker.io/acme/api:edge"));

    let root = |image| root_digest(&package_both(&layout, Some(image)).unwrap()).unwrap();
    assert_eq!(root("1.4.2"), first["digest"]);
    assert_eq!(root("edge"), second["digest"]);
    assert_eq!(root("docker.io/acme/api:edge"), second["digest"]);
    assert_eq!(root(second["digest"].as_str().unwrap()), second["digest"]);

    let err = package_both(&layout, None).unwrap_err();
    assert!(err.contains("--image"), "{err}");
    assert!(err.contains("(1.4.2)") && err.contains("(edge)"), "{err}");
    let err = package_both(&layout, Some("nope")).unwrap_err();
    assert!(err.contains("no image `nope`"), "{err}");

    layout.list(&first, Some("edge"));
    let err = package_both(&layout, Some("edge")).unwrap_err();
    assert!(err.contains("several images"), "{err}");
}

/// The error for an image whose manifest was changed by `change`.
fn refusal(change: impl FnOnce(&mut TestLayout, &mut Value)) -> String {
    let mut layout = TestLayout::new();
    let config = layout.config("amd64");
    let base = layout.blob(LAYER, &layer("base"));
    let mut value = image_manifest(config, vec![base]);
    change(&mut layout, &mut value);
    let root = layout.manifest(OCI_MANIFEST, &value);
    layout.list(&root, None);
    package_both(&layout, None).unwrap_err()
}

#[test]
fn manifests_the_registry_would_refuse_fail_with_the_reason() {
    let digest = format!("sha256:{}", "a".repeat(64));
    type Change<'a> = Box<dyn FnOnce(&mut TestLayout, &mut Value) + 'a>;
    let cases: Vec<(Change, &str)> = vec![
        (
            Box::new(|_, m| {
                m["layers"][0]["digest"] = json!(format!("sha512:{}", "a".repeat(128)))
            }),
            "only sha256",
        ),
        (
            Box::new(|_, m| m["layers"][0]["urls"] = json!(["https://example.com/layer"])),
            "foreign layer",
        ),
        (
            Box::new(|_, m| {
                m["subject"] = json!({ "mediaType": OCI_MANIFEST, "digest": digest, "size": 2 })
            }),
            "without a version or tag",
        ),
        (
            Box::new(|layout, m| {
                let name = format!("blobs/sha256/{}", hex(&m["layers"][0]));
                layout.files.remove(&name).unwrap();
            }),
            "does not contain",
        ),
        (
            Box::new(|layout, m| {
                let name = format!("blobs/sha256/{}", hex(&m["layers"][0]));
                let bytes = layout.files.get_mut(&name).unwrap();
                *bytes.last_mut().unwrap() ^= 1;
            }),
            "damaged",
        ),
        (
            Box::new(|_, m| m["layers"][0]["size"] = json!(7)),
            "damaged",
        ),
        (
            Box::new(|layout, m| m["layers"][0] = layout.blob(LAYER, b"")),
            "is empty",
        ),
        (
            Box::new(|_, m| {
                let mut other = m["layers"][0].clone();
                other["size"] = json!(7);
                m["layers"].as_array_mut().unwrap().push(other);
            }),
            "two sizes",
        ),
        (
            Box::new(|_, m| m["schemaVersion"] = json!(1)),
            "schemaVersion",
        ),
        (
            Box::new(|_, m| m["mediaType"] = json!(OCI_INDEX)),
            "another `mediaType`",
        ),
        (
            Box::new(|_, m| m["manifests"] = json!([])),
            "must not have `manifests`",
        ),
        (
            Box::new(|_, m| m["config"] = Value::Null),
            "config is not a descriptor",
        ),
        (
            Box::new(|_, m| m["annotations"] = json!({ "a": 1 })),
            "annotations",
        ),
        (
            Box::new(|layout, m| {
                let layers = (0..511).map(|i| layout.blob(LAYER, format!("{i}").as_bytes()));
                m["layers"] = Value::Array(layers.collect());
            }),
            "more than 512 blobs",
        ),
    ];
    for (change, expected) in cases {
        let err = refusal(change);
        assert!(err.contains(expected), "{expected}: {err}");
    }
}

#[test]
fn an_image_at_the_file_limit_is_accepted() {
    let mut layout = TestLayout::new();
    let config = layout.config("amd64");
    let layers = (0..510)
        .map(|i| layout.blob(LAYER, format!("{i}").as_bytes()))
        .collect();
    let root = layout.manifest(OCI_MANIFEST, &image_manifest(config, layers));
    layout.list(&root, None);
    assert_eq!(package_both(&layout, None).unwrap().files.len(), 512);
}

#[test]
fn indexes_the_registry_would_refuse_fail_with_the_reason() {
    let mut layout = TestLayout::new();
    let inner = layout.multi_arch();
    let root = layout.manifest(OCI_INDEX, &index_manifest(vec![inner]));
    layout.list(&root, None);
    let err = package_both(&layout, None).unwrap_err();
    assert!(err.contains("another index"), "{err}");

    for (children, ok) in [(63, true), (64, false)] {
        let mut layout = TestLayout::new();
        let images = (0..children)
            .map(|i| layout.image(&format!("arch{i}"), &["base"]))
            .collect();
        let root = layout.manifest(OCI_INDEX, &index_manifest(images));
        layout.list(&root, None);
        match package_both(&layout, None) {
            Ok(_) => assert!(ok, "{children}"),
            Err(err) => assert!(!ok && err.contains("more than 64 manifests"), "{err}"),
        }
    }

    let mut layout = TestLayout::new();
    let root = layout.blob(
        "application/vnd.docker.distribution.manifest.v1+json",
        b"{}",
    );
    layout.list(&root, None);
    let err = package_both(&layout, None).unwrap_err();
    assert!(err.contains("media type"), "{err}");
}

#[test]
fn docker_save_archives_with_uncompressed_layers_are_refused_with_a_hint() {
    // Older versions of Docker write no layout at all.
    let mut old = TestLayout::default();
    old.files.insert("manifest.json".into(), b"[]".to_vec());
    old.files.insert("abc/layer.tar".into(), b"tar".to_vec());

    // Newer ones add a layout, still with uncompressed layers.
    let mut new = TestLayout::new();
    let config = new.config("amd64");
    let plain = new.blob(PLAIN_LAYER, b"an uncompressed tar");
    let root = new.manifest(OCI_MANIFEST, &image_manifest(config, vec![plain]));
    new.list(&root, None);
    // Without `manifest.json` this is an ordinary image that chose not to compress.
    assert!(package_both(&new, None).is_ok());
    new.files.insert("manifest.json".into(), b"[]".to_vec());

    for layout in [old, new] {
        let err = package_both(&layout, None).unwrap_err();
        assert!(err.contains("docker save"), "{err}");
        assert!(err.contains("--output type=oci"), "{err}");
    }

    // The containerd image store keeps the compressed layers, so its archives are fine.
    let (mut layout, _) = TestLayout::single_arch();
    layout.files.insert("manifest.json".into(), b"[]".to_vec());
    assert!(package_both(&layout, None).is_ok());
}

#[test]
fn sources_that_are_no_layout_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let error = |path: &Path| package(path, None).unwrap_err().to_string();

    assert!(error(&dir.path().join("missing")).contains("cannot read"));
    assert!(error(dir.path()).contains("not an OCI image layout"));
    let text = dir.path().join("text");
    std::fs::write(&text, "hello ".repeat(200)).unwrap();
    assert!(error(&text).contains("not a readable tar"));
    let gzip = dir.path().join("image.tar.gz");
    std::fs::write(&gzip, layer("x")).unwrap();
    assert!(error(&gzip).contains("is compressed"));

    let (mut layout, _) = TestLayout::single_arch();
    layout.files.insert(
        "oci-layout".into(),
        br#"{"imageLayoutVersion":"2.0.0"}"#.to_vec(),
    );
    let err = package_both(&layout, None).unwrap_err();
    assert!(err.contains("layout version (2.0.0)"), "{err}");
}

#[test]
fn archives_with_unsafe_paths_are_refused() {
    let (layout, _) = TestLayout::single_arch();
    for name in ["../evil", "/etc/evil", "blobs/../../evil"] {
        let dir = tempfile::tempdir().unwrap();
        let path = layout.write_tar(dir.path());
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        // Overwrite the end-of-archive marker (two blocks) with another member.
        let length = file.metadata().unwrap().len();
        file.set_len(length - 1024).unwrap();
        drop(file);
        let file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        let mut tar = tar::Builder::new(file);
        append(&mut tar, name, b"evil");
        tar.finish().unwrap();

        let err = package(&path, None).unwrap_err().to_string();
        assert!(err.contains("unsafe path"), "{name}: {err}");
    }
}

#[test]
fn a_blob_that_is_a_link_is_refused() {
    let (layout, root) = TestLayout::single_arch();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("image.tar");
    let mut tar = tar::Builder::new(std::fs::File::create(&path).unwrap());
    let blob = format!("blobs/sha256/{}", hex(&root));
    append(&mut tar, "oci-layout", &layout.files["oci-layout"]);
    let index = json!({ "schemaVersion": 2, "manifests": layout.entries });
    append(&mut tar, "index.json", &serde_json::to_vec(&index).unwrap());
    let mut link = tar::Header::new_ustar();
    link.set_entry_type(tar::EntryType::Symlink);
    link.set_size(0);
    tar.append_link(&mut link, &blob, "/etc/passwd").unwrap();
    tar.finish().unwrap();
    drop(tar);

    let err = package(&path, None).unwrap_err().to_string();
    assert!(err.contains("not a regular file"), "{err}");
}

#[test]
fn a_truncated_archive_is_refused() {
    let (layout, _) = TestLayout::single_arch();
    let dir = tempfile::tempdir().unwrap();
    let path = layout.write_tar(dir.path());
    let length = std::fs::metadata(&path).unwrap().len();
    let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    // `oci-layout` is the last member: cut into it and everything after.
    file.set_len(length - 1024 - 700).unwrap();
    assert!(package(&path, None).is_err());
}

/// The image of a layout with its referrers, from a directory and from a tar.
fn image(layout: &TestLayout, wanted: Option<&str>) -> Result<OciImage, String> {
    let dir = tempfile::tempdir().unwrap();
    let read = |path| {
        OciPackager::new("acme/api")
            .image(wanted.map(str::to_owned))
            .package_image(&PackageOptions {
                path,
                version: Some("1.4.2".into()),
                ..PackageOptions::default()
            })
            .map_err(|err| err.to_string())
    };
    let from_dir = read(layout.write_dir(&dir.path().join("layout")));
    let from_tar = read(layout.write_tar(dir.path()));
    let described = |image: &Result<OciImage, String>| {
        image
            .as_ref()
            .map(|image| (attached(image), image.package.manifest.clone()))
            .map_err(Clone::clone)
    };
    assert_eq!(described(&from_dir), described(&from_tar));
    from_tar
}

/// Version, root digest and subject of every referrer.
fn attached(image: &OciImage) -> Vec<(String, String, String)> {
    image
        .referrers
        .iter()
        .map(|referrer| {
            assert_eq!(referrer.package.name, "acme/api");
            assert!(referrer.package.manifest.get("tags").is_none());
            (
                referrer.package.version.clone(),
                root_digest(&referrer.package).unwrap(),
                referrer.subject.clone(),
            )
        })
        .collect()
}

fn digest(descriptor: &Value) -> String {
    descriptor["digest"].as_str().unwrap().to_owned()
}

fn expected(version: String, artifact: &Value, subject: &Value) -> (String, String, String) {
    (version, digest(artifact), digest(subject))
}

#[test]
fn referrers_are_found_for_every_manifest_of_the_image_and_for_each_other() {
    let mut layout = TestLayout::new();
    let root = layout.multi_arch();
    let platform = layout.image("arm64", &["base", "arm64"]);
    let sbom = layout.artifact("sbom", Some(&root));
    let of_platform = layout.artifact("platform", Some(&platform));
    let of_sbom = layout.artifact("signature of the sbom", Some(&sbom));
    let other = layout.image("riscv64", &["other"]);
    let of_other = layout.artifact("other", Some(&other));
    // The signature of the SBOM comes first, and the platform manifest is listed, too.
    for entry in [&of_sbom, &sbom, &of_platform, &platform, &of_other] {
        layout.list(entry, None);
    }
    layout.list(&root, Some("1.4.2"));

    let image = image(&layout, None).unwrap();
    assert_eq!(root_digest(&image.package).unwrap(), digest(&root));
    let untagged = |artifact: &Value| format!("untagged-sha256-{}", hex(artifact));
    let mut found = attached(&image);
    let position = |artifact: &Value| {
        let digest = digest(artifact);
        found.iter().position(|(_, root, _)| *root == digest)
    };
    assert!(position(&sbom).unwrap() < position(&of_sbom).unwrap());
    let mut all = [
        expected(untagged(&sbom), &sbom, &root),
        expected(untagged(&of_platform), &of_platform, &platform),
        expected(untagged(&of_sbom), &of_sbom, &sbom),
    ];
    found.sort();
    all.sort();
    assert_eq!(found, all);
}

#[test]
fn cosign_names_make_an_artifact_a_referrer() {
    let (mut layout, root) = TestLayout::single_arch();
    let signature = layout.artifact("signature", None);
    let attestation = layout.artifact("attestation", Some(&root));
    let foreign = layout.artifact("foreign", None);
    let sig = format!("sha256-{}.sig", hex(&root));
    let att = format!("sha256-{}.att", hex(&root));
    layout.list(&signature, Some(&sig));
    // With a `subject` of its own it is still published once, under the name.
    layout.list(&attestation, None);
    layout.list(&attestation, Some(&format!("ghcr.io/acme/api:{att}")));
    layout.list(&foreign, Some(&format!("sha256-{}.sig", "a".repeat(64))));

    let found = attached(&image(&layout, None).unwrap());
    assert_eq!(
        found,
        [
            expected(sig, &signature, &root),
            expected(att, &attestation, &root)
        ]
    );
}

#[test]
fn referrers_are_found_through_the_index_of_the_fallback_tag() {
    let (mut layout, root) = TestLayout::single_arch();
    let sbom = layout.artifact("sbom", Some(&root));
    let index = layout.manifest(OCI_INDEX, &index_manifest(vec![sbom.clone()]));
    layout.list(&index, Some(&format!("sha256-{}", hex(&root))));

    let found = attached(&image(&layout, None).unwrap());
    let version = format!("untagged-sha256-{}", hex(&sbom));
    assert_eq!(found, [expected(version, &sbom, &root)]);
}

#[test]
fn attestations_inside_an_index_are_not_referrers() {
    let mut layout = TestLayout::new();
    let platform = layout.image("amd64", &["base"]);
    let mut attestation = layout.artifact("provenance", Some(&platform));
    attestation["platform"] = json!({ "os": "unknown", "architecture": "unknown" });
    attestation["annotations"] = json!({
        "vnd.docker.reference.type": "attestation-manifest",
        "vnd.docker.reference.digest": platform["digest"]
    });
    let root = layout.manifest(OCI_INDEX, &index_manifest(vec![platform, attestation]));
    layout.list(&root, None);

    let image = image(&layout, None).unwrap();
    assert_eq!(attached(&image), []);
    assert_eq!(
        image.package.manifest["manifests"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
}

#[test]
fn a_referrer_the_registry_would_refuse_fails_before_anything_is_published() {
    let (mut layout, root) = TestLayout::single_arch();
    let sbom = layout.artifact("sbom", Some(&root));
    layout.list(&sbom, None);
    let content = layout.blob("text/plain", b"sbom");
    layout
        .files
        .remove(&format!("blobs/sha256/{}", hex(&content)));
    let err = image(&layout, None).unwrap_err();
    assert!(err.contains("--no-referrers"), "{err}");
    assert!(err.contains("does not contain"), "{err}");

    // An artifact named after the image it contains.
    let (mut layout, root) = TestLayout::single_arch();
    let index = layout.manifest(OCI_INDEX, &index_manifest(vec![root.clone()]));
    layout.list(&index, Some(&format!("sha256-{}.sig", hex(&root))));
    let err = image(&layout, None).unwrap_err();
    assert!(err.contains("contains the image"), "{err}");
}

#[test]
fn an_attached_artifact_can_be_published_alone() {
    let mut layout = TestLayout::new();
    let subject = json!({
        "mediaType": OCI_MANIFEST, "digest": format!("sha256:{}", "a".repeat(64)), "size": 2
    });
    let sbom = layout.artifact("sbom", Some(&subject));
    layout.list(&sbom, None);
    let dir = tempfile::tempdir().unwrap();
    let path = layout.write_dir(dir.path());
    let package = |version: Option<&str>, tags: &[&str]| {
        OciPackager::new("acme/api")
            .tags(tags.iter().map(|tag| (*tag).to_owned()).collect())
            .package(&PackageOptions {
                path: path.clone(),
                version: version.map(str::to_owned),
                ..PackageOptions::default()
            })
            .map(|package| package.version)
            .map_err(|err| err.to_string())
    };
    let untagged = format!("untagged-sha256-{}", hex(&sbom));
    assert_eq!(package(None, &[]).unwrap(), untagged);
    let signature = format!("sha256-{}.sig", "a".repeat(64));
    assert_eq!(package(Some(&signature), &[]).unwrap(), signature);
    assert!(package(None, &["stable"]).unwrap_err().contains("attached"));
    let other = format!("sha256-{}.sig", "b".repeat(64));
    assert!(package(Some(&other), &[]).unwrap_err().contains("attached"));
}
