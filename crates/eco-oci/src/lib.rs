//! Docker and OCI images, and other OCI artifacts, for `sreg`.
//!
//! The [`OciPackager`] reads an image from an OCI layout (a directory or a tar) and
//! describes it as a version: every blob of its manifest graph is a file, and the exact
//! bytes of its manifests travel in the version's `manifest`. Nothing is recompressed or
//! serialised again, so the digests of the source are the digests in the registry.

#![deny(unsafe_code)]

pub mod graph;
pub mod layout;
pub mod name;
mod referrer;

use base64::prelude::{Engine, BASE64_STANDARD};
use serde_json::json;
use sreg_core::{Ecosystem, Error, Package, PackageFile, PackageOptions, Packager, Workdir};

use crate::graph::Graph;
use crate::layout::Layout;
use crate::name::{
    is_digest, untagged_version, validate_repository, validate_tag, validate_version,
};

/// Builds an OCI [`Package`] from an image layout.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OciPackager {
    repository: String,
    tags: Vec<String>,
    image: Option<String>,
}

impl OciPackager {
    /// A packager for the repository `repository`.
    pub fn new(repository: impl Into<String>) -> Self {
        OciPackager {
            repository: repository.into(),
            ..OciPackager::default()
        }
    }

    /// Manual tags to point at the version.
    pub fn tags(mut self, tags: Vec<String>) -> Self {
        self.tags = tags;
        self
    }

    /// Which image of a layout with several to publish: a reference name or a digest.
    pub fn image(mut self, image: Option<String>) -> Self {
        self.image = image;
        self
    }
}

impl Packager for OciPackager {
    fn ecosystem(&self) -> Ecosystem {
        Ecosystem::Oci
    }

    /// Reads the layout at `opts.path`. Without `opts.version` the package is an untagged
    /// version, named after the digest of the root manifest.
    fn package(&self, opts: &PackageOptions) -> Result<Package, Error> {
        validate_repository(&self.repository)?;
        self.tags.iter().try_for_each(|tag| validate_tag(tag))?;
        if let Some(version) = &opts.version {
            validate_version(version)?;
        }

        let layout = Layout::open(&opts.path)?;
        let root = layout.select(self.image.as_deref())?;
        let graph = Graph::walk(&root, |descriptor| layout.read_manifest(descriptor))?;
        referrer::check_subject(graph.subject())?;
        layout.check_compressed(&graph.blobs)?;
        layout.check_sizes(&graph.blobs)?;

        let workdir = Workdir::new()?;
        let files = graph
            .blobs
            .iter()
            .map(|blob| {
                Ok(PackageFile {
                    path: layout.blob(&blob.descriptor, &workdir)?,
                    name: format!("sha256-{}", blob.descriptor.hex()),
                    size: blob.descriptor.size,
                    sha256: blob.descriptor.hex().to_owned(),
                    role: Some(blob.role.as_str().to_owned()),
                    labels: Default::default(),
                })
            })
            .collect::<Result<Vec<_>, Error>>()?;

        let manifests: Vec<_> = graph
            .manifests
            .iter()
            .map(|manifest| {
                json!({
                    "digest": manifest.digest,
                    "mediaType": manifest.media_type,
                    "body": BASE64_STANDARD.encode(&manifest.bytes),
                })
            })
            .collect();
        let mut manifest = json!({ "root": root.digest, "manifests": manifests });
        if !self.tags.is_empty() {
            manifest["tags"] = json!(self.tags);
        }
        Ok(Package {
            eco: Ecosystem::Oci,
            name: self.repository.clone(),
            version: match &opts.version {
                Some(version) => version.clone(),
                None => untagged_version(root.hex()),
            },
            files,
            manifest,
            workdir: Some(workdir),
            notes: Vec::new(),
        })
    }
}

/// The root digest of a package made by [`OciPackager`], `sha256:<hex>`.
pub fn root_digest(package: &Package) -> Result<String, Error> {
    package.manifest["root"]
        .as_str()
        .filter(|digest| is_digest(digest))
        .map(str::to_owned)
        .ok_or_else(|| Error::InvalidInput("the package is not an OCI image".into()))
}
