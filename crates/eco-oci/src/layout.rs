//! OCI image layouts: a directory, or a tar of one, with `oci-layout`, `index.json` and the
//! blobs under `blobs/sha256/`.
//!
//! A tar is not unpacked. Its members are listed once, without reading their contents, and
//! only the blobs of the chosen image are copied out, to file names made from their
//! digests, so that no name in the archive ever becomes a path.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

use serde_json::{json, Value};
use sreg_core::digest::{copy_hashed, sha256_file};
use sreg_core::{Error, Workdir};

use crate::graph::{
    damaged, parse_layout_index, Blob, Descriptor, Graph, IMAGE_TYPES, INDEX_TYPES,
    MAX_MANIFEST_BYTES,
};
use crate::referrer::{cosign_subject, fallback_subject};

const LAYOUT_FILE: &str = "oci-layout";
const INDEX_FILE: &str = "index.json";

/// The list of images `docker save` writes, with or without an OCI layout next to it.
const DOCKER_SAVE_FILE: &str = "manifest.json";

/// Largest `oci-layout` or `index.json` read into memory.
const MAX_JSON_BYTES: u64 = 4 * 1024 * 1024;

/// Annotations that name an image in `index.json`.
const REF_NAME: &str = "org.opencontainers.image.ref.name";
const IMAGE_NAME: &str = "io.containerd.image.name";

/// How to get a layout instead of a `docker save` archive.
const LAYOUT_HINT: &str = "create an OCI layout instead, for example with `docker buildx build \
     --output type=oci,dest=image.tar .` or `skopeo copy docker-daemon:<image>:<tag> \
     oci-archive:image.tar`";

fn invalid(message: String) -> Error {
    Error::InvalidInput(message)
}

/// An open image layout.
#[derive(Debug)]
pub struct Layout {
    path: PathBuf,
    /// The members of a tar; `None` for a directory.
    members: Option<BTreeMap<String, Member>>,
}

/// An artifact of a layout that is attached to an image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attached {
    /// Its manifest graph.
    pub graph: Graph,
    /// Digest of the manifest it is attached to.
    pub subject: String,
    /// The name of a legacy cosign artifact; `None` when the manifest has a `subject`.
    pub cosign_name: Option<String>,
}

/// What a manifest refers to, read without checking it.
#[derive(Debug, Default)]
struct Links {
    subject: Option<String>,
    children: Vec<Descriptor>,
}

#[derive(Debug, Clone, Copy)]
enum Member {
    File {
        offset: u64,
        size: u64,
    },
    /// A link or a special file; an error only if it is needed.
    Other,
}

impl Layout {
    /// Opens the directory or tar at `path` and checks that it is an image layout.
    pub fn open(path: &Path) -> Result<Self, Error> {
        let metadata = std::fs::metadata(path)
            .map_err(|err| invalid(format!("cannot read `{}`: {err}", path.display())))?;
        let members = if metadata.is_dir() {
            None
        } else if metadata.is_file() {
            Some(list_members(path)?)
        } else {
            return Err(invalid(format!(
                "`{}` is neither a directory nor a file",
                path.display()
            )));
        };
        let layout = Layout {
            path: path.to_path_buf(),
            members,
        };
        layout.check_marker()?;
        Ok(layout)
    }

    fn check_marker(&self) -> Result<(), Error> {
        let marker = self.read(LAYOUT_FILE, MAX_JSON_BYTES)?;
        let (Some(marker), true) = (marker, self.has(INDEX_FILE)?) else {
            if self.has(DOCKER_SAVE_FILE)? {
                return Err(invalid(format!(
                    "`{}` is a `docker save` archive without an OCI layout; its layers are not \
                     compressed and its digests are not the ones a registry serves; {LAYOUT_HINT}",
                    self.path.display()
                )));
            }
            return Err(invalid(format!(
                "`{}` is not an OCI image layout: it has no `{LAYOUT_FILE}` and `{INDEX_FILE}` at \
                 its top level",
                self.path.display()
            )));
        };
        let version = serde_json::from_slice::<Value>(&marker)
            .ok()
            .and_then(|value| Some(value.get("imageLayoutVersion")?.as_str()?.to_owned()));
        match version.as_deref() {
            Some("1.0.0") => Ok(()),
            _ => Err(invalid(format!(
                "`{}` has an unsupported OCI layout version ({}); expected 1.0.0",
                self.path.display(),
                version.as_deref().unwrap_or("none")
            ))),
        }
    }

