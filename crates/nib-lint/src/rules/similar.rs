pub use strsim::osa_distance as edit_distance;

// Allow a second edit only for names of at least six characters.
pub(super) fn closest<'a>(
  name: &str,
  candidates: impl IntoIterator<Item = &'a str>,
) -> Option<&'a str> {
  let length = name.chars().count();
  let limit = (length / 3).clamp(1, 2);
  candidates
    .into_iter()
    // Filter by byte length before computing the distance.
    .filter(|candidate| candidate.len().abs_diff(name.len()) <= limit)
    .map(|candidate| (edit_distance(name, candidate), candidate))
    .filter(|(distance, _)| *distance <= limit)
    .min()
    .map(|(_, candidate)| candidate)
}
