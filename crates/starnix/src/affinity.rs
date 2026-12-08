//! Which of this machine's CPUs the calling thread runs on.

use crate::sys;

/// A thread's CPUs from before [`prefer_performance`] narrowed them.
pub use sys::affinity::Unrestricted;

/// Keep the calling thread on the performance cores of a hybrid CPU, or give it
/// back what it had. Does nothing where the host does not say which they are.
pub fn prefer_performance(on: bool) {
    sys::affinity::prefer_performance(on)
}

/// What a thread started by this one should be given, since it would otherwise
/// inherit a narrowing nothing asked of it.
pub fn unrestricted() -> Option<Unrestricted> {
    sys::affinity::unrestricted()
}