    /// Refuses the layout `docker save` writes for an image of the classic image store
    /// when `blobs`, those of the chosen image, have uncompressed layers.
    pub fn check_compressed(&self, blobs: &[Blob]) -> Result<(), Error> {
        let uncompressed = blobs.iter().any(|blob| {
            matches!(
                blob.descriptor.media_type.as_str(),
                "application/vnd.oci.image.layer.v1.tar"
                    | "application/vnd.docker.image.rootfs.diff.tar"
            )
        });
        if uncompressed && self.has(DOCKER_SAVE_FILE)? {
            return Err(invalid(format!(
                "`{}` is a `docker save` archive with uncompressed layers; its digests are not \
                 the ones a registry serves; {LAYOUT_HINT}",
                self.path.display()
            )));
        }
        Ok(())
    }

    /// The entries of `index.json`.
    fn entries(&self) -> Result<Vec<Descriptor>, Error> {
        let index = self
            .read(INDEX_FILE, MAX_JSON_BYTES)?
            .ok_or_else(|| invalid(format!("the layout has no `{INDEX_FILE}`")))?;
        parse_layout_index(&index)
    }

    /// The artifacts of the layout attached to `image` or to each other, every one after the
    /// one it is attached to: manifests whose `subject` is a manifest of the image, and
    /// entries with the name cosign gives the artifacts of such a manifest.
    ///
    /// They are searched among the entries of `index.json` and of the index that lists the
    /// referrers of a digest under the tag `sha256-<hex>`. Platform manifests of the image
    /// belong to it, whatever `subject` they have.
    pub fn attached(&self, image: &Graph) -> Result<Vec<Attached>, Error> {
        let mut candidates: Vec<(Descriptor, Option<String>)> = Vec::new();
        for entry in self.entries()? {
            let tags: Vec<&str> = tags(&entry).collect();
            if let Some(name) = tags.iter().find(|tag| cosign_subject(tag).is_some()) {
                candidates.push((entry.clone(), Some((*name).to_owned())));
            } else if tags.iter().any(|tag| fallback_subject(tag).is_some()) {
                let listed = self.links(&entry)?.children;
                candidates.extend(listed.into_iter().map(|child| (child, None)));
            } else {
                candidates.push((entry, None));
            }
        }
        // An artifact with both a cosign name and a `subject` is published once, by name.
        candidates.sort_by_key(|(_, name)| name.is_none());

        let mut open = Vec::new();
        for (descriptor, name) in candidates {
            let subject = self.links(&descriptor)?.subject;
            let named = name.filter(|name| {
                let own = cosign_subject(name);
                subject.is_none() || subject == own
            });
            if let Some(subject) = named.as_deref().and_then(cosign_subject).or(subject) {
                open.push((descriptor, named, subject));
            }
        }

        let mut known: BTreeSet<String> =
            image.manifests.iter().map(|m| m.digest.clone()).collect();
        let mut names = BTreeSet::new();
        let mut found = Vec::new();
        // Every artifact can have some itself, such as the signature of an SBOM.
        while let Some(i) = open
            .iter()
            .position(|(.., subject)| known.contains(subject))
        {
            let (descriptor, cosign_name, subject) = open.remove(i);
            let new = match &cosign_name {
                Some(name) => names.insert(name.clone()),
                None => !known.contains(&descriptor.digest),
            };
            if !new {
                continue;
            }
            let graph = Graph::walk(&descriptor, |descriptor| self.read_manifest(descriptor))
                .map_err(|err| attached_error(&descriptor, &subject, err))?;
            known.extend(graph.manifests.iter().map(|m| m.digest.clone()));
            found.push(Attached {
                graph,
                subject,
                cosign_name,
            });
        }
        Ok(found)
    }

