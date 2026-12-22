//! The packaging abstraction implemented by every ecosystem crate.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::digest::sha256_file;
use crate::error::Error;

/// A package ecosystem supported by the registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Ecosystem {
    /// PHP packages installed with Composer.
    Composer,
    /// JavaScript packages installed with npm.
    Npm,
    /// Rust crates installed with cargo.
    Cargo,
    /// .NET packages installed with NuGet.
    Nuget,
    /// Arbitrary files grouped into versions, downloaded through the generic feed.
    Generic,
    /// Swift packages resolved by the Swift Package Manager.
    Swift,
    /// Java artifacts resolved by Maven and Gradle.
    Maven,
    /// Docker and OCI images and other OCI artifacts, pulled by container tools.
    Oci,
}

impl Ecosystem {
    /// All supported ecosystems.
    pub const ALL: [Ecosystem; 8] = [
        Ecosystem::Composer,
        Ecosystem::Npm,
        Ecosystem::Cargo,
        Ecosystem::Nuget,
        Ecosystem::Generic,
        Ecosystem::Swift,
        Ecosystem::Maven,
        Ecosystem::Oci,
    ];

    /// The identifier used in the API and on the command line.
    pub const fn as_str(self) -> &'static str {
        match self {
            Ecosystem::Composer => "composer",
            Ecosystem::Npm => "npm",
            Ecosystem::Cargo => "cargo",
            Ecosystem::Nuget => "nuget",
            Ecosystem::Generic => "generic",
            Ecosystem::Swift => "swift",
            Ecosystem::Maven => "maven",
            Ecosystem::Oci => "oci",
        }
    }
}

impl fmt::Display for Ecosystem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Ecosystem {
    type Err = Error;

    /// Parses an identifier the user typed. This is the strict side: a name this build does
    /// not know is [`Error::UnsupportedEcosystem`]. What the registry sends is read as
    /// [`AnyEcosystem`] instead.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ecosystem::ALL
            .into_iter()
            .find(|eco| eco.as_str() == s)
            .ok_or_else(|| Error::UnsupportedEcosystem { eco: s.to_owned() })
    }
}

/// The ecosystem of something the registry reported: one this build knows, or the
/// identifier of one a newer registry added, kept exactly as it was sent.
///
/// Response models use this type so that a list which mentions an ecosystem unknown to
/// this build can still be read, shown and written back unchanged. Everything that acts
/// on an ecosystem (packaging, publishing, arguments typed by the user) keeps using the
/// closed [`Ecosystem`]; [`AnyEcosystem::supported`] is the way from one to the other.
///
/// The identifier is matched exactly as [`Ecosystem`] does it (lower case): `NPM` is not
/// `npm` and is kept as an unknown identifier.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AnyEcosystem(Repr);

/// Invariant: `Unknown` never holds the identifier of a known ecosystem; the only way in
/// is [`AnyEcosystem::from`], which checks.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Repr {
    Known(Ecosystem),
    Unknown(String),
}

impl AnyEcosystem {
    /// The identifier, exactly as the registry sent it.
    pub fn as_str(&self) -> &str {
        match &self.0 {
            Repr::Known(eco) => eco.as_str(),
            Repr::Unknown(name) => name,
        }
    }

    /// The ecosystem, if this build knows it.
    pub fn known(&self) -> Option<Ecosystem> {
        match &self.0 {
            Repr::Known(eco) => Some(*eco),
            Repr::Unknown(_) => None,
        }
    }

    /// The ecosystem, for code that has to act on it; [`Error::UnsupportedEcosystem`] if
    /// this build does not know it.
    pub fn supported(&self) -> Result<Ecosystem, Error> {
        self.known().ok_or_else(|| Error::UnsupportedEcosystem {
            eco: self.as_str().to_owned(),
        })
    }
}

impl From<Ecosystem> for AnyEcosystem {
    fn from(eco: Ecosystem) -> Self {
        AnyEcosystem(Repr::Known(eco))
    }
}

impl From<String> for AnyEcosystem {
    fn from(name: String) -> Self {
        match Ecosystem::from_str(&name) {
            Ok(eco) => eco.into(),
            Err(_) => AnyEcosystem(Repr::Unknown(name)),
        }
    }
}

impl From<&str> for AnyEcosystem {
    fn from(name: &str) -> Self {
        name.to_owned().into()
    }
}

impl PartialEq<Ecosystem> for AnyEcosystem {
    fn eq(&self, other: &Ecosystem) -> bool {
        self.known() == Some(*other)
    }
}

impl fmt::Display for AnyEcosystem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for AnyEcosystem {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for AnyEcosystem {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(AnyEcosystem::from)
    }
}

/// Options shared by all packagers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackageOptions {
    /// Directory of the project to package.
    pub path: PathBuf,
    /// Version to publish, overriding the one detected from the project.
    pub version: Option<String>,
    /// Prefix of the release tag on `HEAD` the version is taken from when `version` is
    /// not given (`foo/v` for `foo/v1.2.3`); `None` means `v`. See
    /// [`select_release_tag`](crate::git::select_release_tag).
    pub tag_prefix: Option<String>,
    /// Distribution tag (npm only).
    pub tag: Option<String>,
    /// Extra arguments passed verbatim to the native packaging tool (the arguments after
    /// `--` on the command line).
    pub extra_args: Vec<String>,
}

