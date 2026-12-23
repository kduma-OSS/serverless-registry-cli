//! Helm charts as OCI artifacts, byte for byte as `helm push` stores them: the archive as
//! the only layer (and its provenance file as a second one), the metadata of `Chart.yaml`
//! as the config, and annotations derived from it.

mod ignore;
mod metadata;

use std::fs::File;
use std::io::{BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use flate2::read::MultiGzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::Serialize;
use sreg_core::digest::{sha256_file, sha256_hex};
use sreg_core::{Error, Workdir};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::graph::{Descriptor, IMAGE_TYPES};
use crate::layout::write_index;
use crate::name::is_semver_like;
use ignore::IgnoreRules;
use metadata::{go_json, Metadata};

const CONFIG_TYPE: &str = "application/vnd.cncf.helm.config.v1+json";
const CHART_TYPE: &str = "application/vnd.cncf.helm.chart.content.v1.tar+gzip";
const PROVENANCE_TYPE: &str = "application/vnd.cncf.helm.chart.provenance.v1.prov";

const CHART_FILE: &str = "Chart.yaml";
/// Where charts of `apiVersion: v1` list their dependencies.
const REQUIREMENTS_FILE: &str = "requirements.yaml";
const IGNORE_FILE: &str = ".helmignore";

/// Largest metadata file read into memory.
const MAX_METADATA_BYTES: u64 = 1024 * 1024;

/// Largest unpacked chart, the limit of Helm.
const MAX_UNPACKED_BYTES: u64 = 100 * 1024 * 1024;

fn invalid(message: String) -> Error {
    Error::InvalidInput(message)
}

/// A chart as an OCI layout in a temporary directory.
#[derive(Debug, Clone)]
pub struct Chart {
    /// The layout; it is deleted with the last clone.
    pub layout: Workdir,
    /// Digest of the manifest.
    pub digest: String,
    /// Name of the chart, the last part of its repository.
    pub name: String,
    /// The version as a tag: that of the chart with `_` instead of `+`, as Helm writes it.
    pub version: String,
}

impl Chart {
    /// Reads the archive (`.tgz`) or the directory of a chart.
    ///
    /// An archive is stored as it is, and with the provenance file next to it, if there is
    /// one. A directory is packed first, always to the same bytes for the same files.
    pub fn open(path: &Path) -> Result<Self, Error> {
        let kind = std::fs::metadata(path)
            .map_err(|err| invalid(format!("cannot read `{}`: {err}", path.display())))?;
        let layout = Workdir::new()?;
        let packed = layout.path().join("chart.tgz");
        let (archive, created) = if kind.is_dir() {
            pack(path, &packed)?;
            (packed.as_path(), None)
        } else {
            // Helm: "The time the chart was created is the time the archive was modified."
            (path, Some(timestamp(kind.modified()?)?))
        };
        let metadata = read_archive(archive)?;
        let version = metadata.version.replacen('+', "_", 1);
        // `_` in the chart's own version could not be told from a `+` any more.
        if metadata.version.contains('_') || !is_semver_like(&version) {
            return Err(invalid(format!(
                "the version `{}` of the chart is not a semantic version such as 1.4.2",
                metadata.version
            )));
        }

        let blobs = Blobs::new(layout.path())?;
        let config = blobs.bytes(CONFIG_TYPE, go_json(&metadata)?.as_bytes())?;
        let mut layers = vec![blobs.file(CHART_TYPE, archive)?];
        let provenance = provenance_path(path);
        if created.is_some() && provenance.is_file() {
            layers.push(blobs.file(PROVENANCE_TYPE, &provenance)?);
        }
        layers.sort_by(|a, b| a.digest.cmp(&b.digest));
        let manifest = go_json(&Manifest {
            schema_version: 2,
            config: Entry::from(&config),
            layers: layers.iter().map(Entry::from).collect(),
            annotations: metadata.oci_annotations(created.as_deref()),
        })?;
        let root = blobs.bytes(IMAGE_TYPES[0], manifest.as_bytes())?;
        write_index(layout.path(), std::iter::once((&root, None)))?;
        Ok(Chart {
            layout,
            digest: root.digest,
            name: metadata.name,
            version,
        })
    }
}

/// The manifest with the fields in the order of Helm, which writes no `mediaType`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Manifest<'a> {
    schema_version: u8,
    config: Entry<'a>,
    layers: Vec<Entry<'a>>,
    annotations: std::collections::BTreeMap<String, String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Entry<'a> {
    media_type: &'a str,
    digest: &'a str,
    size: u64,
}

impl<'a> From<&'a Descriptor> for Entry<'a> {
    fn from(descriptor: &'a Descriptor) -> Self {
        Entry {
            media_type: &descriptor.media_type,
            digest: &descriptor.digest,
            size: descriptor.size,
        }
    }
}

/// The blobs of the layout being written.
struct Blobs(PathBuf);

impl Blobs {
    fn new(layout: &Path) -> Result<Self, Error> {
        let directory = layout.join("blobs").join("sha256");
        std::fs::create_dir_all(&directory)?;
        Ok(Blobs(directory))
    }

    fn bytes(&self, media_type: &str, bytes: &[u8]) -> Result<Descriptor, Error> {
        let hex = sha256_hex(bytes);
        std::fs::write(self.0.join(&hex), bytes)?;
        Ok(descriptor(media_type, &hex, bytes.len() as u64))
    }

    fn file(&self, media_type: &str, path: &Path) -> Result<Descriptor, Error> {
        let (hex, size) = sha256_file(path)?;
        std::fs::copy(path, self.0.join(&hex))?;
        Ok(descriptor(media_type, &hex, size))
    }
}

