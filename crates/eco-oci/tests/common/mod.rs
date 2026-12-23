//! OCI layouts built in memory with real gzipped tar layers and correct digests. The CLI's
//! integration tests use this module too.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use flate2::write::GzEncoder;
use flate2::Compression;
use serde_json::{json, Value};
use sreg_core::digest::sha256_hex;

pub const OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
pub const OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";
pub const DOCKER_MANIFEST: &str = "application/vnd.docker.distribution.manifest.v2+json";
pub const DOCKER_LIST: &str = "application/vnd.docker.distribution.manifest.list.v2+json";
pub const CONFIG: &str = "application/vnd.oci.image.config.v1+json";
pub const LAYER: &str = "application/vnd.oci.image.layer.v1.tar+gzip";
pub const PLAIN_LAYER: &str = "application/vnd.oci.image.layer.v1.tar";

/// The files of a layout by path; `index.json` is written from `entries`.
#[derive(Clone, Default)]
pub struct TestLayout {
    pub entries: Vec<Value>,
    pub files: BTreeMap<String, Vec<u8>>,
}

pub fn hex(descriptor: &Value) -> String {
    descriptor["digest"].as_str().unwrap()["sha256:".len()..].to_owned()
}

/// A layer: a gzipped tar with one file.
pub fn layer(content: &str) -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_ustar();
    header.set_size(content.len() as u64);
    header.set_mode(0o644);
    header.set_mtime(0);
    tar.append_data(&mut header, "app/file", content.as_bytes())
        .unwrap();
    let mut gzip = GzEncoder::new(Vec::new(), Compression::best());
    gzip.write_all(&tar.into_inner().unwrap()).unwrap();
    gzip.finish().unwrap()
}

impl TestLayout {
    pub fn new() -> Self {
        let mut layout = TestLayout::default();
        layout.files.insert(
            "oci-layout".into(),
            br#"{"imageLayoutVersion":"1.0.0"}"#.to_vec(),
        );
        layout
    }

    /// Stores a blob and returns its descriptor.
    pub fn blob(&mut self, media_type: &str, bytes: &[u8]) -> Value {
        let hex = sha256_hex(bytes);
        self.files
            .insert(format!("blobs/sha256/{hex}"), bytes.to_vec());
        json!({ "mediaType": media_type, "digest": format!("sha256:{hex}"), "size": bytes.len() })
    }

    /// Stores a manifest, indented with a trailing newline: bytes that serialising the JSON
    /// again would not reproduce.
    pub fn manifest(&mut self, media_type: &str, value: &Value) -> Value {
        let mut bytes = serde_json::to_vec_pretty(value).unwrap();
        bytes.push(b'\n');
        self.blob(media_type, &bytes)
    }

    pub fn config(&mut self, architecture: &str) -> Value {
        let config = json!({ "os": "linux", "architecture": architecture });
        self.blob(CONFIG, &serde_json::to_vec(&config).unwrap())
    }

    /// Stores an image of one platform whose layers have these contents.
    pub fn image(&mut self, architecture: &str, layers: &[&str]) -> Value {
        let config = self.config(architecture);
        let layers: Vec<Value> = layers
            .iter()
            .map(|content| self.blob(LAYER, &layer(content)))
            .collect();
        let manifest = image_manifest(config, layers);
        self.manifest(OCI_MANIFEST, &manifest)
    }

    /// Stores an index of an amd64 and an arm64 image, which share a layer.
    pub fn multi_arch(&mut self) -> Value {
        let mut children = Vec::new();
        for architecture in ["amd64", "arm64"] {
            let mut child = self.image(architecture, &["base", architecture]);
            child["platform"] = json!({ "os": "linux", "architecture": architecture });
            children.push(child);
        }
        self.manifest(OCI_INDEX, &index_manifest(children))
    }

    /// Stores an artifact with one layer; with `subject` it is attached to that manifest.
    pub fn artifact(&mut self, content: &str, subject: Option<&Value>) -> Value {
        let config = self.blob("application/vnd.oci.empty.v1+json", b"{}");
        let layer = self.blob("application/vnd.acme.sbom+json", content.as_bytes());
        let mut value = image_manifest(config, vec![layer]);
        value["artifactType"] = json!("application/vnd.acme.sbom+json");
        if let Some(subject) = subject {
            value["subject"] = subject.clone();
        }
        self.manifest(OCI_MANIFEST, &value)
    }

    /// Lists an image in `index.json`, under a reference name if there is one.
    pub fn list(&mut self, descriptor: &Value, name: Option<&str>) {
        let mut entry = descriptor.clone();
        if let Some(name) = name {
            entry["annotations"] = json!({ "org.opencontainers.image.ref.name": name });
        }
        self.entries.push(entry);
    }

    pub fn single_arch() -> (Self, Value) {
        let mut layout = TestLayout::new();
        let root = layout.image("amd64", &["base", "app"]);
        layout.list(&root, Some("1.4.2"));
        (layout, root)
    }

    fn members(&self) -> BTreeMap<String, Vec<u8>> {
        let mut files = self.files.clone();
        if !self.entries.is_empty() {
            let index = json!({ "schemaVersion": 2, "manifests": self.entries });
            files.insert("index.json".into(), serde_json::to_vec(&index).unwrap());
        }
        files
    }

    pub fn write_dir(&self, dir: &Path) -> PathBuf {
        for (name, bytes) in self.members() {
            let path = dir.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
        dir.to_path_buf()
    }

    /// Writes the layout as a tar; the blobs come before `index.json`, as in the archives
    /// of buildx.
    pub fn write_tar(&self, dir: &Path) -> PathBuf {
        let path = dir.join("image.tar");
        let mut tar = tar::Builder::new(std::fs::File::create(&path).unwrap());
        for (name, bytes) in self.members() {
            append(&mut tar, &name, &bytes);
        }
        tar.finish().unwrap();
        path
    }
}

/// Appends a member whatever its name is; `tar` itself refuses to write unsafe ones.
pub fn append(tar: &mut tar::Builder<std::fs::File>, name: &str, bytes: &[u8]) {
    let mut header = tar::Header::new_ustar();
    header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
    header.set_size(bytes.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    tar.append(&header, bytes).unwrap();
}

pub fn image_manifest(config: Value, layers: Vec<Value>) -> Value {
    json!({
        "schemaVersion": 2, "mediaType": OCI_MANIFEST, "config": config, "layers": layers
    })
}

pub fn index_manifest(manifests: Vec<Value>) -> Value {
    json!({ "schemaVersion": 2, "mediaType": OCI_INDEX, "manifests": manifests })
}