    /// What a manifest refers to; nothing when it is not in the layout or not readable as
    /// one, which matters only once it is to be published.
    fn links(&self, descriptor: &Descriptor) -> Result<Links, Error> {
        let known = [IMAGE_TYPES, INDEX_TYPES].concat();
        if !known.contains(&descriptor.media_type.as_str())
            || descriptor.size > MAX_MANIFEST_BYTES
            || self.size(&blob_name(descriptor))? != Some(descriptor.size)
        {
            return Ok(Links::default());
        }
        let bytes = self.read_manifest(descriptor)?;
        let value: Value = serde_json::from_slice(&bytes).unwrap_or_default();
        Ok(Links {
            subject: value["subject"]["digest"].as_str().map(str::to_owned),
            children: value["manifests"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|child| Descriptor::parse(child, "manifests").ok())
                .collect(),
        })
    }

    /// The entries that are images of their own: not the artifacts attached to others, and
    /// not the platform manifests of an index that is an entry, too.
    fn images<'a>(&self, entries: &[&'a Descriptor]) -> Result<Vec<&'a Descriptor>, Error> {
        let mut parts = BTreeSet::new();
        let mut images = Vec::new();
        for entry in entries {
            let Links { subject, children } = self.links(entry)?;
            let named = |tag| {
                cosign_subject(tag)
                    .or_else(|| fallback_subject(tag))
                    .is_some()
            };
            if subject.is_none() && !tags(entry).any(named) {
                images.push(*entry);
                parts.extend(children.into_iter().map(|child| child.digest));
            }
        }
        images.retain(|entry| !parts.contains(&entry.digest));
        Ok(images)
    }

    /// Chooses an image: the one named `wanted` (a reference name or a digest), or the
    /// only one of the layout, not counting what is attached to it.
    pub fn select(&self, wanted: Option<&str>) -> Result<Descriptor, Error> {
        let entries = self.entries()?;
        let matches = |entry: &&Descriptor| match wanted {
            None => true,
            Some(wanted) => entry.digest == wanted || names(entry).any(|name| name == wanted),
        };
        let mut found: Vec<&Descriptor> = Vec::new();
        for entry in entries.iter().filter(matches) {
            // An image with several tags is listed once for each of them.
            if !found.iter().any(|known| known.digest == entry.digest) {
                found.push(entry);
            }
        }
        if wanted.is_none() && found.len() > 1 {
            let images = self.images(&found)?;
            if !images.is_empty() {
                found = images;
            }
        }
        match (found.as_slice(), wanted) {
            ([one], _) => Ok((*one).clone()),
            ([], None) => Err(invalid("the layout contains no image".into())),
            ([], Some(wanted)) => Err(invalid(format!(
                "the layout has no image `{wanted}`; it has:{}",
                listing(&entries)
            ))),
            (_, None) => Err(invalid(format!(
                "the layout has several images; choose one by name or digest with --image:{}",
                listing(&entries)
            ))),
            (_, Some(wanted)) => Err(invalid(format!(
                "several images of the layout are named `{wanted}`; choose one by its digest \
                 with --image:{}",
                listing(&entries)
            ))),
        }
    }

    /// The content of a manifest; its digest is not checked here.
    pub fn read_manifest(&self, descriptor: &Descriptor) -> Result<Vec<u8>, Error> {
        self.read(&blob_name(descriptor), descriptor.size)?
            .ok_or_else(|| missing(descriptor, "manifest"))
    }

    /// Checks that every blob is there with the right size, without reading any.
    pub fn check_sizes(&self, blobs: &[Blob]) -> Result<(), Error> {
        for Blob { descriptor, role } in blobs {
            match self.size(&blob_name(descriptor))? {
                None => return Err(missing(descriptor, role.as_str())),
                Some(size) if size != descriptor.size => return Err(damaged(descriptor)),
                Some(_) => {}
            }
        }
        Ok(())
    }

    /// The path of a file with the content of a blob, whose digest is verified: the blob
    /// of a directory in place, the one of a tar copied to `workdir`.
    pub fn blob(&self, descriptor: &Descriptor, workdir: &Workdir) -> Result<PathBuf, Error> {
        let name = blob_name(descriptor);
        let (path, digest, size) = if self.members.is_none() {
            let path = self.path.join(name);
            let (digest, size) = sha256_file(&path)?;
            (path, digest, size)
        } else {
            let mut content = self
                .open_member(&name)?
                .ok_or_else(|| missing(descriptor, "blob"))?;
            let path = workdir.path().join(format!("sha256-{}", descriptor.hex()));
            let mut file = File::create(&path)?;
            let (digest, size) = copy_hashed(&mut content, &mut file)?;
            (path, digest, size)
        };
        if digest != descriptor.hex() || size != descriptor.size {
            return Err(damaged(descriptor));
        }
        Ok(path)
    }

    fn has(&self, name: &str) -> Result<bool, Error> {
        match &self.members {
            Some(members) => Ok(members.contains_key(name)),
            None => Ok(self.path.join(name).exists()),
        }
    }

    /// The size of a file of the layout, `None` when there is none.
    fn size(&self, name: &str) -> Result<Option<u64>, Error> {
        let Some(members) = &self.members else {
            return match std::fs::metadata(self.path.join(name)) {
                Ok(metadata) if metadata.is_file() => Ok(Some(metadata.len())),
                Ok(_) => Err(not_a_file(name)),
                Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
                Err(err) => Err(err.into()),
            };
        };
        match members.get(name) {
            None => Ok(None),
            Some(Member::File { size, .. }) => Ok(Some(*size)),
            Some(Member::Other) => Err(not_a_file(name)),
        }
    }

    fn open_member(&self, name: &str) -> Result<Option<Box<dyn Read>>, Error> {
        if self.size(name)?.is_none() {
            return Ok(None);
        }
        let member = self.members.as_ref().and_then(|members| members.get(name));
        Ok(Some(match member {
            Some(Member::File { offset, size }) => {
                let mut file = File::open(&self.path)?;
                file.seek(SeekFrom::Start(*offset))?;
                Box::new(file.take(*size))
            }
            _ => Box::new(File::open(self.path.join(name))?),
        }))
    }

    /// Reads a whole file of at most `limit` bytes.
    fn read(&self, name: &str, limit: u64) -> Result<Option<Vec<u8>>, Error> {
        let Some(content) = self.open_member(name)? else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        content.take(limit + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > limit {
            return Err(invalid(format!(
                "`{name}` of the layout is larger than the expected {limit} bytes"
            )));
        }
        Ok(Some(bytes))
    }
}

