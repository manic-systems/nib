use serde::{Deserialize, Serialize};

/// A family of Nix implementations.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
  /// The reference implementation, NixOS/nix, including distributions of
  /// it such as Determinate Nix.
  CppNix,
  /// Lix, a fork of CppNix 2.18.
  Lix,
  /// iets, a reimplementation in Rust.
  Iets,
  /// Something else that answers `--version`.
  Other,
}

/// A detected Nix implementation.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub struct Implementation {
  pub kind:   Kind,
  /// Trimmed first line of `--version`.
  pub banner: String,
}

impl Implementation {
  /// Identifies Nix from the first line of `--version`.
  ///
  /// Returns `None` for a missing or blank first line and [`Kind::Other`]
  /// for an unrecognised banner.
  #[must_use]
  pub fn parse(output: &str) -> Option<Self> {
    let banner = output.lines().next()?.trim();
    if banner.is_empty() {
      return None;
    }
    let tag = banner
      .split_once('(')
      .and_then(|(_, rest)| rest.split_once(')'))
      .map(|(tag, _)| tag);
    let program = banner.split_whitespace().next().unwrap_or_default();
    let kind = match tag {
      Some(tag) if tag.contains("Lix") => Kind::Lix,
      Some(tag) if tag.contains("Nix") => Kind::CppNix,
      None if program == "iets" => Kind::Iets,
      _ => Kind::Other,
    };
    Some(Self {
      kind,
      banner: banner.to_owned(),
    })
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn fixture(case: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
      .join("tests/fixtures")
      .join(case)
      .join("version.txt");
    std::fs::read_to_string(path).unwrap_or_default()
  }

  #[test]
  fn recorded_cppnix() {
    let parsed = Implementation::parse(&fixture("cppnix-2.36"));
    assert_eq!(
      parsed,
      Some(Implementation {
        kind:   Kind::CppNix,
        banner: "nix (Nix) 2.36.0pre20261116_dirty".to_owned(),
      })
    );
  }

  #[test]
  fn recorded_lix_reads_the_first_line_only() {
    let parsed = Implementation::parse(&fixture("lix-2.95"));
    assert_eq!(
      parsed,
      Some(Implementation {
        kind:   Kind::Lix,
        banner: "nix (Lix, like Nix) 2.95.4".to_owned(),
      })
    );
  }

  #[test]
  fn other_banners() {
    // iets prints `iets {version}` (build.rs of iets 0.2.0); Lix
    // development builds carry `-dev`.
    let cases = [
      ("iets 0.2.0\n", Kind::Iets),
      ("nix (Lix, like Nix) 2.97.0-dev\n", Kind::Lix),
      ("tvix 0.1\n", Kind::Other),
      ("nix (Nix) unknown\n", Kind::CppNix),
    ];
    for (banner, kind) in cases {
      assert_eq!(
        Implementation::parse(banner).map(|found| found.kind),
        Some(kind),
        "{banner}"
      );
    }
    assert_eq!(Implementation::parse(""), None);
    assert_eq!(Implementation::parse("\n"), None);
  }
}