fn descriptor(media_type: &str, hex: &str, size: u64) -> Descriptor {
    Descriptor {
        digest: format!("sha256:{hex}"),
        media_type: media_type.to_owned(),
        size,
        platform: None,
        annotations: Default::default(),
    }
}

/// `<archive>.prov`, where `helm package --sign` writes it.
fn provenance_path(archive: &Path) -> PathBuf {
    let mut path = archive.as_os_str().to_owned();
    path.push(".prov");
    PathBuf::from(path)
}

fn timestamp(time: SystemTime) -> Result<String, Error> {
    let time = OffsetDateTime::from(time);
    time.replace_nanosecond(0)
        .ok()
        .and_then(|time| time.format(&Rfc3339).ok())
        .ok_or_else(|| invalid("the archive has an invalid modification time".into()))
}

/// Reads the metadata of a chart from its archive, in which everything is in one directory.
fn read_archive(path: &Path) -> Result<Metadata, Error> {
    let shown = path.display();
    let unreadable = |err: std::io::Error| {
        invalid(format!(
            "`{shown}` is not a readable chart archive (.tgz): {err}"
        ))
    };
    let unpacked = MultiGzDecoder::new(BufReader::new(File::open(path)?));
    let mut archive = tar::Archive::new(unpacked.take(MAX_UNPACKED_BYTES));
    let mut chart = None;
    let mut requirements = None;
    for entry in archive.entries().map_err(unreadable)? {
        let mut entry = entry.map_err(unreadable)?;
        let name = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
        let target = match name.split('/').collect::<Vec<_>>().as_slice() {
            [_, CHART_FILE] => &mut chart,
            [_, REQUIREMENTS_FILE] => &mut requirements,
            _ => continue,
        };
        if entry.size() > MAX_METADATA_BYTES {
            return Err(invalid(format!("`{name}` in `{shown}` is too large")));
        }
        let mut text = String::new();
        entry.read_to_string(&mut text).map_err(unreadable)?;
        *target = Some(text);
    }
    let chart = chart.ok_or_else(|| {
        invalid(format!(
            "`{shown}` is not a chart: it has no `<name>/{CHART_FILE}`"
        ))
    })?;
    Metadata::parse(&chart, requirements.as_deref())
}

/// Packs the chart in `directory` into `archive`, as `helm package` does but with fixed
/// times, owners and order.
fn pack(directory: &Path, archive: &Path) -> Result<(), Error> {
    let read = |name: &str| match std::fs::read_to_string(directory.join(name)) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(invalid(format!(
            "cannot read `{}`: {err}",
            directory.join(name).display()
        ))),
    };
    let chart = read(CHART_FILE)?.ok_or_else(|| {
        invalid(format!(
            "`{}` is not a chart: it has no `{CHART_FILE}`",
            directory.display()
        ))
    })?;
    let metadata = Metadata::parse(&chart, read(REQUIREMENTS_FILE)?.as_deref())?;
    let rules = IgnoreRules::parse(&read(IGNORE_FILE)?.unwrap_or_default())?;

    let mut files = Vec::new();
    collect(directory, "", &rules, &mut files)?;
    files.sort_by_key(|name| (name != CHART_FILE, name.clone()));
    for dependency in &metadata.dependencies {
        let name = &dependency.name;
        let (unpacked, packed) = (format!("charts/{name}/"), format!("charts/{name}-"));
        let holds = |file: &String| {
            file.starts_with(&unpacked) || (file.starts_with(&packed) && file.ends_with(".tgz"))
        };
        if !files.iter().any(holds) {
            return Err(invalid(format!(
                "the dependency `{name}` of the chart is missing in its `charts` directory; run \
                 `helm dependency update` first"
            )));
        }
    }

    let gzip = GzEncoder::new(File::create(archive)?, Compression::default());
    let mut tar = tar::Builder::new(gzip);
    for name in files {
        let mut file = File::open(directory.join(&name))?;
        let mut header = tar::Header::new_gnu();
        header.set_size(file.metadata()?.len());
        header.set_mode(0o644);
        header.set_mtime(0);
        tar.append_data(&mut header, format!("{}/{name}", metadata.name), &mut file)?;
    }
    tar.into_inner()?.finish()?.flush()?;
    Ok(())
}

/// Lists the files below `directory` that are not ignored, relative to the chart.
fn collect(
    chart: &Path,
    parent: &str,
    rules: &IgnoreRules,
    files: &mut Vec<String>,
) -> Result<(), Error> {
    for entry in std::fs::read_dir(chart.join(parent))? {
        let entry = entry?;
        let file_name = entry.file_name();
        let name = file_name
            .to_str()
            .ok_or_else(|| invalid(format!("`{}` is not valid UTF-8", entry.path().display())))?;
        let name = match parent {
            "" => name.to_owned(),
            parent => format!("{parent}/{name}"),
        };
        let kind = entry.file_type()?;
        if rules.ignores(&name, kind.is_dir()) {
            continue;
        }
        if kind.is_dir() {
            collect(chart, &name, rules, files)?;
        } else if kind.is_file() {
            files.push(name);
        } else {
            // What a link points to may be anywhere, so it is not published unasked.
            return Err(invalid(format!(
                "`{name}` in the chart is not a regular file; package the chart with `helm \
                 package`, or list the file in `{IGNORE_FILE}`"
            )));
        }
    }
    Ok(())
}

/// Whether a name is a single part of a path.
fn is_file_name(name: &str) -> bool {
    let mut components = Path::new(name).components();
    matches!(components.next(), Some(Component::Normal(part)) if part == name)
        && components.next().is_none()
}
