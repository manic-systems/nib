//! Nix digest encodings and SRI hashes.

use std::fmt;

use data_encoding::{BASE64, HEXLOWER_PERMISSIVE};
use hallmark::nixbase32;
#[cfg(test)]
pub(crate) use hallmark::nixbase32::encode as encode_nix32;

/// Digest algorithm for fixed-output derivations and fetches.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum HashAlgorithm {
  /// MD5, 16 bytes.
  Md5,
  /// SHA-1, 20 bytes.
  Sha1,
  /// SHA-256, 32 bytes.
  Sha256,
  /// SHA-512, 64 bytes.
  Sha512,
}

impl HashAlgorithm {
  /// Every algorithm.
  pub const ALL: [Self; 4] = [Self::Md5, Self::Sha1, Self::Sha256, Self::Sha512];

  /// Returns the name Nix uses, such as `sha256`.
  #[must_use]
  pub const fn name(self) -> &'static str {
    match self {
      Self::Md5 => "md5",
      Self::Sha1 => "sha1",
      Self::Sha256 => "sha256",
      Self::Sha512 => "sha512",
    }
  }

  /// Looks an algorithm up by its Nix name.
  #[must_use]
  pub fn from_name(name: &str) -> Option<Self> {
    Self::ALL
      .into_iter()
      .find(|algorithm| algorithm.name() == name)
  }

  /// Returns the digest size in bytes.
  #[must_use]
  pub const fn size(self) -> usize {
    match self {
      Self::Md5 => 16,
      Self::Sha1 => 20,
      Self::Sha256 => 32,
      Self::Sha512 => 64,
    }
  }

  /// Returns the length of the base-16 form of a digest.
  #[must_use]
  pub const fn base16_len(self) -> usize {
    self.size() * 2
  }

  /// Returns the length of the Nix base-32 form of a digest.
  #[must_use]
  pub const fn nix32_len(self) -> usize {
    nixbase32::encode_len(self.size())
  }

  /// Returns the length of the padded base-64 form of a digest.
  #[must_use]
  pub const fn base64_len(self) -> usize {
    self.size().div_ceil(3) * 4
  }
}

/// A textual encoding of a digest, without algorithm prefix.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum HashEncoding {
  /// Lowercase or uppercase hexadecimal.
  Base16,
  /// Nix's base-32 variation.
  Nix32,
  /// Standard padded base-64.
  Base64,
}

/// A digest with its algorithm.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Hash {
  /// The algorithm that produced the digest.
  pub algorithm: HashAlgorithm,
  /// Contains exactly [`HashAlgorithm::size`] bytes.
  pub bytes:     Vec<u8>,
}

impl Hash {
  /// Returns the SRI form, such as `sha256-...=`.
  #[must_use]
  pub fn to_sri(&self) -> String {
    format!("{}-{}", self.algorithm.name(), encode_base64(&self.bytes))
  }

  /// Returns whether the digest is all zeros, as in `lib.fakeHash`.
  #[must_use]
  pub fn is_zero(&self) -> bool {
    self.bytes.iter().all(|byte| *byte == 0)
  }
}

impl fmt::Display for Hash {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter.write_str(&self.to_sri())
  }
}

/// Encodes `bytes` as lowercase hexadecimal.
#[must_use]
#[cfg(test)]
pub(crate) fn encode_base16(bytes: &[u8]) -> String {
  HEXLOWER_PERMISSIVE.encode(bytes)
}

/// Decodes mixed-case hexadecimal. Invalid or unpaired digits yield `None`.
#[must_use]
pub fn decode_base16(text: &str) -> Option<Vec<u8>> {
  HEXLOWER_PERMISSIVE.decode(text.as_bytes()).ok()
}

/// Decodes Nix base-32, rejecting invalid digits and incomplete bytes.
#[must_use]
pub fn decode_nix32(text: &str) -> Option<Vec<u8>> {
  if nixbase32::encode_len(nixbase32::decode_len(text.len())) != text.len() {
    return None;
  }
  nixbase32::decode(text.as_bytes()).ok()
}

/// Encodes bytes as padded standard base-64.
#[must_use]
pub fn encode_base64(bytes: &[u8]) -> String {
  BASE64.encode(bytes)
}

/// Decodes standard base-64, requiring canonical padding and spare bits.
#[must_use]
pub fn decode_base64(text: &str) -> Option<Vec<u8>> {
  BASE64.decode(text.as_bytes()).ok()
}

/// Decodes an unprefixed digest, choosing hex, Nix base-32 or base-64 by
/// length.
///
/// Returns `None` for an invalid length, alphabet, padding or spare bits.
#[must_use]
pub fn decode_legacy(text: &str, algorithm: HashAlgorithm) -> Option<Hash> {
  let bytes = match legacy_encoding(text, algorithm)? {
    HashEncoding::Base16 => decode_base16(text)?,
    HashEncoding::Nix32 => decode_nix32(text)?,
    HashEncoding::Base64 => decode_base64(text)?,
  };
  (bytes.len() == algorithm.size()).then_some(Hash { algorithm, bytes })
}

/// Returns the encoding [`decode_legacy`] would pick for `text`, if its
/// length fits one.
#[must_use]
pub const fn legacy_encoding(text: &str, algorithm: HashAlgorithm) -> Option<HashEncoding> {
  if text.len() == algorithm.base16_len() {
    Some(HashEncoding::Base16)
  } else if text.len() == algorithm.nix32_len() {
    Some(HashEncoding::Nix32)
  } else if text.len() == algorithm.base64_len() {
    Some(HashEncoding::Base64)
  } else {
    None
  }
}

