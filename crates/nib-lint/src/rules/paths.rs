use super::prelude::*;

define_rule! {
  WHOLE_TREE_SOURCE {
    name: "whole-tree-source",
    summary: "Unfiltered source directory",
    category: Correctness,
    default: On(Hint),
    check: ast(Binding => whole_tree_source),
  }
}

fn whole_tree_source<'a>(context: &mut Context<'a>, binding: Binding<'a, 'a>) {
  let Some((name, _)) = binding.path().and_then(single_name) else {
    return;
  };
  if name != "src" {
    return;
  }
  let Some(Expression::Literal(value)) = binding.value() else {
    return;
  };
  if trimmed_text(context.text(), value.syntax()) != "./." {
    return;
  }
  context.report(
    trimmed_range(binding.syntax()),
    "filter `src` to avoid rebuilds on unrelated changes",
  );
}