/// Writes `index.json` and `oci-layout` into `directory`; every entry is a root descriptor
/// and the reference name of it, if any.
pub(crate) fn write_index<'a>(
    directory: &Path,
    entries: impl Iterator<Item = (&'a Descriptor, Option<&'a str>)>,
) -> Result<(), Error> {
    let manifests: Vec<Value> = entries
        .map(|(root, name)| {
            let mut value = json!({
                "mediaType": root.media_type, "digest": root.digest, "size": root.size
            });
            if let Some(name) = name {
                value["annotations"] = json!({ REF_NAME: name });
            }
            value
        })
        .collect();
    let index = json!({ "schemaVersion": 2, "manifests": manifests });
    std::fs::write(directory.join(INDEX_FILE), serde_json::to_vec(&index)?)?;
    std::fs::write(
        directory.join(LAYOUT_FILE),
        br#"{"imageLayoutVersion":"1.0.0"}"#,
    )?;
    Ok(())
}

fn blob_name(descriptor: &Descriptor) -> String {
    format!("blobs/sha256/{}", descriptor.hex())
}

fn missing(descriptor: &Descriptor, role: &str) -> Error {
    invalid(format!(
        "the layout does not contain {} ({role}); it has to hold the complete image, with every \
         platform of a multi-platform one",
        descriptor.digest
    ))
}

fn not_a_file(name: &str) -> Error {
    invalid(format!("`{name}` of the layout is not a regular file"))
}

fn names(entry: &Descriptor) -> impl Iterator<Item = &str> {
    [REF_NAME, IMAGE_NAME]
        .into_iter()
        .filter_map(|key| entry.annotations.get(key).map(String::as_str))
}

