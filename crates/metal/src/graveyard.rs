//! Resources a command buffer may still name, kept until it is done.
//!
//! Metal has a command buffer hold every resource encoded into it. Counting each of
//! them is what that costs on a Mac: a program names thousands a frame, and every one
//! is looked up, touched and listed on its own rendering thread. Here nothing is done
//! when a resource is named. One that loses its last reference is buried instead of
//! freed, and freed once every command buffer opened before that has finished - the
//! only ones that can have named it.
use std::collections::VecDeque;
use std::sync::Mutex;

use objc::object::Id;

use crate::resource::Modified;

struct Graves {
    next: u64,
    /// The command buffers not yet known to be done, oldest first, and whether each is.
    open: VecDeque<(u64, bool)>,
    /// Dead resources, and the newest command buffer that can have named each.
    buried: VecDeque<(u64, usize)>,
    /// How many of `buried`, from the front, have had their last changes taken.
    settled: usize,
}

static GRAVES: Mutex<Graves> = Mutex::new(Graves {
    next: 1,
    open: VecDeque::new(),
    buried: VecDeque::new(),
    settled: 0,
});

fn graves() -> std::sync::MutexGuard<'static, Graves> {
    GRAVES.lock().unwrap_or_else(|e| e.into_inner())
}

/// A command buffer's time from being made to being done.
pub(crate) struct Epoch(u64);

impl Epoch {
    pub fn open() -> Self {
        let mut graves = graves();
        let serial = graves.next;
        graves.next += 1;
        graves.open.push_back((serial, false));
        Self(serial)
    }

    /// Takes the buffer ranges the program changed, for the command buffer this is of
    /// to carry. Buffers which died with changes in the list stay until it is done.
    pub fn take_modified(&self, gpu: &crate::gpu::Gpu) -> Vec<Modified> {
        let mut graves = graves();
        let (modified, others) = crate::resource::take_modified(gpu);
        if !modified.is_empty() {
            let settled = graves.settled;
            for (until, _) in graves.buried.iter_mut().skip(settled) {
                *until = (*until).max(self.0);
            }
            graves.settled = graves.buried.len();
        }
        if others {
            // Nothing can name a dead buffer of another device's again either, and its
            // changes would outlive the grave it was just settled in.
            let dead: Vec<usize> = graves.buried.iter().map(|&(_, object)| object).collect();
            crate::resource::forget_modified(&dead);
        }
        modified
    }
}

impl Drop for Epoch {
    fn drop(&mut self) {
        let mut graves = graves();
        if let Ok(at) = graves
            .open
            .binary_search_by_key(&self.0, |(serial, _)| *serial)
        {
            graves.open[at].1 = true;
        }
        while graves.open.front().is_some_and(|(_, done)| *done) {
            graves.open.pop_front();
        }
        let oldest = graves.open.front().map_or(u64::MAX, |(serial, _)| *serial);
        let mut dead = Vec::new();
        while graves
            .buried
            .front()
            .is_some_and(|(until, _)| *until < oldest)
        {
            dead.extend(graves.buried.pop_front().map(|(_, object)| object));
        }
        graves.settled = graves.settled.saturating_sub(dead.len());
        crate::resource::forget_modified(&dead);
        drop(graves);
        for object in dead {
            objc::arc::deallocate(object as Id);
        }
    }
}

/// Takes a resource that lost its last reference; false when it can go at once.
pub(crate) fn bury(object: Id) -> bool {
    crate::resource::leave_heap(object);
    let mut graves = graves();
    let Some(&(newest, _)) = graves.open.back() else {
        crate::resource::forget_modified(&[object as usize]);
        return false;
    };
    graves.buried.push_back((newest, object as usize));
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How many of `objects` still wait to be freed.
    fn waiting(objects: &[usize]) -> usize {
        let graves = graves();
        let buried = |object| graves.buried.iter().any(|&(_, other)| other == object);
        objects.iter().filter(|&&object| buried(object)).count()
    }

    #[test]
    fn a_dead_resource_waits_for_the_command_buffers_that_can_have_named_it() {
        foundation::bootstrap();
        let dead = || {
            let class = objc::class::lookup(c"NSObject").expect("the root class");
            objc::object::create_instance(class, 0)
        };
        let (first, second) = (Epoch::open(), Epoch::open());
        let early = dead();
        assert!(bury(early));
        let third = Epoch::open();
        let late = dead();
        assert!(bury(late));
        let both = [early as usize, late as usize];
        // Finished out of order: the oldest still holds everything.
        drop(second);
        assert_eq!(waiting(&both), 2);
        drop(first);
        // Command buffers of other tests may hold it longer, never shorter.
        assert_eq!(waiting(&both[1..]), 1);
        drop(third);
    }
}
