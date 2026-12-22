//! Runs work on all CPU cores.

use crate::error::Result;

/// Runs `f` on worker threads and `sink` on the calling thread, in no fixed order. An error
/// from `sink` stops the workers and is returned.
#[expect(unused_variables)]
pub fn for_each<T: Sync, R: Send>(
    items: &[T],
    f: impl Fn(&T) -> R + Sync,
    sink: impl FnMut(R) -> Result<()>,
) -> Result<()> {
    todo!()
}
