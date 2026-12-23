//! Docker and OCI images, and other OCI artifacts, for `sreg`.
//!
//! The [`OciPackager`] reads an image from an OCI layout (a directory or a tar) and
//! describes it as a version: every blob of its manifest graph is a file, and the exact
//! bytes of its manifests travel in the version's `manifest`. Nothing is recompressed or
//! serialised again, so the digests of the source are the digests in the registry.
//! [`remote`] copies an image from another registry into such a layout.

#![deny(unsafe_code)]

pub mod chart;
pub mod graph;
pub mod layout;
pub mod name;
pub mod referrer;
pub mod remote;

use base64::prelude::{Engine, BASE64_STANDARD};
use serde_json::json;
use sreg_core::{Ecosystem, Error, Package, PackageFile, PackageOptions, Packager, Workdir};

use crate::graph::Graph;
use crate::layout::{attached_error, Attached, Layout};
use crate::name::{is_digest, validate_repository, validate_tag, validate_version};
use crate::referrer::{cosign_subject, version_name};

/// Builds an OCI [`Package`] from an image layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OciPackager {
    repository: String,
    tags: Vec<String>,
    image: Option<String>,
    referrers: bool,
}

/// An image with the artifacts attached to it.
#[derive(Debug, Clone, PartialEq)]
pub struct OciImage {
    /// The image.
    pub package: Package,
    /// When the "image" is itself an artifact attached to another one, the digest of that.
    pub subject: Option<String>,
    /// Its signatures, SBOMs and other referrers, every one after its subject. Each is
    /// published on its own, after the image.
    pub referrers: Vec<Referrer>,
}

/// An artifact attached to an image.
#[derive(Debug, Clone, PartialEq)]
pub struct Referrer {
    /// The artifact.
    pub package: Package,
    /// Digest of the manifest it is attached to.
    pub subject: String,
}

impl OciPackager {
    /// A packager for the repository `repository`.
    pub fn new(repository: impl Into<String>) -> Self {
        OciPackager {
            repository: repository.into(),
            tags: Vec::new(),
            image: None,
            referrers: true,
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

    /// Whether [`package_image`](Self::package_image) looks for attached artifacts; it does
    /// by default.
    pub fn referrers(mut self, referrers: bool) -> Self {
        self.referrers = referrers;
        self
    }
}

impl OciPackager {
    /// Reads the image like [`Packager::package`], with everything in the layout that is
    /// attached to it.
    pub fn package_image(&self, opts: &PackageOptions) -> Result<OciImage, Error> {
        let (layout, graph, package) = self.read(opts)?;
        let subject =
            cosign_subject(&package.version).or_else(|| graph.subject().map(str::to_owned));
        let attached = if self.referrers {
            layout.attached(&graph)?
        } else {
            Vec::new()
        };
        let referrers = attached
            .into_iter()
            .map(|artifact| self.referrer(&layout, artifact))
            .collect::<Result<_, Error>>()?;
        Ok(OciImage {
            package,
            subject,
            referrers,
        })
    }

    fn read(&self, opts: &PackageOptions) -> Result<(Layout, Graph, Package), Error> {
        validate_repository(&self.repository)?;
        self.tags.iter().try_for_each(|tag| validate_tag(tag))?;
        if let Some(version) = &opts.version {
            validate_version(version)?;
        }

        let layout = Layout::open(&opts.path)?;
        let root = layout.select(self.image.as_deref())?;
        let graph = Graph::walk(&root, |descriptor| layout.read_manifest(descriptor))?;
        let version = version_name(
            opts.version.as_deref(),
            &self.tags,
            &root.digest,
            graph.subject(),
        )?;
        layout.check_compressed(&graph.blobs)?;
        let package = self.describe(&layout, &graph, version, &self.tags)?;
        Ok((layout, graph, package))
    }

    fn referrer(&self, layout: &Layout, artifact: Attached) -> Result<Referrer, Error> {
        let Attached {
            graph,
            subject,
            cosign_name,
        } = artifact;
        let root = &graph.blobs[0].descriptor;
        let package = version_name(cosign_name.as_deref(), &[], &root.digest, Some(&subject))
            .and_then(|version| self.describe(layout, &graph, version, &[]))
            .map_err(|err| attached_error(root, &subject, err))?;
        Ok(Referrer { package, subject })
    }

    /// Describes the graph as a version. Its blobs are complete and verified afterwards.
    fn describe(
        &self,
        layout: &Layout,
        graph: &Graph,
        version: String,
        tags: &[String],
    ) -> Result<Package, Error> {
        if cosign_subject(&version).is_some_and(|subject| graph.contains(&subject)) {
            return Err(Error::InvalidInput(format!(
                "the artifact `{version}` contains the image it is named after"
            )));
        }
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
        let mut manifest = json!({ "root": graph.root().digest, "manifests": manifests });
        if !tags.is_empty() {
            manifest["tags"] = json!(tags);
        }
        Ok(Package {
            eco: Ecosystem::Oci,
            name: self.repository.clone(),
            version,
            files,
            manifest,
            workdir: Some(workdir),
            notes: Vec::new(),
        })
    }
}

impl Packager for OciPackager {
    fn ecosystem(&self) -> Ecosystem {
        Ecosystem::Oci
    }

    /// Reads the layout at `opts.path`, without what is attached to the image. Without
    /// `opts.version` the package is an untagged version, named after the digest of the root
    /// manifest; it then needs a manual tag, unless it is itself attached to an image.
    fn package(&self, opts: &PackageOptions) -> Result<Package, Error> {
        self.read(opts).map(|(_, _, package)| package)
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
