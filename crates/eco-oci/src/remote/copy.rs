//! Copies an image with everything attached to it from another registry into an OCI layout
//! in a temporary directory, from which it is published like any other.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

use serde_json::{json, Value};
use sreg_core::{Error, Workdir};
use tokio::task::JoinSet;

use super::{Platform, RemoteRegistry};
use crate::graph::{
    platform_name, Descriptor, Graph, Role, INDEX_TYPES, MAX_MANIFESTS, MAX_MANIFEST_BYTES,
};
use crate::layout::attached_error;
use crate::referrer::cosign_names;

/// What to copy besides the image, and how.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopyOptions {
    /// Look for the artifacts attached to the image.
    pub referrers: bool,
    /// Blobs downloaded at the same time.
    pub parallel: usize,
}

/// What a copy is doing, for progress output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyEvent<'a> {
    /// All manifests are read and the downloads start.
    Downloading {
        /// Blobs to download.
        blobs: usize,
        /// Their size in bytes.
        bytes: u64,
        /// Artifacts attached to the image.
        referrers: usize,
    },
    /// A blob was downloaded.
    Downloaded {
        /// The blob.
        blob: &'a Descriptor,
        /// Blobs downloaded so far.
        done: usize,
        /// Blobs to download.
        total: usize,
    },
}

/// An image in another registry whose manifests have been read.
#[derive(Debug)]
pub struct RemoteImage {
    registry: RemoteRegistry,
    graph: Graph,
}

/// A copied image: an OCI layout, deleted with the last clone of its directory.
#[derive(Debug, Clone)]
pub struct LocalImage {
    /// The layout.
    pub layout: Workdir,
    /// Digest of the image in it.
    pub digest: String,
}

/// The platform manifests an index lists; empty for any other manifest.
fn children(root: &Descriptor, bytes: &[u8]) -> Result<Vec<Descriptor>, Error> {
    if !INDEX_TYPES.contains(&root.media_type.as_str()) {
        return Ok(Vec::new());
    }
    let value: Value = serde_json::from_slice(bytes).unwrap_or_default();
    Descriptor::parse_list(
        value.get("manifests"),
        &format!("manifest {}: manifests", root.digest),
    )
}

/// The error for a platform the image does not have.
fn not_available(platform: &Platform, has: &[String]) -> Error {
    Error::InvalidInput(format!(
        "the image is not available for {platform}; it has: {}",
        has.join(", ")
    ))
}

/// Chooses the entry of an index for a platform.
fn choose<'a>(entries: &'a [Descriptor], platform: &Platform) -> Result<&'a Descriptor, Error> {
    let mut found: Vec<&Descriptor> = Vec::new();
    for entry in entries {
        let name = entry.platform.as_deref();
        if name.is_some_and(|name| platform.matches(name))
            && !found.iter().any(|known| known.digest == entry.digest)
        {
            found.push(entry);
        }
    }
    match found.as_slice() {
        [one] => Ok(one),
        [] => {
            let all: Vec<String> = entries
                .iter()
                .filter_map(|entry| entry.platform.clone())
                .filter(|name| !name.starts_with("unknown/"))
                .collect();
            Err(not_available(platform, &all))
        }
        several => {
            let list: String = several
                .iter()
                .map(|entry| {
                    let name = entry.platform.as_deref().unwrap_or_default();
                    format!("\n  {} ({name})", entry.digest)
                })
                .collect();
            Err(Error::InvalidInput(format!(
                "the image has several manifests for {platform}; name the variant, or copy one by \
                 its digest (<repository>@<digest>):{list}"
            )))
        }
    }
}

impl RemoteRegistry {
    /// Reads the manifests of the image a tag or digest names, or only the one of
    /// `platform`.
    pub async fn image(
        self,
        reference: &str,
        platform: Option<&Platform>,
    ) -> Result<RemoteImage, Error> {
        let missing = |name: &str| self.error(format!("{} has no image `{name}`", self.repository));
        let (root, bytes) = self
            .manifest(reference)
            .await?
            .ok_or_else(|| missing(reference))?;
        let graph = match platform {
            Some(platform) if INDEX_TYPES.contains(&root.media_type.as_str()) => {
                // Only the chosen manifest is read: some registries count every one.
                let entries = children(&root, &bytes)?;
                let digest = &choose(&entries, platform)?.digest;
                self.graph(digest).await?.ok_or_else(|| missing(digest))?
            }
            _ => {
                let graph = self.graph_of(root, bytes).await?;
                if let Some(platform) = platform {
                    self.check_platform(&graph, platform).await?;
                }
                graph
            }
        };
        Ok(RemoteImage {
            registry: self,
            graph,
        })
    }

