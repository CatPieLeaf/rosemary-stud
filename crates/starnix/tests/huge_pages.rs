//! Its own test binary: turning huge pages off lasts for the whole process.

#[cfg(target_os = "linux")]
#[test]
fn huge_pages_are_refused_once_disabled() {
    starnix::memory::disable_huge_pages().expect("PR_SET_THP_DISABLE");
    assert!(!starnix::memory::huge_pages_allowed());
}