/// Options of publishing an archive that was built earlier (`--archive`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArchiveOptions {
    /// The archive to publish; its bytes are uploaded unchanged.
    pub path: PathBuf,
    /// Version the archive is expected to carry, or, for a Composer archive whose
    /// `composer.json` declares none, the version to publish it as. The archive is
    /// never rewritten.
    pub version: Option<String>,
}

/// One file of a version, ready to be uploaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageFile {
    /// Local path of the file.
    pub path: PathBuf,
    /// File name in the registry.
    pub name: String,
    /// Size in bytes.
    pub size: u64,
    /// Lower-case hex SHA-256 digest.
    pub sha256: String,
    /// Role of the file, `archive` for the single archive of composer, npm, cargo and
    /// nuget.
    pub role: Option<String>,
    /// Free-form labels (generic packages).
    pub labels: BTreeMap<String, String>,
}

impl PackageFile {
    /// Role of the archive of a composer, npm or cargo version.
    pub const ARCHIVE_ROLE: &'static str = "archive";

    /// Describes the file at `path`, computing its size and digest.
    ///
    /// `name` defaults to the file name of `path`.
    pub fn from_path(
        path: impl Into<PathBuf>,
        name: Option<String>,
        role: Option<String>,
        labels: BTreeMap<String, String>,
    ) -> Result<Self, Error> {
        let path = path.into();
        let name = match name {
            Some(name) => name,
            None => path
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned)
                .ok_or_else(|| {
                    Error::InvalidInput(format!("`{}` has no usable file name", path.display()))
                })?,
        };
        let (sha256, size) = sha256_file(&path)?;
        Ok(PackageFile {
            path,
            name,
            size,
            sha256,
            role,
            labels,
        })
    }

    /// Describes the single archive of a composer, npm or cargo version.
    pub fn archive(path: impl Into<PathBuf>, name: String) -> Result<Self, Error> {
        Self::from_path(
            path,
            Some(name),
            Some(Self::ARCHIVE_ROLE.to_owned()),
            BTreeMap::new(),
        )
    }
}

/// A version ready to be published: its files and its manifest.
#[derive(Debug, Clone, PartialEq)]
pub struct Package {
    /// Ecosystem the package belongs to.
    pub eco: Ecosystem,
    /// Package name as understood by the ecosystem.
    pub name: String,
    /// Semantic version of the package.
    pub version: String,
    /// Files of the version; exactly one archive for composer, npm and cargo.
    pub files: Vec<PackageFile>,
    /// Native manifest (composer, npm, cargo) or free-form metadata (generic).
    pub manifest: serde_json::Value,
    /// Temporary directory holding files the packager produced, kept alive as long as
    /// the package (or a clone of it) exists; `None` when the files belong to the user.
    pub workdir: Option<Workdir>,
    /// Changes the packager made to the project before packaging it, such as the
    /// version written into `package.json` or `Cargo.toml`; the CLI reports them.
    pub notes: Vec<String>,
}

/// A temporary directory for the files a packager produces (archives built from the
/// project). It is deleted when the last clone is dropped.
#[derive(Debug, Clone)]
pub struct Workdir(Arc<tempfile::TempDir>);

impl Workdir {
    /// Creates a new, empty temporary directory.
    pub fn new() -> Result<Self, Error> {
        let dir = tempfile::Builder::new().prefix("sreg-").tempdir()?;
        Ok(Workdir(Arc::new(dir)))
    }

    /// The directory's path.
    pub fn path(&self) -> &Path {
        self.0.path()
    }
}

impl PartialEq for Workdir {
    fn eq(&self, other: &Self) -> bool {
        self.path() == other.path()
    }
}

/// Turns a project directory into a publishable [`Package`].
pub trait Packager {
    /// The ecosystem handled by this packager.
    fn ecosystem(&self) -> Ecosystem;

    /// Packages the project described by `opts`.
    fn package(&self, opts: &PackageOptions) -> Result<Package, Error>;

