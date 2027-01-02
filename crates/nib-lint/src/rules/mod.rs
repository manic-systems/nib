//! Register each rule in `RULES` and put its explanation in `docs/<name>.md`.

macro_rules! define_rule {
  (
    $(#[$attribute:meta])*
    $static:ident {
      name: $name:literal,
      summary: $summary:literal,
      category: $category:ident,
      $(default: $default:ident($severity:ident),)?
      $(origin: $origin:literal,)?
      check: $($check:tt)+
    }
  ) => {
    $(#[$attribute])*
    pub(crate) static $static: $crate::Rule = $crate::Rule {
      meta:  $crate::RuleMeta {
        name:        $name,
        summary:     $summary,
        explanation: include_str!(concat!("docs/", $name, ".md")),
        category:    $crate::Category::$category,
        default:     define_rule!(@default $($default $severity)?),
        origin:      define_rule!(@origin $($origin)?),
      },
      check: define_rule!(@check $($check)+),
    };
  };
  (@default) => {
    $crate::RuleDefault::On($crate::Severity::Warning)
  };
  (@default $default:ident $severity:ident) => {
    $crate::RuleDefault::$default($crate::Severity::$severity)
  };
  (@origin) => {
    None
  };
  (@origin $origin:literal) => {
    Some($origin)
  };
  (@check shellcheck $(,)?) => {
    $crate::RuleCheck::ShellCheck
  };
  (@check derivation($check:expr) $(,)?) => {
    $crate::RuleCheck::Derivation($check)
  };
  (@check command($names:expr, $check:expr) $(,)?) => {
    $crate::RuleCheck::Command($names, $check)
  };
  (@check file($check:expr) $(,)?) => {
    $crate::RuleCheck::File($check)
  };
  (@check nodes($($kind:ident),+ => $check:expr) $(,)?) => {
    $crate::RuleCheck::Node(&[$(::nib_analysis::nixon::SyntaxKind::$kind),+], $check)
  };
  (@check ast($type:ident => $check:expr) $(,)?) => {
    $crate::RuleCheck::Node(&[::nib_analysis::nixon::SyntaxKind::$type], |context, node| {
      if let Some(node) =
        <::nib_analysis::nixon::ast::$type<'_, '_> as ::nib_analysis::nixon::ast::AstNode>::cast(
          node,
        )
      {
        $check(context, node);
      }
    })
  };
}

mod prelude {
  pub(crate) use nib_analysis::{
    nixon::{Element, Node, SyntaxKind, TextRange, TokenNode, ast::*},
    syntax::{
      component_element,
      component_range,
      first_significant_token,
      has_comment,
      has_comment_outside,
      identifier_reference,
      is_comment,
      is_recursive_set,
      last_significant_token,
      previous_significant,
      single_name,
      trimmed_range,
    },
  };

  pub(crate) use crate::{
    Context,
    Fix,
    Tag,
    TextEdit,
    edit::{remove_entry, replace_node, trimmed_text},
  };
}

mod boolean;
mod call_arguments;
mod cmake_flags;
mod collapsible_let;
mod deprecated;
mod deprecated_flake_output;
mod disabled_tests;
mod duplicate_flake_input;
mod empty;
mod eta_reduction;
mod evaluation;
mod fetcher_tag;
mod final_attrs;
mod flake_invisible_path;
mod impure;
mod ineffective;
mod legacy_hash;
mod list_application;
mod manual_enable_option;
mod manual_inherit;
mod manual_optionals;
mod merge_rec_attrset;
mod missing_phase_hook;
mod mkderivation_typo;
mod module_imports_recursion;
mod packages;
mod paths;
mod phases;
mod redundant_builder_default;
mod redundant_pattern_bind;
mod repeated_keys;
mod self_reference;
mod shadowed;
pub(crate) mod shellcheck;
mod similar;
mod substitute;
mod support;
mod syntax;
mod undefined_variable;
mod unimported_file;
mod unknown_builtin;
mod unknown_option;
mod unpinned_fetch;
mod unqualified_lib_function;
mod unused;
mod unused_binding;
mod unused_flake_input;
mod unused_named_parameter;
mod useless_has_attr;
mod useless_parens;
mod with;
mod wrapper;

pub use final_attrs::final_attrs_fix;
pub use similar::edit_distance;
pub(crate) use syntax::has_syntax_errors;

use crate::Rule;

// Registry order also determines the order of checks within each group.
pub(crate) static RULES: &[&Rule] = &[
  // Syntax: always on.
  &syntax::SYNTAX_ERROR,
  &syntax::DUPLICATE_ATTRIBUTE,
  &syntax::CONFLICTING_ATTRIBUTE,
  &syntax::DUPLICATE_PARAMETER,
  &syntax::DYNAMIC_ATTRIBUTE_IN_LET,
  &syntax::DYNAMIC_ATTRIBUTE_IN_INHERIT,
  &syntax::NUMBER_OUT_OF_RANGE,
  &syntax::PATH_TRAILING_SLASH,
  &syntax::PIPE_OPERATOR_DISABLED,
  // Correctness.
  &call_arguments::CALL_ARGUMENTS,
  // The specific hook diagnostic takes precedence over a disabled input list.
  &phases::UNREACHABLE_SETUP_HOOK,
  &phases::MISPLACED_SETUP_HOOK,
  &ineffective::INEFFECTIVE_BUILDER_ARGUMENT,
  &phases::OVERWRITTEN_BUILDER_ARGUMENT,
  &phases::PHASE_HOOK_ORDER,
  &phases::LATE_PHASE_SWITCH,
  &phases::GATED_CHECK_INPUTS,
  &wrapper::INVALID_WRAPPER_ARGUMENTS,
  &substitute::SUBSTITUTE_MISSING_FILE,
  &substitute::SOURCE_MISMATCH,
  &disabled_tests::UNMATCHABLE_DISABLED_TEST,
  &disabled_tests::MISSING_DISABLED_TEST,
  &shellcheck::SHELLCHECK,
  &undefined_variable::UNDEFINED_VARIABLE,
  &self_reference::SELF_REFERENCE,
  &list_application::LIST_APPLICATION,
  &shadowed::SHADOWED_BUILTIN,
  &shadowed::SHADOWED_BINDING,
  &with::AMBIGUOUS_WITH,
  &unknown_builtin::UNKNOWN_BUILTIN,
  &unknown_option::UNKNOWN_OPTION,
  &packages::UNKNOWN_PACKAGE,
  &evaluation::EVALUATION_ERROR,
  &evaluation::EVALUATION_WARNING,
  &impure::IMPURE_IN_FLAKE,
  &impure::IMPURE_DEFAULT_ARGUMENT,
  &flake_invisible_path::FLAKE_INVISIBLE_PATH,
  &module_imports_recursion::MODULE_IMPORTS_RECURSION,
  &mkderivation_typo::MKDERIVATION_TYPO,
  &unpinned_fetch::UNPINNED_FETCH,
  &paths::WHOLE_TREE_SOURCE,
  &merge_rec_attrset::MERGE_REC_ATTRSET,
  &duplicate_flake_input::DUPLICATE_FLAKE_INPUT,
  // Dead code.
  &unused_binding::UNUSED_BINDING,
  &unused_named_parameter::UNUSED_NAMED_PARAMETER,
  &unused::UNUSED_PARAMETER,
  &unused::UNUSED_ALIAS,
  &with::UNUSED_WITH,
  &unused::UNUSED_REC,
  &unused_flake_input::UNUSED_FLAKE_INPUT,
  &unimported_file::UNIMPORTED_FILE,
  // Style.
  &cmake_flags::MANUAL_CMAKE_FLAG,
  &fetcher_tag::FETCHER_TAG,
  &final_attrs::PREFER_FINAL_ATTRS,
  &missing_phase_hook::MISSING_PHASE_HOOK,
  &redundant_builder_default::REDUNDANT_BUILDER_DEFAULT,
  &empty::EMPTY_LET,
  &empty::EMPTY_INHERIT,
  &manual_inherit::MANUAL_INHERIT,
  &manual_inherit::MANUAL_INHERIT_FROM,
  &manual_optionals::MANUAL_OPTIONALS,
  &manual_optionals::MANUAL_OPTIONAL_ATTRS,
  &manual_enable_option::MANUAL_ENABLE_OPTION,
  &collapsible_let::COLLAPSIBLE_LET,
  &useless_parens::USELESS_PARENS,
  &boolean::BOOL_SIMPLIFICATION,
  &useless_has_attr::USELESS_HAS_ATTR,
  &empty::EMPTY_LIST_CONCAT,
  &repeated_keys::REPEATED_KEYS,
  &boolean::BOOL_COMPARISON,
  &eta_reduction::ETA_REDUCTION,
  &empty::EMPTY_PATTERN,
  &redundant_pattern_bind::REDUNDANT_PATTERN_BIND,
  &unqualified_lib_function::UNQUALIFIED_LIB_FUNCTION,
  // Deprecated.
  &substitute::DEPRECATED_SUBSTITUTE,
  &deprecated::DEPRECATED_URL_LITERAL,
  &deprecated::DEPRECATED_TO_PATH,
  &deprecated_flake_output::DEPRECATED_FLAKE_OUTPUT,
  &deprecated::LEGACY_LET,
  &deprecated::OR_AS_IDENTIFIER,
  &legacy_hash::LEGACY_HASH,
  &packages::PACKAGE_ALIAS,
];
