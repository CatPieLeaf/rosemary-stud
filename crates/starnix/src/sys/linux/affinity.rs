use std::cell::Cell;
use std::sync::OnceLock;

thread_local! {
    static BEFORE: Cell<Option<libc::cpu_set_t>> = const { Cell::new(None) };
}

const CPUS: usize = libc::CPU_SETSIZE as usize;

#[derive(Clone, Copy)]
pub struct Unrestricted(libc::cpu_set_t);

impl Unrestricted {
    pub fn apply(self) {
        set(&self.0);
    }
}

pub fn prefer_performance(on: bool) {
    let Some(cores) = performance_cores() else {
        return;
    };
    match (on, BEFORE.get()) {
        (true, None) => {
            if let Some(before) = current()
                && let Some(narrowed) = intersection(&before, cores)
                && set(&narrowed)
            {
                BEFORE.set(Some(before));
            }
        }
        (false, Some(before)) if set(&before) => BEFORE.set(None),
        _ => {}
    }
}

pub fn unrestricted() -> Option<Unrestricted> {
    BEFORE.get().map(Unrestricted)
}

fn performance_cores() -> Option<&'static libc::cpu_set_t> {
    static CORES: OnceLock<Option<libc::cpu_set_t>> = OnceLock::new();
    CORES
        .get_or_init(|| {
            // Only a hybrid CPU publishes both kinds.
            std::fs::metadata("/sys/devices/cpu_atom/cpus").ok()?;
            parse_list(&std::fs::read_to_string("/sys/devices/cpu_core/cpus").ok()?)
        })
        .as_ref()
}

/// The kernel's CPU list format, such as `0-7,16`.
fn parse_list(list: &str) -> Option<libc::cpu_set_t> {
    let mut set = empty();
    for part in list.trim().split(',') {
        let (first, last) = part.split_once('-').unwrap_or((part, part));
        let (first, last) = (first.parse::<usize>().ok()?, last.parse::<usize>().ok()?);
        if first > last || last >= CPUS {
            return None;
        }
        for cpu in first..=last {
            // SAFETY: `cpu` is inside the set.
            unsafe { libc::CPU_SET(cpu, &mut set) };
        }
    }
    Some(set)
}

fn empty() -> libc::cpu_set_t {
    // SAFETY: a CPU set is a plain bit array.
    unsafe { std::mem::zeroed() }
}

/// The CPUs in both sets, or `None` if there are none.
fn intersection(a: &libc::cpu_set_t, b: &libc::cpu_set_t) -> Option<libc::cpu_set_t> {
    let mut both = empty();
    let mut any = false;
    for cpu in 0..CPUS {
        // SAFETY: `cpu` is inside each set.
        unsafe {
            if libc::CPU_ISSET(cpu, a) && libc::CPU_ISSET(cpu, b) {
                libc::CPU_SET(cpu, &mut both);
                any = true;
            }
        }
    }
    any.then_some(both)
}

fn current() -> Option<libc::cpu_set_t> {
    let mut set = empty();
    // SAFETY: a writable set of the size passed; 0 names the calling thread.
    let read = unsafe { libc::sched_getaffinity(0, size_of_val(&set), &mut set) };
    (read == 0).then_some(set)
}

fn set(cpus: &libc::cpu_set_t) -> bool {
    // SAFETY: a readable set of the size passed; 0 names the calling thread.
    unsafe { libc::sched_setaffinity(0, size_of_val(cpus), cpus) == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn members(set: &libc::cpu_set_t) -> Vec<usize> {
        // SAFETY: every index is inside the set.
        (0..CPUS)
            .filter(|&cpu| unsafe { libc::CPU_ISSET(cpu, set) })
            .collect()
    }

    #[test]
    fn reads_the_kernel_cpu_list() {
        assert_eq!(members(&parse_list("0-2,5\n").unwrap()), [0, 1, 2, 5]);
        assert!(parse_list("").is_none());
        assert!(parse_list("3-1").is_none());
    }

    #[test]
    fn narrowing_never_adds_a_cpu_and_never_empties() {
        let allowed = parse_list("0-3").unwrap();
        let cores = parse_list("2-7").unwrap();
        assert_eq!(members(&intersection(&allowed, &cores).unwrap()), [2, 3]);
        assert!(intersection(&allowed, &parse_list("8").unwrap()).is_none());
    }
}