    /// Describes an archive built earlier from its own manifest, without unpacking and
    /// repacking it, running a packaging tool or looking at a git checkout.
    ///
    /// The default refuses: only composer, npm, cargo and nuget publish archives.
    fn package_archive(&self, _opts: &ArchiveOptions) -> Result<Package, Error> {
        Err(Error::InvalidInput(format!(
            "publishing a prebuilt archive is not supported for {}",
            self.ecosystem()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ecosystem_round_trips_through_strings() {
        for eco in Ecosystem::ALL {
            assert_eq!(eco.to_string().parse::<Ecosystem>().unwrap(), eco);
        }
    }

    #[test]
    fn ecosystem_rejects_unknown_names() {
        assert!(matches!(
            "pypi".parse::<Ecosystem>(),
            Err(Error::UnsupportedEcosystem { eco }) if eco == "pypi"
        ));
        assert!("Composer".parse::<Ecosystem>().is_err());
        assert!(serde_json::from_str::<Ecosystem>("\"deb\"").is_err());
        assert!(serde_json::from_str::<Ecosystem>("\"Npm\"").is_err());
    }

    #[test]
    fn any_ecosystem_reads_and_writes_every_known_identifier() {
        for eco in Ecosystem::ALL {
            let wire = format!("\"{eco}\"");
            let any: AnyEcosystem = serde_json::from_str(&wire).unwrap();
            assert_eq!(any, eco);
            assert_eq!(any, AnyEcosystem::from(eco));
            assert_eq!(any.known(), Some(eco));
            assert_eq!(any.supported().unwrap(), eco);
            assert_eq!(any.to_string(), eco.as_str());
            // The same bytes as the closed type writes.
            assert_eq!(serde_json::to_string(&any).unwrap(), wire);
            assert_eq!(serde_json::to_string(&eco).unwrap(), wire);
        }
    }

    #[test]
    fn any_ecosystem_keeps_an_unknown_identifier_as_sent() {
        let any: AnyEcosystem = serde_json::from_str("\"deb\"").unwrap();
        assert_eq!(any.as_str(), "deb");
        assert_eq!(any.to_string(), "deb");
        assert_eq!(any.known(), None);
        assert_eq!(serde_json::to_string(&any).unwrap(), "\"deb\"");
        assert_eq!(any, AnyEcosystem::from("deb"));
        for eco in Ecosystem::ALL {
            assert_ne!(any, eco);
        }

        let err = any.supported().unwrap_err();
        assert!(matches!(&err, Error::UnsupportedEcosystem { eco } if eco == "deb"));
        assert_eq!(
            err.to_string(),
            "this version of sreg does not support the `deb` ecosystem (it supports composer, \
             npm, cargo, nuget, generic, swift, maven and oci); upgrade sreg if a newer release adds it"
        );
    }

    #[test]
    fn any_ecosystem_matches_case_exactly_and_never_renames() {
        // As for `Ecosystem`, only the lower-case identifier is the known ecosystem; any
        // other spelling is not normalised but kept as an unknown identifier.
        for name in ["NPM", "Npm", " npm", ""] {
            let any: AnyEcosystem = serde_json::from_value(name.into()).unwrap();
            assert_eq!(any.known(), None, "{name:?}");
            assert_eq!(serde_json::to_value(&any).unwrap(), name, "{name:?}");
        }
        // A known identifier always becomes the known ecosystem, however it is built.
        assert_eq!(AnyEcosystem::from("npm").known(), Some(Ecosystem::Npm));
        assert_eq!(
            AnyEcosystem::from("npm".to_owned()),
            AnyEcosystem::from(Ecosystem::Npm)
        );
    }

    #[test]
    fn any_ecosystem_is_a_string_on_the_wire() {
        assert!(serde_json::from_str::<AnyEcosystem>("7").is_err());
        assert!(serde_json::from_str::<AnyEcosystem>("null").is_err());
        assert!(serde_json::from_str::<AnyEcosystem>("{}").is_err());
    }

    #[test]
    fn archive_file_carries_digest_size_and_role() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sdk-2.3.1.tgz");
        std::fs::write(&path, b"hello").unwrap();

        let file = PackageFile::archive(&path, "sdk-2.3.1.tgz".into()).unwrap();

        assert_eq!(file.size, 5);
        assert_eq!(
            file.sha256,
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        assert_eq!(file.role.as_deref(), Some("archive"));
        assert_eq!(
            PackageFile::from_path(&path, None, None, BTreeMap::new())
                .unwrap()
                .name,
            "sdk-2.3.1.tgz"
        );
    }

    #[test]
    fn workdir_is_removed_with_its_last_clone() {
        let workdir = Workdir::new().unwrap();
        let clone = workdir.clone();
        let path = workdir.path().to_path_buf();
        assert!(path.is_dir());
        assert_eq!(workdir, clone);

        drop(workdir);
        assert!(path.is_dir());
        drop(clone);
        assert!(!path.exists());
    }

    #[test]
    fn ecosystem_serializes_lowercase() {
        assert_eq!(serde_json::to_string(&Ecosystem::Npm).unwrap(), "\"npm\"");
        assert_eq!(
            serde_json::to_string(&Ecosystem::Nuget).unwrap(),
            "\"nuget\""
        );
        assert_eq!(
            serde_json::from_str::<Ecosystem>("\"cargo\"").unwrap(),
            Ecosystem::Cargo
        );
        assert_eq!(
            serde_json::to_string(&Ecosystem::Swift).unwrap(),
            "\"swift\""
        );
        assert_eq!(
            serde_json::from_str::<Ecosystem>("\"maven\"").unwrap(),
            Ecosystem::Maven
        );
        assert_eq!(serde_json::to_string(&Ecosystem::Oci).unwrap(), "\"oci\"");
    }
}
