//! Referrers: signatures, SBOMs and attestations attached to an image, either through the
//! `subject` of their manifest (OCI 1.1) or, from older cosign versions, through their tag.
//!
//! Each is published as a version of its own after the image (`docs/api.md` 6.4): one with
//! a `subject` as the untagged version of its digest, a legacy cosign artifact under its
//! cosign name.

use sreg_core::Error;

use crate::name::{is_hex, is_sha256_hex, untagged_version};

const COSIGN_SUFFIXES: [&str; 3] = [".sig", ".att", ".sbom"];

/// The digest of the subject a legacy cosign artifact is named after:
/// `sha256-<64 hex>` with `.sig`, `.att` or `.sbom`.
pub fn cosign_subject(name: &str) -> Option<String> {
    COSIGN_SUFFIXES
        .iter()
        .find_map(|suffix| fallback_subject(name.strip_suffix(suffix)?))
}

/// The tags under which older cosign versions store the artifacts of `digest`.
pub fn cosign_names(digest: &str) -> [String; 3] {
    COSIGN_SUFFIXES.map(|suffix| format!("{}{suffix}", fallback_tag(digest)))
}

/// The tag of the index that lists the referrers of `digest` in registries without the
/// Referrers API.
pub fn fallback_tag(digest: &str) -> String {
    digest.replacen(':', "-", 1)
}

/// The digest a tag made by [`fallback_tag`] belongs to.
pub fn fallback_subject(tag: &str) -> Option<String> {
    tag.strip_prefix("sha256-")
        .filter(|hex| is_sha256_hex(hex))
        .map(|hex| format!("sha256:{hex}"))
}

/// Whether the registry reserves the name for cosign artifacts: `sha256-<hex>` with or
/// without a suffix of cosign.
pub(crate) fn is_reserved(name: &str) -> bool {
    let stem = COSIGN_SUFFIXES
        .iter()
        .find_map(|suffix| name.strip_suffix(suffix))
        .unwrap_or(name);
    stem.strip_prefix("sha256-").is_some_and(is_hex)
}

/// The version name of an image or artifact whose root manifest has the digest `root` and
/// names `subject`, as far as the names chosen by the user fit it.
///
/// An image needs a version or a manual tag. An artifact with a `subject` can have neither,
/// except the cosign name for that very subject.
pub fn version_name(
    version: Option<&str>,
    tags: &[String],
    root: &str,
    subject: Option<&str>,
) -> Result<String, Error> {
    let invalid = |message: String| Err(Error::InvalidInput(message));
    let hex = root.trim_start_matches("sha256:");
    let named_after = version.and_then(cosign_subject);
    if (subject.is_some() || named_after.is_some()) && !tags.is_empty() {
        return invalid(format!(
            "the tag `{}` cannot point at an artifact that is attached to another image",
            tags[0]
        ));
    }
    match (version, subject) {
        (Some(version), Some(subject)) if named_after.as_deref() != Some(subject) => {
            invalid(format!(
                "this artifact is attached to another image (its `subject` is {subject}), such as \
                 a signature or an SBOM, so it cannot be the version `{version}`; publish it to \
                 the repository of that image, without a version or tag"
            ))
        }
        (Some(version), _) => Ok(version.to_owned()),
        (None, None) if tags.is_empty() => invalid(
            "nothing names the image: publish to `<repo>:<version>`, or pass --version or --tag"
                .into(),
        ),
        (None, _) => Ok(untagged_version(hex)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEX: &str = "05b3abf2579a5eb66403cd78be557fd860633a1fe2103c7642030defe32c657f";

    #[test]
    fn cosign_names_carry_the_digest_of_their_subject() {
        let digest = format!("sha256:{HEX}");
        let names = cosign_names(&digest);
        assert_eq!(
            names,
            [
                format!("sha256-{HEX}.sig"),
                format!("sha256-{HEX}.att"),
                format!("sha256-{HEX}.sbom")
            ]
        );
        for name in &names {
            assert_eq!(cosign_subject(name).as_ref(), Some(&digest));
            assert!(is_reserved(name));
        }
        assert_eq!(fallback_subject(&fallback_tag(&digest)), Some(digest));

        for name in [
            format!("sha256-{HEX}"),
            format!("sha256-{HEX}.sigs"),
            format!("sha256-{}.sig", &HEX[1..]),
            format!("sha256-{}.sig", HEX.to_uppercase()),
            format!("sha512-{HEX}.sig"),
            "1.4.2.sig".into(),
        ] {
            assert_eq!(cosign_subject(&name), None, "{name}");
        }
        assert!(is_reserved("sha256-ab") && is_reserved("sha256-ab.sig"));
        assert!(!is_reserved("sha256-x.sig") && !is_reserved("main"));
    }

    #[test]
    fn an_attached_artifact_has_no_name_of_its_own() {
        let digest = format!("sha256:{HEX}");
        let subject = format!("sha256:{}", "a".repeat(64));
        let signature = format!("sha256-{}.sig", "a".repeat(64));
        let tag = ["stable".to_owned()];
        let untagged = format!("untagged-sha256-{HEX}");
        let name = |version: Option<&str>, tags: &[String], subject: Option<&str>| {
            version_name(version, tags, &digest, subject).map_err(|err| err.to_string())
        };

        assert_eq!(name(Some("1.4.2"), &tag, None).unwrap(), "1.4.2");
        assert_eq!(name(None, &tag, None).unwrap(), untagged);
        assert_eq!(name(None, &[], Some(&subject)).unwrap(), untagged);
        for subject in [None, Some(subject.as_str())] {
            assert_eq!(name(Some(&signature), &[], subject).unwrap(), signature);
        }

        for (version, tags, subject, expected) in [
            (None, &[][..], None, "nothing names the image"),
            (
                Some("1.4.2"),
                &[],
                Some(subject.as_str()),
                "without a version or tag",
            ),
            (
                Some(signature.as_str()),
                &[],
                Some(digest.as_str()),
                "attached to another",
            ),
            (
                Some(signature.as_str()),
                &tag,
                None,
                "`stable` cannot point",
            ),
            (None, &tag, Some(subject.as_str()), "`stable` cannot point"),
        ] {
            let err = name(version, tags, subject).unwrap_err();
            assert!(err.contains(expected), "{expected}: {err}");
        }
    }
}
