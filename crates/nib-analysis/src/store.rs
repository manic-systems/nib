//! Store paths of locked source trees, computed without Nix.

use std::path::PathBuf;

use hallmark::store_path::StoreDir;

use crate::hash::{HashAlgorithm, parse_prefixed, parse_sri};

/// The store directory when neither `NIX_STORE_DIR` nor `NIX_STORE` is set.
pub const DEFAULT_STORE_DIR: &str = "/nix/store";

/// Uses the first nonempty value of `NIX_STORE_DIR` and `NIX_STORE`,
/// stripping trailing slashes. Defaults to [`DEFAULT_STORE_DIR`].
#[must_use]
pub fn store_dir(env: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> String {
  ["NIX_STORE_DIR", "NIX_STORE"]
    .into_iter()
    .find_map(|name| {
      env(name)
        .filter(|value| !value.is_empty())
        .map(|value| value.to_string_lossy().trim_end_matches('/').to_owned())
    })
    .unwrap_or_else(|| DEFAULT_STORE_DIR.to_owned())
}

/// Computes the source path without checking whether it exists.
/// Returns `None` for an invalid store directory or source name.
#[must_use]
pub fn source_path(store_dir: &str, nar_hash: &[u8; 32], name: &str) -> Option<PathBuf> {
  let path = StoreDir::new(store_dir)
    .ok()?
    .make_store_path("source", nar_hash, name)
    .ok()?;
  Some(PathBuf::from(path.as_str()))
}

/// Parses a SHA-256 hash as lock files write it: SRI (`sha256-<base64>`),
/// or `sha256:` followed by base-16, Nix base-32 or base-64.
#[must_use]
pub fn parse_sha256(text: &str) -> Option<[u8; 32]> {
  let hash = parse_sri(text).or_else(|| parse_prefixed(text))?;
  (hash.algorithm == HashAlgorithm::Sha256)
    .then_some(hash.bytes)?
    .try_into()
    .ok()
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::hash::{encode_base16, encode_nix32};

  #[test]
  fn reads_sha256_in_every_form() {
    let empty: [u8; 32] = crate::hash::decode_base16(
      "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
    )
    .and_then(|bytes| bytes.try_into().ok())
    .unwrap_or_else(|| unreachable!());
    let sri = "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=";
    assert_eq!(parse_sha256(sri), Some(empty));
    let nix = format!("sha256:{}", encode_nix32(&empty));
    assert_eq!(parse_sha256(&nix), Some(empty));
    let base16 = format!("sha256:{}", encode_base16(&empty));
    assert_eq!(parse_sha256(&base16), Some(empty));
    assert_eq!(parse_sha256("sha512-AAAA"), None);
    assert_eq!(parse_sha256("sha256-AAAA"), None);
  }
}
