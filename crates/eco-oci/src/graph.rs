//! The manifest graph of an image: the root manifest, for an index its platform manifests,
//! and the configs and layers they name. The walk applies the rules of the registry
//! (`docs/api.md` 6.4), so that a refusal comes before any blob is hashed or uploaded.

use std::collections::BTreeMap;

use serde_json::{Map, Value};
use sreg_core::digest::sha256_hex;
use sreg_core::Error;

use crate::name::is_digest;

/// Most files (blobs, manifests included) of one version.
pub const MAX_FILES: usize = 512;

/// Most manifests of one version.
pub const MAX_MANIFESTS: usize = 64;

/// Largest manifest read into memory. All of them travel in one request of 4 MiB, encoded
/// as base64, so none can be larger.
pub const MAX_MANIFEST_BYTES: u64 = 3 * 1024 * 1024;

pub(crate) const IMAGE_TYPES: [&str; 2] = [
    "application/vnd.oci.image.manifest.v1+json",
    "application/vnd.docker.distribution.manifest.v2+json",
];
pub(crate) const INDEX_TYPES: [&str; 2] = [
    "application/vnd.oci.image.index.v1+json",
    "application/vnd.docker.distribution.manifest.list.v2+json",
];

fn invalid(message: String) -> Error {
    Error::InvalidInput(message)
}

/// What a blob is in the graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// The root manifest or a platform manifest.
    Manifest,
    /// The config of a manifest.
    Config,
    /// A layer of a manifest.
    Layer,
}

impl Role {
    /// The `role` of the file in the API.
    pub const fn as_str(self) -> &'static str {
        match self {
            Role::Manifest => "manifest",
            Role::Config => "config",
            Role::Layer => "layer",
        }
    }
}

/// A reference to content, as indexes and manifests contain them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Descriptor {
    /// `sha256:<hex>`.
    pub digest: String,
    /// Media type of the content.
    pub media_type: String,
    /// Size of the content in bytes.
    pub size: u64,
    /// `<os>/<architecture>[/<variant>]`, if the entry of an index says so.
    pub platform: Option<String>,
    /// Annotations of the reference.
    pub annotations: BTreeMap<String, String>,
}

impl Descriptor {
    /// The digest without its algorithm.
    pub fn hex(&self) -> &str {
        self.digest.trim_start_matches("sha256:")
    }

    /// Reads a descriptor; `at` says where it is, for the messages.
    pub fn parse(value: &Value, at: &str) -> Result<Self, Error> {
        let object = value
            .as_object()
            .ok_or_else(|| invalid(format!("{at} is not a descriptor")))?;
        let text = |key: &str| object.get(key).and_then(Value::as_str);
        let digest = text("digest").ok_or_else(|| invalid(format!("{at} has no `digest`")))?;
        if !is_digest(digest) {
            return Err(invalid(format!(
                "{at} has the digest `{digest}`; the registry accepts only sha256 digests"
            )));
        }
        let media_type = text("mediaType")
            .filter(|media_type| !media_type.is_empty())
            .ok_or_else(|| invalid(format!("{at} ({digest}) has no `mediaType`")))?;
        let size = object
            .get("size")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid(format!("{at} ({digest}) has no valid `size`")))?;
        if defined(object, "urls").is_some_and(|urls| urls.as_array().is_none_or(|u| !u.is_empty()))
        {
            return Err(invalid(format!(
                "{at} ({digest}) is a foreign layer, whose content is at other `urls`; the \
                 registry serves only images it holds completely"
            )));
        }
        let platform = match defined(object, "platform") {
            None => None,
            Some(platform) => Some(platform_name(platform).ok_or_else(|| {
                invalid(format!(
                    "{at} ({digest}) has a `platform` without `os` or `architecture`"
                ))
            })?),
        };
        Ok(Descriptor {
            digest: digest.to_owned(),
            media_type: media_type.to_owned(),
            size,
            platform,
            annotations: parse_annotations(object, at)?,
        })
    }

    pub(crate) fn parse_list(value: Option<&Value>, at: &str) -> Result<Vec<Self>, Error> {
        value
            .and_then(Value::as_array)
            .ok_or_else(|| invalid(format!("{at} is not a list")))?
            .iter()
            .enumerate()
            .map(|(i, item)| Descriptor::parse(item, &format!("{at}[{i}]")))
            .collect()
    }
}

/// `<os>/<architecture>[/<variant>]` of a `platform` or an image configuration.
pub(crate) fn platform_name(value: &Value) -> Option<String> {
    let text = |key: &str| value.get(key).and_then(Value::as_str);
    let mut name = format!("{}/{}", text("os")?, text("architecture")?);
    if let Some(variant) = text("variant").filter(|variant| !variant.is_empty()) {
        name.push('/');
        name.push_str(variant);
    }
    Some(name)
}