/// Parses `<algorithm>-<base64>`. Returns `None` for unknown algorithms,
/// invalid base-64 or a digest of the wrong size.
#[must_use]
pub fn parse_sri(text: &str) -> Option<Hash> {
  let (name, rest) = text.split_once('-')?;
  let algorithm = HashAlgorithm::from_name(name)?;
  let bytes = decode_base64(rest)?;
  (bytes.len() == algorithm.size()).then_some(Hash { algorithm, bytes })
}

/// Parses `<algorithm>:<hash>` where the hash is base-16, base-32 or
/// base-64 by length.
#[must_use]
pub fn parse_prefixed(text: &str) -> Option<Hash> {
  let (name, rest) = text.split_once(':')?;
  decode_legacy(rest, HashAlgorithm::from_name(name)?)
}

/// Parses SRI, algorithm-prefixed or bare digests. Only bare digests
/// use `algorithm`. Returns `None` if no format matches.
#[must_use]
pub fn parse(text: &str, algorithm: HashAlgorithm) -> Option<Hash> {
  parse_sri(text)
    .or_else(|| parse_prefixed(text))
    .or_else(|| decode_legacy(text, algorithm))
}

#[cfg(test)]
mod tests {
  use super::*;

  // (algorithm, base16, nix32, sri) from `nix hash convert`.
  const VECTORS: &[(&str, &str, &str, &str)] = &[
    (
      "sha256",
      "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
      "0mdqa9w1p6cmli6976v4wi0sw9r4p5prkj7lzfd1877wk11c9c73",
      "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=",
    ),
    (
      "sha256",
      "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
      "1b8m03r63zqhnjf7l5wnldhh7c134ap5vpj0850ymkq1iyzicy5s",
      "sha256-ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0=",
    ),
    (
      "sha256",
      "0000000000000000000000000000000000000000000000000000000000000000",
      "0000000000000000000000000000000000000000000000000000",
      "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
    ),
    (
      "sha1",
      "a9993e364706816aba3e25717850c26c9cd0d89d",
      "kpcd173cq987hw957sx6m0868wv3x6d9",
      "sha1-qZk+NkcGgWq6PiVxeFDCbJzQ2J0=",
    ),
    (
      "sha1",
      "0000000000000000000000000000000000000000",
      "00000000000000000000000000000000",
      "sha1-AAAAAAAAAAAAAAAAAAAAAAAAAAA=",
    ),
    (
      "md5",
      "d41d8cd98f00b204e9800998ecf8427e",
      "3y8bwfr609h3lh9ch0izcqq7fl",
      "md5-1B2M2Y8AsgTpgAmY7PhCfg==",
    ),
    (
      "md5",
      "00000000000000000000000000000000",
      "00000000000000000000000000",
      "md5-AAAAAAAAAAAAAAAAAAAAAA==",
    ),
    (
      "sha512",
      "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f",
      "2gs8k559z4rlahfx0y688s49m2vvszylcikrfinm30ly9rak69236nkam5ydvly1ai7xac99vxfc4ii84hawjbk876blyk1jfhkbbyx",
      "sha512-3a81oZNherrMQXNJriBBMRLm+k6JqX6iCp7u5ktV05ohkpkqJ0/BqDa6PCOj/uu9RU1EI2Q86A4qmslPpUyknw==",
    ),
  ];

  #[test]
  fn vectors_convert_in_every_direction() {
    for (name, hex, nix32, sri) in VECTORS {
      let algorithm = HashAlgorithm::from_name(name);
      assert!(algorithm.is_some(), "{name}");
      let Some(algorithm) = algorithm else {
        continue;
      };
      for legacy in [hex, nix32] {
        let hash = decode_legacy(legacy, algorithm);
        assert!(hash.is_some(), "{legacy}");
        let Some(hash) = hash else {
          continue;
        };
        assert_eq!(hash.to_sri(), *sri);
        assert_eq!(encode_base16(&hash.bytes), *hex);
        assert_eq!(encode_nix32(&hash.bytes), *nix32);
      }
      assert_eq!(
        parse_sri(sri).map(|hash| encode_base16(&hash.bytes)),
        Some(hex.to_string())
      );
      assert_eq!(
        parse_prefixed(&format!("{name}:{nix32}")).map(|hash| hash.to_sri()),
        Some(sri.to_string())
      );
    }
  }

  #[test]
  fn rejects_malformed_text() {
    let sha256 = HashAlgorithm::Sha256;
    // Wrong length.
    assert!(decode_legacy("abcd", sha256).is_none());
    // `e` is not in the Nix base-32 alphabet.
    assert!(
      decode_legacy(
        "0mdqa9w1p6cmli6976v4wi0sw9r4p5prkj7lzfd1877wk11c9c7e",
        sha256
      )
      .is_none()
    );
    // The leading digit would spill past the last byte.
    assert!(
      decode_legacy(
        "zmdqa9w1p6cmli6976v4wi0sw9r4p5prkj7lzfd1877wk11c9c73",
        sha256
      )
      .is_none()
    );
    // Non-hex character at hex length.
    assert!(decode_legacy(&"g".repeat(64), sha256).is_none());
    // Non-canonical base-64 padding bits.
    assert!(parse_sri("sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFV=").is_none());
    // Wrong size for the algorithm.
    assert!(parse_sri("sha1-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=").is_none());
  }
}
