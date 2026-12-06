//! Bounded thread-pool helpers for deterministic per-file parallel processing.

use rayon::prelude::*;

/// Apply `f` to every element of `items`, returning outputs in input order.
///
/// Runs sequentially when `parallel` is `false` or when the slice is too small
/// to amortize parallel scheduling overhead.
pub(crate) fn map_items<T, R, F>(items: &[T], parallel: bool, f: F) -> Vec<R>
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> R + Sync,
{
    if items.is_empty() {
        return Vec::new();
    }

    if !parallel || items.len() < 4 {
        return items.iter().map(f).collect();
    }

    items.par_iter().map(|item| f(item)).collect()
}
