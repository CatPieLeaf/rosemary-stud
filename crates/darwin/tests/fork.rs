//! `fork` while other threads are in the Mach layer. The child binds its
//! control port before `fork` returns, so a lock it inherited held would leave
//! it there for ever.
#![cfg(target_os = "linux")]

use std::sync::mpsc;
use std::time::{Duration, Instant};

use darwin::mach::wire::Receiver;
use darwin::mach::{senders, space};
use machish::fixups::{LibraryRef, SymbolRef};
use machish::resolve::SymbolProvider;

const FORKS: usize = 200;
const CHILD_TIMEOUT: Duration = Duration::from_secs(5);
const TEST_TIMEOUT: Duration = Duration::from_secs(60);

#[test]
fn a_fork_child_does_not_inherit_a_held_mach_lock() {
    let symbol = SymbolRef {
        name: "_fork",
        library: LibraryRef::Flat,
        weak_import: false,
    };
    let address = darwin::provider().resolve(&symbol).expect("_fork").addr;
    // SAFETY: `_fork` is published as `pid_t fork(void)`.
    let fork: unsafe extern "C" fn() -> libc::pid_t =
        unsafe { std::mem::transmute(address as usize) };

    let symbol = SymbolRef { name: "_madvise", ..symbol };
    let address = darwin::provider().resolve(&symbol).expect("_madvise").addr;
    // SAFETY: `_madvise` is published as `int madvise(void *, size_t, int)`.
    let madvise: unsafe extern "C" fn(*mut libc::c_void, usize, i32) -> i32 =
        unsafe { std::mem::transmute(address as usize) };
    // Taking memory back only looks it up, with no system call to wait in.
    const FREE_REUSE: i32 = 8;
    // SAFETY: the advice touches no memory.
    let take = move || unsafe { madvise(std::ptr::null_mut(), 4096, FREE_REUSE) };

    // The senders registry, the port space, and a receive right's destruction,
    // which takes the second and then the first. They run until the process ends.
    std::thread::spawn(|| {
        loop {
            senders::request(0, None, 0);
        }
    });
    std::thread::spawn(|| {
        loop {
            space::destroy(space::insert_send_once(1));
        }
    });
    std::thread::spawn(|| {
        loop {
            space::destroy(space::insert_receive(Receiver::bind().expect("a port")));
        }
    });

    // An allocator taking memory it had handed back to the system.
    std::thread::spawn(move || {
        loop {
            take();
        }
    });

    // On a thread of its own, so that a deadlock in the parent fails too.
    let (done, finished) = mpsc::channel();
    let forking = std::thread::spawn(move || {
        for round in 0..FORKS {
            // SAFETY: the child only exits.
            let child = unsafe { fork() };
            if child == 0 {
                take();
                // SAFETY: ends the child without the test harness's cleanup.
                unsafe { libc::_exit(0) };
            }
            assert!(child > 0, "fork");
            let deadline = Instant::now() + CHILD_TIMEOUT;
            let mut status = 0;
            // SAFETY: the child just forked, and a live local for the status.
            while unsafe { libc::waitpid(child, &mut status, libc::WNOHANG) } == 0 {
                if Instant::now() > deadline {
                    // SAFETY: as above.
                    unsafe {
                        libc::kill(child, libc::SIGKILL);
                        libc::waitpid(child, &mut status, 0);
                    }
                    panic!("fork child {round} never returned from fork");
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(status, 0, "fork child {round}");
        }
        done.send(()).expect("the test is waiting");
    });
    let waited = finished.recv_timeout(TEST_TIMEOUT);
    assert_ne!(
        waited,
        Err(mpsc::RecvTimeoutError::Timeout),
        "fork itself hung"
    );
    forking.join().expect("the forking thread");
}