    async fn graph(&self, reference: &str) -> Result<Option<Graph>, Error> {
        match self.manifest(reference).await? {
            Some((root, bytes)) => self.graph_of(root, bytes).await.map(Some),
            None => Ok(None),
        }
    }

    /// The graph of a manifest; for an index its platform manifests are read.
    async fn graph_of(&self, root: Descriptor, bytes: Vec<u8>) -> Result<Graph, Error> {
        let children = children(&root, &bytes)?;
        let mut manifests = BTreeMap::from([(root.digest.clone(), bytes)]);
        for child in &children {
            // The walk refuses these, and too many, without reading them.
            let refused = INDEX_TYPES.contains(&child.media_type.as_str())
                || child.size > MAX_MANIFEST_BYTES
                || manifests.len() > MAX_MANIFESTS;
            if refused || manifests.contains_key(&child.digest) {
                continue;
            }
            let (_, bytes) = self.manifest(&child.digest).await?.ok_or_else(|| {
                self.error(format!(
                    "{} does not contain {}, a part of the image",
                    self.repository, child.digest
                ))
            })?;
            manifests.insert(child.digest.clone(), bytes);
        }
        Graph::walk(&root, |descriptor| {
            manifests
                .get(&descriptor.digest)
                .cloned()
                .ok_or_else(|| self.error(format!("manifest {} was not read", descriptor.digest)))
        })
    }

    /// Checks that an image without an index is for the platform.
    async fn check_platform(&self, graph: &Graph, platform: &Platform) -> Result<(), Error> {
        match self.own_platform(graph).await? {
            Some(own) if platform.matches(&own) => Ok(()),
            Some(own) => Err(not_available(platform, &[own])),
            None => Err(Error::InvalidInput(
                "the image does not say for which platform it is; copy it without --platform"
                    .into(),
            )),
        }
    }

    /// The platform an image without an index states in its configuration.
    async fn own_platform(&self, graph: &Graph) -> Result<Option<String>, Error> {
        let Some(config) = graph.config().filter(|c| c.size <= MAX_MANIFEST_BYTES) else {
            return Ok(None);
        };
        let directory = Workdir::new()?;
        let path = directory.path().join("config");
        self.download(config, &path).await?;
        let config: Value = serde_json::from_slice(&std::fs::read(path)?).unwrap_or_default();
        Ok(platform_name(&config))
    }
}

/// An entry of the `index.json` to write.
struct Entry {
    graph: Graph,
    name: Option<String>,
}

impl RemoteImage {
    /// The digest the image names as its `subject`, when it is itself attached to another.
    pub fn subject(&self) -> Option<&str> {
        self.graph.subject()
    }

    /// The digest of the image.
    pub fn digest(&self) -> &str {
        &self.graph.root().digest
    }

