//! Process exit codes of `sreg`.
//!
//! Pipelines rely on these values to tell a failed publication apart from one that
//! was skipped because the version already exists.

use sreg_core::models::GenericCandidate;
use sreg_core::Error;

/// The command completed successfully.
pub const SUCCESS: u8 = 0;

/// Generic error: invalid usage, network failure, rejected request and so on.
pub const FAILURE: u8 = 1;

/// The version (or, when appending, one of its files) is already published
/// (HTTP `409 version_exists` or `409 file_exists`).
pub const VERSION_EXISTS: u8 = 2;

/// This client is older than the minimum version the registry accepts.
pub const CLIENT_TOO_OLD: u8 = 3;

/// Where newer releases of `sreg` are published.
pub const RELEASES_URL: &str = "https://github.com/kduma-OSS/serverless-registry-cli/releases";

/// Finds the library error inside an error chain.
fn core_error(err: &anyhow::Error) -> Option<&Error> {
    err.chain().find_map(|cause| cause.downcast_ref::<Error>())
}

/// An extra line printed after the error message, if any.
pub fn hint_for(err: &anyhow::Error) -> Option<String> {
    match core_error(err) {
        Some(Error::ClientTooOld { min, message: None }) => {
            Some(format!("download sreg {min} or newer from {RELEASES_URL}"))
        }
        Some(Error::ClientTooOld { .. }) => Some(upgrade_hint()),
        Some(Error::UnsupportedEcosystem { .. }) => Some(upgrade_hint()),
        Some(Error::Api { status: 401, .. }) => Some(
            "the token is not valid or has expired; sign in again with `sreg login` or --login"
                .into(),
        ),
        Some(Error::RenewalFailed { .. }) => Some(
            "run the command again to finish; it starts a new upload of what is not published yet"
                .into(),
        ),
        Some(Error::Gone {
            replacement: Some(path),
            ..
        }) => Some(format!("use {path} instead")),
        Some(Error::VersionExists) => {
            Some("published versions are immutable; bump the version to publish again".into())
        }
        Some(Error::ArtifactExists { name, version, .. }) => Some(format!(
            "the published one has to be deleted first: --replace-signatures does it with a \
             token that may delete, or run `sreg delete oci {name} {version}` and publish again; \
             --skip-existing keeps the published one"
        )),
        Some(Error::RetagRefused { .. }) => Some(
            "a tag moves only to the image at hand; publish a changed image as a new version"
                .into(),
        ),
        Some(Error::Api { code, .. }) if code == "repository_unavailable" => Some(
            "an administrator has to recover the repository with a reindex (in the panel); \
             this loses its yanks and manual tags"
                .into(),
        ),
        Some(Error::FileExists { .. }) => {
            Some("published files are immutable; use another file name or a new version".into())
        }
        Some(Error::Ambiguous { version, files, .. }) => {
            Some(ambiguous_hint(version.as_deref(), files))
        }
        _ => None,
    }
}

/// Where to look for a release that knows an ecosystem this one does not.
pub fn upgrade_hint() -> String {
    format!(
        "this is sreg {}; newer releases are at {RELEASES_URL}",
        env!("CARGO_PKG_VERSION")
    )
}

/// An extra line for a failed unyank, which an older registry does not know: it answers the
/// route with its generic `404 Not found.` (a missing version says so by name) and the
/// `unyank` login purpose with a `400` about the purpose. The registry's own error code
/// (`not_found`, `invalid_request`) must match as well, because a reverse proxy's HTML error
/// page arrives with the code `unknown` and would otherwise look like an older registry.
/// `main` only asks for it when the command is `unyank` or `login --unyank`, because the same
/// answers mean other things elsewhere.
pub fn unyank_hint(err: &anyhow::Error) -> Option<String> {
    let older = match core_error(err) {
        Some(Error::Api {
            status: 404,
            code,
            message,
        }) => {
            code == "not_found"
                && message
                    .trim()
                    .trim_end_matches('.')
                    .eq_ignore_ascii_case("not found")
        }
        Some(Error::Api {
            status: 400,
            code,
            message,
        }) => code == "invalid_request" && message.contains("purpose"),
        _ => false,
    };
    older.then(|| {
        "the registry may be older than the unyank support; check its version with \
         `sreg version --registry <url>`"
            .into()
    })
}

/// Lists the files a `--sole` label filter selects, so that the user can narrow it.
fn ambiguous_hint(version: Option<&str>, files: &[GenericCandidate]) -> String {
    let mut hint = match version {
        Some(version) => format!("add --label filters to select one of these files of {version}:"),
        None => "add --label filters to select one of these files:".to_owned(),
    };
    for file in files {
        hint.push_str("\n  ");
        hint.push_str(&file.name);
        if !file.labels.is_empty() {
            let labels: Vec<String> = file
                .labels
                .iter()
                .map(|(key, value)| format!("{key}={value}"))
                .collect();
            hint.push_str(&format!(" ({})", labels.join(", ")));
        }
    }
    hint
}

