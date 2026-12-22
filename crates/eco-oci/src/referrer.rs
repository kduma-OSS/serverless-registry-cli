//! Referrers: signatures, SBOMs and attestations attached to an image, either through the
//! `subject` of their manifest or, from older cosign versions, through their tag.
//!
//! Neither the registry nor `sreg` publishes them yet. This module is the only place that
//! says so.

use sreg_core::Error;

use crate::name::is_hex;

/// Refuses the names under which cosign stores its artifacts: `sha256-<hex>` with or
/// without `.sig`, `.att` or `.sbom`.
pub(crate) fn check_name(name: &str) -> Result<(), Error> {
    let stem = [".sig", ".att", ".sbom"]
        .iter()
        .find_map(|suffix| name.strip_suffix(suffix))
        .unwrap_or(name);
    if stem.strip_prefix("sha256-").is_some_and(is_hex) {
        return Err(Error::InvalidInput(format!(
            "`{name}` is the name of a cosign artifact (a signature, attestation or SBOM); \
             publishing these is not supported yet"
        )));
    }
    Ok(())
}

/// Refuses an image whose root manifest names a `subject`.
pub(crate) fn check_subject(subject: Option<&str>) -> Result<(), Error> {
    match subject {
        None => Ok(()),
        Some(subject) => Err(Error::InvalidInput(format!(
            "this is an artifact attached to another image (its `subject` is {subject}), such \
             as a signature or an SBOM; publishing these is not supported yet"
        ))),
    }
}