/// The value of a field that is neither absent nor `null`.
fn defined<'a>(object: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    object.get(key).filter(|value| !value.is_null())
}

fn parse_annotations(
    object: &Map<String, Value>,
    at: &str,
) -> Result<BTreeMap<String, String>, Error> {
    let Some(value) = defined(object, "annotations") else {
        return Ok(BTreeMap::new());
    };
    value
        .as_object()
        .and_then(|entries| {
            entries
                .iter()
                .map(|(key, value)| Some((key.clone(), value.as_str()?.to_owned())))
                .collect()
        })
        .ok_or_else(|| invalid(format!("{at} has `annotations` that are not strings")))
}

/// The entries of the `index.json` of a layout.
pub fn parse_layout_index(bytes: &[u8]) -> Result<Vec<Descriptor>, Error> {
    let value: Value = serde_json::from_slice(bytes)
        .map_err(|err| invalid(format!("the index.json of the layout is not JSON: {err}")))?;
    Descriptor::parse_list(value.get("manifests"), "index.json: manifests")
}

/// A manifest of the graph with its exact bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    /// `sha256:<hex>`.
    pub digest: String,
    /// Its media type.
    pub media_type: String,
    /// The bytes as they are stored.
    pub bytes: Vec<u8>,
    is_index: bool,
    /// The platform manifests of an index.
    children: Vec<Descriptor>,
    config: Option<Descriptor>,
    layers: Vec<Descriptor>,
    subject: Option<String>,
}

impl Manifest {
    /// Checks the bytes of the manifest `descriptor` refers to and reads them.
    fn parse(descriptor: &Descriptor, bytes: Vec<u8>) -> Result<Self, Error> {
        let Descriptor {
            digest, media_type, ..
        } = descriptor;
        let is_index = INDEX_TYPES.contains(&media_type.as_str());
        if !is_index && !IMAGE_TYPES.contains(&media_type.as_str()) {
            return Err(invalid(format!(
                "manifest {digest} has the media type `{media_type}`; the registry accepts \
                 {}, {}, {} and {}",
                IMAGE_TYPES[0], INDEX_TYPES[0], IMAGE_TYPES[1], INDEX_TYPES[1]
            )));
        }
        if bytes.len() as u64 != descriptor.size
            || format!("sha256:{}", sha256_hex(&bytes)) != *digest
        {
            return Err(damaged(descriptor));
        }
        let at = format!("manifest {digest}");
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|err| invalid(format!("{at} is not JSON: {err}")))?;
        let object = value
            .as_object()
            .ok_or_else(|| invalid(format!("{at} is not a JSON object")))?;
        if object.get("schemaVersion").and_then(Value::as_u64) != Some(2) {
            return Err(invalid(format!("{at} does not have `schemaVersion` 2")));
        }
        if object
            .get("mediaType")
            .is_some_and(|own| own.as_str() != Some(media_type))
        {
            return Err(invalid(format!(
                "{at} has another `mediaType` than the reference to it (`{media_type}`)"
            )));
        }
        let foreign: &[&str] = if is_index {
            &["config", "layers", "fsLayers"]
        } else {
            &["manifests", "fsLayers"]
        };
        if let Some(field) = foreign.iter().find(|field| object.contains_key(**field)) {
            return Err(invalid(format!(
                "{at} is `{media_type}` and must not have `{field}`"
            )));
        }
        if object
            .get("artifactType")
            .is_some_and(|value| !value.is_string())
        {
            return Err(invalid(format!("{at} has an invalid `artifactType`")));
        }
        parse_annotations(object, &at)?;
        let subject = defined(object, "subject")
            .map(|value| Descriptor::parse(value, &format!("{at}: subject")))
            .transpose()?
            .map(|subject| subject.digest);

        let (children, config, layers) = if is_index {
            let children =
                Descriptor::parse_list(object.get("manifests"), &format!("{at}: manifests"))?;
            (children, None, Vec::new())
        } else {
            let config = object.get("config").unwrap_or(&Value::Null);
            let config = Descriptor::parse(config, &format!("{at}: config"))?;
            let layers = Descriptor::parse_list(object.get("layers"), &format!("{at}: layers"))?;
            (Vec::new(), Some(config), layers)
        };
        Ok(Manifest {
            digest: digest.clone(),
            media_type: media_type.clone(),
            bytes,
            is_index,
            children,
            config,
            layers,
            subject,
        })
    }
}

