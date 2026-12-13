use nib_analysis::{
  callee::{call_of_set, has_entry, set_of, sibling_string, single_name},
  hash::{Hash, HashAlgorithm, decode_legacy, parse_prefixed},
  nixon::{
    Node,
    ast::{Apply, AstNode as _, Binding, Expression},
  },
  origin::{self, Origin},
  syntax::{component_range, plain_string},
};

use crate::{Context, Fix, Tag, TextEdit, edit::trimmed_range};

define_rule! {
  LEGACY_HASH {
    name: "legacy-hash",
    summary: "Legacy hash format or attribute",
    category: Deprecated,
    default: On(Hint),
    check: nodes(Binding => check),
  }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Place {
  // `fetchurl` and `fetchTarball` accept SRI in `sha256`.
  Builtin,
  // Nixpkgs fetchers accept `hash`.
  Fetcher,
  OtherBuiltin,
  Unknown,
}

fn check<'a>(context: &mut Context<'a>, node: Node<'a, 'a>) {
  let Some(binding) = Binding::cast(node) else {
    return;
  };
  let Some(set) = set_of(binding) else {
    return;
  };
  let Some((name, component)) = single_name(binding) else {
    return;
  };
  let Some(Expression::String(string)) = binding.value() else {
    return;
  };
  let Some(text) = plain_string(string) else {
    return;
  };
  let function = call_of_set(set).and_then(Apply::function);
  let callee = function.map_or(Origin::Unknown, |f| {
    origin::of(context.db(), context.file(), f.syntax().id())
  });
  let place = match &callee {
    Origin::Builtin(name) if name == "fetchurl" || name == "fetchTarball" => Place::Builtin,
    Origin::Builtin(name) if name == "derivation" || name == "derivationStrict" => Place::Unknown,
    Origin::Builtin(_) => Place::OtherBuiltin,
    value if value.fetcher().is_some() => Place::Fetcher,
    _ => Place::Unknown,
  };
  if let Some(key) = name.strip_suffix("Sha256")
    && matches!(key, "vendor" | "cargo")
    && !set
      .syntax()
      .ancestors()
      .find_map(Apply::cast)
      .and_then(|call| {
        nib_analysis::callee::Derivation::resolve(context.db, context.file, call, context.parsed)
      })
      .is_some_and(|drv| drv.attrs.syntax() == set.syntax() && drv.declares(&format!("{key}Hash")))
  {
    return;
  }
  if place == Place::OtherBuiltin {
    return;
  }
  let Some(found) = recognise(&name, &text, place, || {
    sibling_string(set, "outputHashAlgo")
  }) else {
    return;
  };
  // A renamed attribute must not collide with one already there.
  let rename = found.rename(place).filter(|target| !has_entry(set, target));
  // Keep edits through local bindings reviewable even when their current
  // value resolves to a builtin.
  let safe = place == Place::Builtin
    && function.is_some_and(|f| {
      context
        .scopes()
        .reference_by_element(f.syntax().id())
        .and_then(nib_analysis::scope::Reference::definition)
        .is_none()
    })
    && name == "sha256"
    && found.rename(place).is_none()
    && found.kind == Kind::Bare;
  let value_range = trimmed_range(string.syntax());
  let sri = found.hash.to_sri();
  let mut edits = vec![TextEdit::replace(value_range, format!("\"{sri}\""))];
  let (message, title) = if let Some(target) = rename {
    edits.push(TextEdit::replace(component_range(component), target));
    (
      format!("use `{target}` with SRI instead of `{name}`"),
      format!("Convert to SRI and rename to `{target}`"),
    )
  } else {
    let message = match found.rename(place) {
      Some(target) if found.kind == Kind::DeprecatedName => {
        format!("obsolete `{name}` (`{target}` already set)")
      },
      Some(target) => format!("use SRI for `{name}` (`{target}` already set)"),
      None => format!("use SRI for `{name}`"),
    };
    (message, String::from("Convert to SRI"))
  };
  let diagnostic = context.report(value_range, message);
  if found.kind == Kind::DeprecatedName {
    diagnostic.tag(Tag::Deprecated);
  }
  diagnostic.fix(if safe {
    Fix::safe(title, edits)
  } else {
    Fix::unsafe_(title, edits)
  });
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Kind {
  // Hex, Nix base32 or base64 without an algorithm.
  Bare,
  // The old `algo:` prefix.
  Prefixed,
  // The attribute itself was dropped, regardless of the value.
  DeprecatedName,
}

struct Found {
  hash:      Hash,
  kind:      Kind,
  attribute: &'static str,
}

impl Found {
  fn rename(&self, place: Place) -> Option<&'static str> {
    match self.attribute {
      "sha256" | "sha512" | "sha1" if place == Place::Fetcher => Some("hash"),
      "cargoSha256" => Some("cargoHash"),
      "vendorSha256" => Some("vendorHash"),
      _ => None,
    }
  }
}

fn recognise(
  name: &str,
  text: &str,
  place: Place,
  algorithm_attribute: impl FnOnce() -> Option<String>,
) -> Option<Found> {
  let not_placeholder = |hash: Hash| hash.bytes.iter().any(|byte| *byte != 0).then_some(hash);
  let (algorithm, attribute) = match name {
    "sha256" => (HashAlgorithm::Sha256, "sha256"),
    "sha512" => (HashAlgorithm::Sha512, "sha512"),
    "sha1" => (HashAlgorithm::Sha1, "sha1"),
    "cargoSha256" | "vendorSha256" => {
      let hash = decode_legacy(text, HashAlgorithm::Sha256)
        .or_else(|| nib_analysis::hash::parse_sri(text))?;
      let attribute = if name == "cargoSha256" {
        "cargoSha256"
      } else {
        "vendorSha256"
      };
      return Some(Found {
        hash,
        kind: Kind::DeprecatedName,
        attribute,
      });
    },
    "hash" => {
      let (hash, kind) = if let Some(hash) = parse_prefixed(text) {
        (hash, Kind::Prefixed)
      } else if place == Place::Fetcher {
        (decode_legacy(text, HashAlgorithm::Sha256)?, Kind::Bare)
      } else {
        return None;
      };
      return Some(Found {
        hash: not_placeholder(hash)?,
        kind,
        attribute: "hash",
      });
    },
    "outputHash" => {
      let algorithm = HashAlgorithm::from_name(&algorithm_attribute()?)?;
      (algorithm, "outputHash")
    },
    _ => return None,
  };
  Some(Found {
    hash: not_placeholder(decode_legacy(text, algorithm)?)?,
    kind: Kind::Bare,
    attribute,
  })
}