    /// Downloads the image into an OCI layout. Every blob is verified and downloaded once.
    pub async fn copy(
        self,
        options: CopyOptions,
        progress: &mut dyn FnMut(CopyEvent<'_>),
    ) -> Result<LocalImage, Error> {
        let digest = self.digest().to_owned();
        let mut entries = vec![Entry {
            graph: self.graph,
            name: None,
        }];
        if options.referrers {
            self.registry.find_attached(&mut entries).await?;
        }

        let layout = Workdir::new()?;
        let directory = layout.path().join("blobs").join("sha256");
        std::fs::create_dir_all(&directory)?;
        let mut blobs: BTreeMap<&str, &Descriptor> = BTreeMap::new();
        for graph in entries.iter().map(|entry| &entry.graph) {
            for manifest in &graph.manifests {
                let name = manifest.digest.trim_start_matches("sha256:");
                std::fs::write(directory.join(name), &manifest.bytes)?;
            }
            let content = graph.blobs.iter().filter(|b| b.role != Role::Manifest);
            blobs.extend(content.map(|blob| (blob.descriptor.hex(), &blob.descriptor)));
        }
        let blobs: Vec<&Descriptor> = blobs.into_values().collect();
        progress(CopyEvent::Downloading {
            blobs: blobs.len(),
            bytes: blobs.iter().map(|blob| blob.size).sum(),
            referrers: entries.len() - 1,
        });
        self.registry
            .download_all(&blobs, &directory, options.parallel.max(1), progress)
            .await?;
        write_index(layout.path(), &entries)?;
        Ok(LocalImage { layout, digest })
    }
}

impl RemoteRegistry {
    /// Adds what is attached to the first entry, and to what is found, to `entries`.
    async fn find_attached(&self, entries: &mut Vec<Entry>) -> Result<(), Error> {
        let digests = |graph: &Graph| -> Vec<String> {
            graph.manifests.iter().map(|m| m.digest.clone()).collect()
        };
        let mut known = BTreeSet::new();
        let mut open = VecDeque::from(digests(&entries[0].graph));
        while let Some(subject) = open.pop_front() {
            if !known.insert(subject.clone()) {
                continue;
            }
            for name in cosign_names(&subject) {
                if !self.has_tag(&name).await? {
                    continue;
                }
                if let Some(graph) = self.graph(&name).await? {
                    open.extend(digests(&graph));
                    entries.push(Entry {
                        graph,
                        name: Some(name),
                    });
                }
            }
            for descriptor in self.referrers(&subject).await? {
                let listed = entries.iter().map(|entry| entry.graph.root());
                if listed.into_iter().any(|m| m.digest == descriptor.digest) {
                    continue;
                }
                let graph = self
                    .graph(&descriptor.digest)
                    .await
                    .map_err(|err| attached_error(&descriptor, &subject, err))?;
                // The list of a fallback tag can be out of date.
                let Some(graph) = graph.filter(|g| g.subject() == Some(subject.as_str())) else {
                    tracing::warn!(
                        "{} is listed as attached to {subject}, but it is not; skipping it",
                        descriptor.digest
                    );
                    continue;
                };
                open.extend(digests(&graph));
                entries.push(Entry { graph, name: None });
            }
        }
        Ok(())
    }

    async fn download_all(
        &self,
        blobs: &[&Descriptor],
        directory: &Path,
        parallel: usize,
        progress: &mut dyn FnMut(CopyEvent<'_>),
    ) -> Result<(), Error> {
        let mut waiting = blobs.iter().enumerate();
        // Dropping the set, on an error, aborts what still runs.
        let mut running = JoinSet::new();
        let mut done = 0;
        loop {
            while running.len() < parallel {
                let Some((index, blob)) = waiting.next() else {
                    break;
                };
                let registry = self.clone();
                let blob = Descriptor::clone(blob);
                let path = directory.join(blob.hex());
                running.spawn(async move {
                    let result = registry.download(&blob, &path).await;
                    result.map(|()| index)
                });
            }
            let Some(joined) = running.join_next().await else {
                return Ok(());
            };
            let index = joined.map_err(std::io::Error::other)??;
            done += 1;
            progress(CopyEvent::Downloaded {
                blob: blobs[index],
                done,
                total: blobs.len(),
            });
        }
    }
}

fn write_index(layout: &Path, entries: &[Entry]) -> Result<(), Error> {
    let manifests: Vec<Value> = entries
        .iter()
        .map(|entry| {
            let root = &entry.graph.blobs[0].descriptor;
            let mut value = json!({
                "mediaType": root.media_type, "digest": root.digest, "size": root.size
            });
            if let Some(name) = &entry.name {
                value["annotations"] = json!({ "org.opencontainers.image.ref.name": name });
            }
            value
        })
        .collect();
    let index = json!({ "schemaVersion": 2, "manifests": manifests });
    std::fs::write(layout.join("index.json"), serde_json::to_vec(&index)?)?;
    std::fs::write(
        layout.join("oci-layout"),
        br#"{"imageLayoutVersion":"1.0.0"}"#,
    )?;
    Ok(())
}