/// The error for content that is not what its descriptor says.
pub(crate) fn damaged(descriptor: &Descriptor) -> Error {
    invalid(format!(
        "the content of {} in the layout does not have this digest and the size of {} bytes; \
         the layout is damaged",
        descriptor.digest, descriptor.size
    ))
}

/// A blob of the graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blob {
    /// The first reference to it.
    pub descriptor: Descriptor,
    /// Its role; a manifest is one wherever else it is referred to.
    pub role: Role,
}

/// A complete graph within the limits of the registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Graph {
    /// The manifests, the root first.
    pub manifests: Vec<Manifest>,
    /// Every blob once, manifests included, the root first.
    pub blobs: Vec<Blob>,
}

impl Graph {
    /// Walks the graph from `root`. `read` returns the bytes of a manifest.
    pub fn walk(
        root: &Descriptor,
        mut read: impl FnMut(&Descriptor) -> Result<Vec<u8>, Error>,
    ) -> Result<Self, Error> {
        let mut load = |descriptor: &Descriptor| {
            if descriptor.size > MAX_MANIFEST_BYTES {
                return Err(invalid(format!(
                    "manifest {} is {} bytes; the manifests of a version have to fit into one \
                     request of 4 MiB",
                    descriptor.digest, descriptor.size
                )));
            }
            Manifest::parse(descriptor, read(descriptor)?)
        };
        let mut graph = Graph {
            manifests: vec![load(root)?],
            blobs: Vec::new(),
        };
        let mut known: BTreeMap<String, usize> = BTreeMap::new();
        graph.add(&mut known, root, Role::Manifest)?;

        for entry in graph.manifests[0].children.clone() {
            if INDEX_TYPES.contains(&entry.media_type.as_str()) {
                return Err(invalid(format!(
                    "the index contains another index ({}); the registry accepts an index of \
                     image manifests only",
                    entry.digest
                )));
            }
            graph.add(&mut known, &entry, Role::Manifest)?;
            match graph.manifests.iter().find(|m| m.digest == entry.digest) {
                Some(seen) if seen.media_type != entry.media_type => {
                    return Err(invalid(format!(
                        "the index names manifest {} with two media types",
                        entry.digest
                    )))
                }
                Some(_) => {}
                None => graph.manifests.push(load(&entry)?),
            }
            if graph.manifests.len() > MAX_MANIFESTS {
                return Err(invalid(format!(
                    "the image has more than {MAX_MANIFESTS} manifests, the limit of one version"
                )));
            }
        }
        for i in 0..graph.manifests.len() {
            let manifest = &graph.manifests[i];
            let config = manifest.config.clone();
            let layers = manifest.layers.clone();
            if let Some(config) = config {
                graph.add(&mut known, &config, Role::Config)?;
            }
            for layer in layers {
                graph.add(&mut known, &layer, Role::Layer)?;
            }
        }
        Ok(graph)
    }

    fn add(
        &mut self,
        known: &mut BTreeMap<String, usize>,
        descriptor: &Descriptor,
        role: Role,
    ) -> Result<(), Error> {
        if let Some(index) = known.get(&descriptor.digest) {
            let size = self.blobs[*index].descriptor.size;
            if size != descriptor.size {
                return Err(invalid(format!(
                    "the image refers to {} with two sizes, {size} and {} bytes",
                    descriptor.digest, descriptor.size
                )));
            }
            return Ok(());
        }
        if descriptor.size == 0 {
            return Err(invalid(format!(
                "{} ({}) is empty; the registry does not store empty files",
                descriptor.digest,
                role.as_str()
            )));
        }
        if self.blobs.len() == MAX_FILES {
            return Err(invalid(format!(
                "the image has more than {MAX_FILES} blobs (manifests, configs and layers), \
                 the limit of one version"
            )));
        }
        known.insert(descriptor.digest.clone(), self.blobs.len());
        self.blobs.push(Blob {
            descriptor: descriptor.clone(),
            role,
        });
        Ok(())
    }

    /// The configuration of an image of one platform.
    pub(crate) fn config(&self) -> Option<&Descriptor> {
        self.root().config.as_ref()
    }

    /// The root manifest.
    pub fn root(&self) -> &Manifest {
        &self.manifests[0]
    }

    /// Whether a manifest of the graph has this digest.
    pub fn contains(&self, digest: &str) -> bool {
        self.manifests.iter().any(|m| m.digest == digest)
    }

    /// The digest the root manifest names as its `subject`. Only the root counts: a platform
    /// manifest with one, such as an attestation of Buildx, is a part of its index.
    pub fn subject(&self) -> Option<&str> {
        self.root().subject.as_deref()
    }

    /// Whether the root is an index.
    pub fn is_index(&self) -> bool {
        self.root().is_index
    }
}
