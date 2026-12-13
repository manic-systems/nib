//! Standard stdenv phases, their guards and registered scripts.

use std::{borrow::Cow, collections::BTreeSet};

use nixon::ast::{AstNode as _, BinaryOperator, Binding, Expression};

use crate::{
  callee::{self, Derivation},
  resolve::unparenthesise,
  syntax,
};

// Keep each standard phase's spelling, hook pair and runPhase guard together.
macro_rules! phases {
  ($($id:ident $name:ident $switch:ident $enabled:literal),+ $(,)?) => {
    /// Standard stdenv phases. Custom scripts have no implicit hooks or gate.
    #[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
    pub enum Phase {
      $(#[doc = stringify!($name)] $id),+
    }

    impl Phase {
      /// Order used by stdenv's definePhases.
      pub const ALL: &'static [Self] = &[$(Self::$id),+];

      /// Recognise both a phase body and its pre/post hooks.
      #[must_use]
      pub fn of_script(name: &str) -> Option<Self> {
        match name {
          $(stringify!($name) | concat!("pre", stringify!($id)) | concat!("post", stringify!($id)) => Some(Self::$id),)+
          _ => None,
        }
      }

      /// Attribute replacing the standard phase.
      #[must_use]
      pub const fn name(self) -> &'static str {
        match self { $(Self::$id => stringify!($name)),+ }
      }

      /// Capitalised phase name used in hook and flag names.
      #[must_use]
      pub const fn stem(self) -> &'static str {
        match self { $(Self::$id => stringify!($id)),+ }
      }

      /// Hooks in execution order.
      #[must_use]
      pub const fn hooks(self) -> [&'static str; 2] {
        match self { $(Self::$id => [concat!("pre", stringify!($id)), concat!("post", stringify!($id))]),+ }
      }

      /// Switch and the value required to run the phase.
      #[must_use]
      pub const fn gate(self) -> (&'static str, bool) {
        match self { $(Self::$id => (stringify!($switch), $enabled)),+ }
      }
    }
  };
}

phases! {
  Unpack unpackPhase dontUnpack false,
  Patch patchPhase dontPatch false,
  Configure configurePhase dontConfigure false,
  Build buildPhase dontBuild false,
  Check checkPhase doCheck true,
  Install installPhase dontInstall false,
  Fixup fixupPhase dontFixup false,
  InstallCheck installCheckPhase doInstallCheck true,
  Dist distPhase doDist true,
}

/// Paired native and host dependency lists.
#[derive(Clone, Copy)]
pub struct Inputs {
  /// Programs run on the build machine.
  pub native: &'static str,
  /// Libraries for the host platform.
  pub host:   &'static str,
}

/// Ordinary build dependencies.
pub const BUILD: Inputs = Inputs {
  native: "nativeBuildInputs",
  host:   "buildInputs",
};
/// Dependencies propagated to downstream packages.
pub const PROPAGATED: Inputs = Inputs {
  native: "propagatedNativeBuildInputs",
  host:   "propagatedBuildInputs",
};
/// Dependencies selected by doCheck.
pub const CHECK: Inputs = Inputs {
  native: "nativeCheckInputs",
  host:   "checkInputs",
};
/// Dependencies selected by doInstallCheck.
pub const INSTALL_CHECK: Inputs = Inputs {
  native: "nativeInstallCheckInputs",
  host:   "installCheckInputs",
};

impl Phase {
  /// Inputs gated by this phase's test switch.
  #[must_use]
  pub const fn test_inputs(self) -> Option<Inputs> {
    match self {
      Self::Check => Some(CHECK),
      Self::InstallCheck => Some(INSTALL_CHECK),
      _ => None,
    }
  }
}

/// Test dependency lists and their stdenv gates, before builder rewrites.
pub fn test_inputs() -> impl Iterator<Item = (&'static str, Phase)> {
  Phase::ALL
    .iter()
    .copied()
    .filter_map(|p| Some((p.test_inputs()?, p)))
    .flat_map(|(inputs, p)| [(inputs.native, p), (inputs.host, p)])
}

/// Direct inputs recognised by the shell and package actions.
pub fn inputs() -> impl Iterator<Item = Inputs> {
  std::iter::once(BUILD)
    .chain(Phase::ALL.iter().filter_map(|p| p.test_inputs()))
    .chain([PROPAGATED])
}

/// A script binding, including explicitly registered custom phases.
pub struct PhaseBinding<'a> {
  /// Name as written in the derivation.
  pub name:    Cow<'a, str>,
  /// Standard phase owning this body or hook, if any.
  pub phase:   Option<Phase>,
  /// Nix source.
  pub binding: Binding<'a, 'a>,
}

impl PhaseBinding<'_> {
  /// Native dependency list for a command used in this body or hook.
  #[must_use]
  pub fn native_input(&self) -> &'static str {
    self
      .phase
      .and_then(Phase::test_inputs)
      .map_or(BUILD.native, |inputs| inputs.native)
  }

  /// Only overriding a standard phase body replaces stdenv's hook calls.
  #[must_use]
  pub fn body(&self) -> Option<Phase> {
    self.phase.filter(|p| p.name() == self.name)
  }
}

/// Collects literal list items through `++`, `let`, `with` and parentheses.
/// Skips expressions whose items are unknown.
#[must_use]
pub fn items<'a>(value: Expression<'a, 'a>) -> Vec<Expression<'a, 'a>> {
  let mut result = Vec::new();
  let mut stack = vec![value];
  while let Some(value) = stack.pop() {
    match Expression::cast(unparenthesise(value.syntax())) {
      Some(Expression::List(list)) => result.extend(list.items()),
      Some(Expression::With(with)) => stack.extend(with.body()),
      Some(Expression::LetIn(expr)) => stack.extend(expr.body()),
      Some(Expression::Binary(op)) if op.operator() == Some(BinaryOperator::Concatenate) => {
        stack.extend(op.right());
        stack.extend(op.left());
      },
      _ => {},
    }
  }
  result
}

// A phase-like suffix alone does not register a custom script.
#[must_use]
fn registered(drv: Derivation<'_>) -> BTreeSet<String> {
  let mut names = BTreeSet::new();
  for binding in drv.attrs.syntax().child_nodes().filter_map(Binding::cast) {
    let (Some((key, _)), Some(value)) = (callee::single_name(binding), binding.value()) else {
      continue;
    };
    if key != "phases"
      && !(key.ends_with("Phases")
        && callee::argument_kind(&key) == Some(callee::ArgumentKind::Core))
    {
      continue;
    }
    if let Some(list) = syntax::literal_string(value.syntax()) {
      names.extend(list.split_whitespace().map(str::to_owned));
    } else {
      names.extend(
        items(value)
          .into_iter()
          .filter_map(|item| syntax::literal_string(item.syntax())),
      );
    }
  }
  names
}

/// Yields standard bodies, hooks and explicitly registered scripts in source
/// order.
pub fn scripts(drv: Derivation<'_>) -> impl Iterator<Item = PhaseBinding<'_>> {
  let names = registered(drv);
  drv
    .attrs
    .syntax()
    .child_nodes()
    .filter_map(Binding::cast)
    .filter_map(move |binding| {
      let (name, _) = callee::single_name(binding)?;
      let phase = Phase::of_script(&name);
      (phase.is_some() || names.contains(name.as_ref())).then_some(PhaseBinding {
        name,
        phase,
        binding,
      })
    })
}
