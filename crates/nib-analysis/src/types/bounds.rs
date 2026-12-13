//! Inference limits. Exceeding a limit discards information locally.

/// Wider unions collapse to `Unknown`.
pub const MAX_UNION: usize = 8;

/// Skip element inference for longer lists.
pub const MAX_LIST_ITEMS: usize = 256;

/// Maximum nesting of argument environments. Deeper arguments become
/// unknown to stop recursive calls such as `f (n - 1)`.
pub const MAX_ENV_DEPTH: u8 = 8;

/// Levels of structure matched when instantiating a signature.
pub const MAX_MATCH_DEPTH: usize = 8;

/// When matching `{ [String] :: a }`, leave `a` unknown for open sets
/// and sets with more than this many fields.
pub const MAX_MATCH_FIELDS: usize = 64;

/// Levels of attribute paths recorded from a parameter's uses, as in
/// `x.a.b.c.d`.
pub const MAX_USE_DEPTH: usize = 4;

/// Attributes recorded per level from a parameter's uses.
pub const MAX_USE_FIELDS: usize = 64;

/// Maximum name and argument hops when resolving a static path or string.
/// Stops cycles such as `let a = b; b = a; in import a`.
pub const MAX_PATH_HOPS: u32 = 32;

/// Ignore signatures longer than this many bytes in doc comments.
pub const MAX_SIGNATURE_LENGTH: usize = 1024;
