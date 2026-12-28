//! Holding the Mach layer's locks across `fork`.
//!
//! The child has only the forking thread, so a lock another thread held would
//! stay held in it for ever, and the child takes these before `fork` returns.

use std::any::Any;
use std::cell::Cell;
use std::sync::Once;

thread_local! {
    static HELD: Cell<Option<Box<dyn Any>>> = const { Cell::new(None) };
}

extern "C" fn before_fork() {
    // The port space before the senders: a receive right dropped from the
    // space is untracked with the space still locked.
    HELD.set(Some(Box::new((
        super::space::hold_for_fork(),
        super::senders::hold_for_fork(),
        super::handoff::hold_for_fork(),
        #[cfg(target_os = "linux")]
        crate::freed::hold_for_fork(),
    ))));
}

/// In the parent and the child alike.
extern "C" fn after_fork() {
    drop(HELD.take());
}

/// Register the handlers, once. Before the guest installs any, so that its own
/// run with these locks free, as they would with Darwin's kernel.
pub(crate) fn guard() {
    static REGISTERED: Once = Once::new();
    REGISTERED.call_once(|| {
        // SAFETY: two `void (void)` functions that live forever.
        unsafe { libc::pthread_atfork(Some(before_fork), Some(after_fork), Some(after_fork)) };
    });
}