/// The tags in the names of an entry, which may be complete references.
fn tags(entry: &Descriptor) -> impl Iterator<Item = &str> {
    names(entry).map(|name| name.rsplit_once(':').map_or(name, |(_, tag)| tag))
}

/// The error for an attached artifact that cannot be published.
pub(crate) fn attached_error(descriptor: &Descriptor, subject: &str, err: Error) -> Error {
    match err {
        Error::InvalidInput(message) => invalid(format!(
            "the artifact {} attached to {subject} cannot be published: {message}; pass \
             --no-referrers to publish the image alone",
            descriptor.digest
        )),
        other => other,
    }
}

/// The images of a layout, one per line.
fn listing(entries: &[Descriptor]) -> String {
    const SHOWN: usize = 20;
    let mut text = String::new();
    for entry in entries.iter().take(SHOWN) {
        let names: Vec<&str> = names(entry).collect();
        text.push_str(&format!("\n  {}", entry.digest));
        if !names.is_empty() {
            text.push_str(&format!(" ({})", names.join(", ")));
        }
    }
    if entries.len() > SHOWN {
        text.push_str(&format!("\n  … and {} more", entries.len() - SHOWN));
    }
    text
}

/// Lists the members of a tar by seeking from header to header.
fn list_members(path: &Path) -> Result<BTreeMap<String, Member>, Error> {
    let shown = path.display();
    let mut file = File::open(path)?;
    let mut magic = Vec::new();
    file.by_ref().take(6).read_to_end(&mut magic)?;
    file.rewind()?;
    let compressed: [&[u8]; 4] = [b"\x1f\x8b", b"\x28\xb5\x2f\xfd", b"\xfd7zXZ\0", b"BZh"];
    if compressed.iter().any(|prefix| magic.starts_with(prefix)) {
        return Err(invalid(format!(
            "`{shown}` is compressed; decompress it to a plain tar first (the layers inside \
             stay compressed)"
        )));
    }

    let unreadable =
        |err: std::io::Error| invalid(format!("`{shown}` is not a readable tar archive: {err}"));
    let mut members = BTreeMap::new();
    let mut archive = tar::Archive::new(file);
    for entry in archive.entries_with_seek().map_err(unreadable)? {
        let entry = entry.map_err(unreadable)?;
        let name = member_name(&entry.path_bytes())?;
        let kind = entry.header().entry_type();
        if kind.is_dir() || name.is_empty() {
            continue;
        }
        let member = if kind.is_file() || kind.is_contiguous() {
            Member::File {
                offset: entry.raw_file_position(),
                size: entry.size(),
            }
        } else {
            Member::Other
        };
        // As when unpacking, a later member replaces an earlier one of the same name.
        members.insert(name, member);
    }
    Ok(members)
}

/// The path of a member with `/` between its components and without `.`. A path that is
/// absolute or climbs out of the archive is an error, even though nothing is unpacked: no
/// tool that writes layouts makes one.
fn member_name(raw: &[u8]) -> Result<String, Error> {
    let refused = || {
        invalid(format!(
            "the archive contains the unsafe path `{}`",
            String::from_utf8_lossy(raw).escape_debug()
        ))
    };
    let text = std::str::from_utf8(raw).map_err(|_| refused())?;
    if text.contains(['\\', '\0']) {
        return Err(refused());
    }
    let mut parts = Vec::new();
    for component in Path::new(text).components() {
        match component {
            Component::Normal(part) => parts.push(part.to_str().ok_or_else(refused)?),
            Component::CurDir => {}
            _ => return Err(refused()),
        }
    }
    Ok(parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn member_names_are_normalised_and_never_climb() {
        assert_eq!(
            member_name(b"./blobs/./sha256/ab").unwrap(),
            "blobs/sha256/ab"
        );
        assert_eq!(member_name(b"./").unwrap(), "");
        for name in [
            &b"../index.json"[..],
            b"blobs/../../x",
            b"/etc/passwd",
            b"blobs\\..\\x",
            b"\xff",
        ] {
            assert!(member_name(name).is_err(), "{name:?}");
        }
    }
}