/// Maps an error to the exit code the process should terminate with.
pub fn code_for(err: &anyhow::Error) -> u8 {
    match core_error(err) {
        Some(
            Error::VersionExists
            | Error::FileExists { .. }
            | Error::RetagRefused { .. }
            | Error::ArtifactExists { .. },
        ) => VERSION_EXISTS,
        Some(Error::ClientTooOld { .. }) => CLIENT_TOO_OLD,
        _ => FAILURE,
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Context;

    use super::*;

    #[test]
    fn version_exists_maps_to_its_own_code() {
        let err = anyhow::Error::new(Error::VersionExists);
        assert_eq!(code_for(&err), VERSION_EXISTS);
    }

    #[test]
    fn file_exists_maps_to_the_version_exists_code() {
        let err = anyhow::Error::new(Error::FileExists {
            message: "x".into(),
        });
        assert_eq!(code_for(&err), VERSION_EXISTS);
    }

    #[test]
    fn ambiguous_labels_fail_with_one_and_list_the_candidates() {
        let err = anyhow::Error::new(Error::Ambiguous {
            message: "2 files match".into(),
            version: None,
            files: vec![
                GenericCandidate {
                    name: "a.tgz".into(),
                    labels: [("os".to_owned(), "linux".to_owned())].into(),
                },
                GenericCandidate {
                    name: "b.tgz".into(),
                    labels: Default::default(),
                },
            ],
        });
        assert_eq!(code_for(&err), FAILURE);
        assert_eq!(
            hint_for(&err).unwrap(),
            "add --label filters to select one of these files:\n  a.tgz (os=linux)\n  b.tgz"
        );
    }

    #[test]
    fn client_too_old_maps_to_its_own_code() {
        let err = anyhow::Error::new(Error::ClientTooOld {
            min: "1.2.0".into(),
            message: None,
        });
        assert_eq!(code_for(&err), CLIENT_TOO_OLD);
    }

    #[test]
    fn an_operation_that_needs_a_newer_client_is_explained_by_the_registry() {
        let err = anyhow::Error::new(Error::ClientTooOld {
            min: "0.1.0".into(),
            message: Some("OCI repositories need sreg 0.7.0 or newer.".into()),
        });
        assert_eq!(code_for(&err), CLIENT_TOO_OLD);
        assert!(err.to_string().contains("need sreg 0.7.0"));
        assert!(!format!("{err} {}", hint_for(&err).unwrap()).contains("0.1.0"));
    }

    #[test]
    fn a_refused_retag_maps_to_the_version_exists_code() {
        let err = anyhow::Error::new(Error::RetagRefused {
            tag: "stable".into(),
            message: "1.0.0 has another digest.".into(),
        });
        assert_eq!(code_for(&err), VERSION_EXISTS);
        assert!(err.to_string().contains("another digest"));
    }

    #[test]
    fn wrapped_errors_are_recognised() {
        let err = Err::<(), _>(Error::VersionExists)
            .context("publishing acme/sdk 1.0.0")
            .unwrap_err();
        assert_eq!(code_for(&err), VERSION_EXISTS);
    }

    #[test]
    fn client_too_old_hint_names_the_minimum_and_the_releases() {
        let err = anyhow::Error::new(Error::ClientTooOld {
            min: "1.2.0".into(),
            message: None,
        });
        let hint = hint_for(&err).unwrap();
        assert!(hint.contains("1.2.0"));
        assert!(hint.contains(RELEASES_URL));
        assert_eq!(hint_for(&anyhow::anyhow!("boom")), None);
    }

    #[test]
    fn an_unauthorized_answer_points_to_signing_in_again() {
        let err = anyhow::Error::new(Error::Api {
            status: 401,
            code: "unauthorized".into(),
            message: "Authentication required.".into(),
        });
        assert!(hint_for(&err).unwrap().contains("sreg login"));
        let other = anyhow::Error::new(Error::Api {
            status: 403,
            code: "forbidden".into(),
            message: "no".into(),
        });
        assert_eq!(hint_for(&other), None);
    }

    #[test]
    fn an_unsupported_ecosystem_is_a_generic_failure_that_points_to_the_releases() {
        let err = anyhow::Error::new(Error::UnsupportedEcosystem { eco: "deb".into() });
        assert_eq!(code_for(&err), FAILURE);
        assert!(err.to_string().contains("does not support the `deb`"));
        assert!(hint_for(&err).unwrap().contains(RELEASES_URL));
    }

    #[test]
    fn unyank_hint_recognises_an_older_registry() {
        let api = |status, code: &str, message: &str| {
            anyhow::Error::new(Error::Api {
                status,
                code: code.into(),
                message: message.into(),
            })
        };
        assert!(unyank_hint(&api(404, "not_found", "Not found."))
            .unwrap()
            .contains("older"));
        assert!(unyank_hint(&api(
            400,
            "invalid_request",
            "`purpose` must be `pull`, `publish`, `yank` or `delete`."
        ))
        .is_some());
        assert_eq!(
            unyank_hint(&api(404, "not_found", "Version not found.")),
            None
        );
        assert_eq!(
            unyank_hint(&api(404, "not_found", "Package not found.")),
            None
        );
        assert_eq!(unyank_hint(&api(403, "forbidden", "no")), None);
        assert_eq!(unyank_hint(&api(404, "unknown", "Not Found")), None);
        assert_eq!(
            unyank_hint(&api(
                400,
                "unknown",
                "`purpose` must be `pull`, `publish`, `yank` or `delete`."
            )),
            None
        );
        assert_eq!(unyank_hint(&anyhow::anyhow!("boom")), None);
    }

    #[test]
    fn other_errors_are_generic_failures() {
        assert_eq!(code_for(&anyhow::anyhow!("boom")), FAILURE);
        let err = anyhow::Error::new(Error::InvalidInput("bad".into()));
        assert_eq!(code_for(&err), FAILURE);
    }

    #[test]
    fn gone_shows_the_replacement_and_worker_too_old_fails_with_one() {
        let gone = anyhow::Error::new(Error::Gone {
            message: "moved".into(),
            replacement: Some("/api/v2/credentials/x".into()),
        });
        assert_eq!(code_for(&gone), FAILURE);
        assert_eq!(
            hint_for(&gone).unwrap(),
            "use /api/v2/credentials/x instead"
        );
        let old = anyhow::Error::new(Error::WorkerTooOld {
            version: "0.5.2".into(),
        });
        assert_eq!(code_for(&old), FAILURE);
    }
}
