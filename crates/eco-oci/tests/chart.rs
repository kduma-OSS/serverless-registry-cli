//! Helm charts. The files in `fixtures/chart` are what `helm push` 3.19.0 (with `TZ=UTC`)
//! stored for `app-1.4.2.tgz`, last modified at 2026-12-20T10:12:00Z, and its provenance.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use flate2::read::GzDecoder;
use sreg_core::digest::sha256_hex;
use sreg_eco_oci::chart::Chart;
use tempfile::TempDir;

fn fixture(name: &str) -> Vec<u8> {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/chart");
    std::fs::read(directory.join(name)).unwrap()
}

fn blob(chart: &Chart, digest: &str) -> Vec<u8> {
    let name = digest.trim_start_matches("sha256:");
    std::fs::read(chart.layout.path().join("blobs/sha256").join(name)).unwrap()
}

/// The archive of the fixture with its modification time.
fn archive(directory: &TempDir) -> PathBuf {
    let path = directory.path().join("app-1.4.2.tgz");
    std::fs::write(&path, fixture("app-1.4.2.tgz")).unwrap();
    let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(1_797_761_520);
    let file = std::fs::File::options().write(true).open(&path).unwrap();
    file.set_modified(modified).unwrap();
    path
}

#[test]
fn an_archive_is_stored_exactly_as_helm_push_stores_it() {
    let directory = tempfile::tempdir().unwrap();
    let path = archive(&directory);
    std::fs::write(
        directory.path().join("app-1.4.2.tgz.prov"),
        fixture("app-1.4.2.tgz.prov"),
    )
    .unwrap();
    let chart = Chart::open(&path).unwrap();

    assert_eq!(chart.name, "app");
    assert_eq!(chart.version, "1.4.2_build.7");
    let expected = fixture("manifest.json");
    let manifest = blob(&chart, &chart.digest);
    assert_eq!(
        String::from_utf8(manifest).unwrap(),
        String::from_utf8(expected.clone()).unwrap()
    );
    assert_eq!(chart.digest, format!("sha256:{}", sha256_hex(&expected)));
    let manifest: serde_json::Value = serde_json::from_slice(&expected).unwrap();
    let content =
        |descriptor: &serde_json::Value| blob(&chart, descriptor["digest"].as_str().unwrap());
    assert_eq!(
        String::from_utf8(content(&manifest["config"])).unwrap(),
        String::from_utf8(fixture("config.json")).unwrap()
    );
    assert_eq!(
        content(&manifest["layers"][0]),
        fixture("app-1.4.2.tgz.prov")
    );
    assert_eq!(content(&manifest["layers"][1]), fixture("app-1.4.2.tgz"));
}

#[test]
fn without_a_provenance_file_there_is_one_layer() {
    let directory = tempfile::tempdir().unwrap();
    let chart = Chart::open(&archive(&directory)).unwrap();
    let manifest: serde_json::Value = serde_json::from_slice(&blob(&chart, &chart.digest)).unwrap();
    assert_eq!(manifest["layers"].as_array().unwrap().len(), 1);
}

fn write(directory: &Path, name: &str, content: &str) {
    let path = directory.join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn chart_directory(version: &str) -> TempDir {
    let directory = tempfile::tempdir().unwrap();
    let chart = format!("apiVersion: v2\nname: app\nversion: {version}\n");
    write(directory.path(), "Chart.yaml", &chart);
    write(directory.path(), "values.yaml", "replicas: 1\n");
    write(directory.path(), "templates/cm.yaml", "kind: ConfigMap\n");
    write(directory.path(), "templates/.swp", "x");
    write(directory.path(), "secret.key", "x");
    write(directory.path(), ".git/config", "x");
    write(directory.path(), ".helmignore", ".git/\n*.key\n");
    directory
}

#[test]
fn a_directory_is_packed_the_same_way_every_time() {
    let (first, second) = (chart_directory("1.4.2"), chart_directory("1.4.2"));
    let file = std::fs::File::options()
        .write(true)
        .open(second.path().join("values.yaml"))
        .unwrap();
    file.set_modified(SystemTime::UNIX_EPOCH).unwrap();
    let chart = Chart::open(first.path()).unwrap();
    assert_eq!(chart.digest, Chart::open(second.path()).unwrap().digest);

    let manifest: serde_json::Value = serde_json::from_slice(&blob(&chart, &chart.digest)).unwrap();
    let annotations = &manifest["annotations"];
    assert_eq!(
        *annotations,
        serde_json::json!({
            "org.opencontainers.image.title": "app",
            "org.opencontainers.image.version": "1.4.2"
        })
    );
    let archive = blob(&chart, manifest["layers"][0]["digest"].as_str().unwrap());
    let mut archive = tar::Archive::new(GzDecoder::new(&archive[..]));
    let names: Vec<String> = archive
        .entries()
        .unwrap()
        .map(|entry| entry.unwrap().path().unwrap().display().to_string())
        .collect();
    assert_eq!(
        names,
        [
            "app/Chart.yaml",
            "app/.helmignore",
            "app/templates/cm.yaml",
            "app/values.yaml"
        ]
    );
}

#[test]
fn a_directory_needs_its_dependencies() {
    let directory = chart_directory("1.4.2\ndependencies: [{name: redis, version: 1.0.0}]");
    let err = Chart::open(directory.path()).unwrap_err().to_string();
    assert!(err.contains("helm dependency update"), "{err}");
    write(directory.path(), "charts/redis-1.0.0.tgz", "x");
    assert!(Chart::open(directory.path()).is_ok());
}

#[test]
fn what_is_no_chart_is_refused() {
    for version in ["1", "1.4", "latest", "1.4.2_1", "01.4.2"] {
        let directory = chart_directory(&format!("\"{version}\""));
        let err = Chart::open(directory.path()).unwrap_err().to_string();
        assert!(err.contains("not a semantic version"), "{version}: {err}");
    }

    let directory = tempfile::tempdir().unwrap();
    let error = |path: &Path| Chart::open(path).unwrap_err().to_string();
    assert!(error(directory.path()).contains("no `Chart.yaml`"));
    assert!(error(&directory.path().join("missing.tgz")).contains("cannot read"));
    let text = directory.path().join("text.tgz");
    std::fs::write(&text, "no archive").unwrap();
    assert!(error(&text).contains("not a readable chart archive"));
    let empty = directory.path().join("empty.tgz");
    let gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let bytes = tar::Builder::new(gzip)
        .into_inner()
        .unwrap()
        .finish()
        .unwrap();
    std::fs::write(&empty, bytes).unwrap();
    assert!(error(&empty).contains("no `<name>/Chart.yaml`"));
}

#[cfg(unix)]
#[test]
fn links_in_a_directory_are_not_followed() {
    let directory = chart_directory("1.4.2");
    std::os::unix::fs::symlink("/etc/passwd", directory.path().join("files")).unwrap();
    let err = Chart::open(directory.path()).unwrap_err().to_string();
    assert!(err.contains("not a regular file"), "{err}");
}
