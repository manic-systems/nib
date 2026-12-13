use std::{collections::HashMap, ffi::OsString};

pub(crate) fn environment(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + use<> {
  let map = pairs
    .iter()
    .map(|(name, value)| ((*name).to_owned(), OsString::from(value)))
    .collect::<HashMap<_, _>>();
  move |name| map.get(name).cloned()
}
