use static_init::dynamic;

use crate::{
    errno::{self, DARWIN_ENOSYS},
    mach,
    syscall::numbers::{self, SYSCALL_CLASS_MACH, SYSCALL_CLASS_UNIX},
};

/// Calls a shim that reports failure C-style, `-1` with the reason in `errno`,
/// on guest registers narrowed to its parameter types, and answers as the raw
/// syscall would. `errno` itself is left alone by the caller's `errno::Held`.
macro_rules! unix_call {
    (unsafe $($function:ident)::+ ($($arg:expr),* $(,)?)) => {
        match unsafe { $($function)::+($($arg as _),*) } as i64 {
            -1 => Err(errno::guest_errno()),
            value => Ok(value as u64),
        }
    };
}

#[derive(Copy, Clone, Eq, PartialEq, PartialOrd, Ord)]
enum SyscallTracingMode {
    None,
    All,
    Unknown,
}

fn get_syscall_tracing_mode() -> SyscallTracingMode {
    #[dynamic]
    static MODE: SyscallTracingMode = {
        match std::env::var("ROSEMARY_SYSCALL_TRACE").as_deref() {
            Ok("all") => SyscallTracingMode::All,
            Ok("unknown") => SyscallTracingMode::Unknown,
            _ => SyscallTracingMode::None,
        }
    };

    *MODE
}

/// BSD calls whose kernel arguments are exactly their C function's, answered by
/// the function of that name a native guest would bind; `wide` is a 64-bit result, else an
/// `int`. A `_nocancel` twin is the same call.
const BY_NAME: &[(u32, &str, bool)] = {
    use numbers::bsd::*;
    &[
        (SYS_read, "read", true),
        (SYS_read_nocancel, "read", true),
        (SYS_write, "write", true),
        (SYS_write_nocancel, "write", true),
        (SYS_pread, "pread", true),
        (SYS_pread_nocancel, "pread", true),
        (SYS_pwrite, "pwrite", true),
        (SYS_pwrite_nocancel, "pwrite", true),
        (SYS_readv, "readv", true),
        (SYS_readv_nocancel, "readv", true),
        (SYS_writev, "writev", true),
        (SYS_writev_nocancel, "writev", true),
        (SYS_lseek, "lseek", true),
        (SYS_mmap, "mmap", true),
        (SYS_sysctl, "sysctl", false),
        (SYS_gettimeofday, "gettimeofday", false),
        (SYS_ioctl, "ioctl", false),
        (SYS_csops, "csops", false),
        (SYS_wait4, "wait4", false),
        (SYS_wait4_nocancel, "wait4", false),
        (SYS_poll, "poll", false),
        (SYS_poll_nocancel, "poll", false),
        (SYS_select, "select", false),
        (SYS_select_nocancel, "select", false),
        (SYS_fsync, "fsync", false),
        (SYS_fsync_nocancel, "fsync", false),
        (SYS_msync, "msync", false),
        (SYS_msync_nocancel, "msync", false),
        (SYS_recvmsg, "recvmsg", true),
        (SYS_recvmsg_nocancel, "recvmsg", true),
        (SYS_sendmsg, "sendmsg", true),
        (SYS_sendmsg_nocancel, "sendmsg", true),
        (SYS_recvfrom, "recvfrom", true),
        (SYS_recvfrom_nocancel, "recvfrom", true),
        (SYS_sendto, "sendto", true),
        (SYS_sendto_nocancel, "sendto", true),
        (SYS_accept, "accept", false),
        (SYS_accept_nocancel, "accept", false),
        (SYS_getrlimit, "getrlimit", false),
        (SYS_setrlimit, "setrlimit", false),
        (SYS_kill, "kill", false),
        (SYS_sigprocmask, "sigprocmask", false),
        (SYS_sigaltstack, "sigaltstack", false),
        (SYS_getuid, "getuid", false),
        (SYS_geteuid, "geteuid", false),
        (SYS_getgid, "getgid", false),
        (SYS_getegid, "getegid", false),
        (SYS_issetugid, "issetugid", false),
        (SYS_getrusage, "getrusage", false),
        (SYS_readlink, "readlink", true),
        (SYS_mkdir, "mkdir", false),
        (SYS_rmdir, "rmdir", false),
        (SYS_unlink, "unlink", false),
        (SYS_rename, "rename", false),
        (SYS_symlink, "symlink", false),
        (SYS_chdir, "chdir", false),
        (SYS_chmod, "chmod", false),
        (SYS_fchown, "fchown", false),
        (SYS_truncate, "truncate", false),
        (SYS_lstat, "lstat", false),
        (SYS_lstat64, "lstat64", false),
        (SYS_fstatat, "fstatat", false),
        (SYS_utimes, "utimes", false),
        (SYS_futimes, "futimes", false),
        (SYS_shm_open, "shm_open", false),
        (SYS_shm_unlink, "shm_unlink", false),
        (SYS_getxattr, "getxattr", true),
        (SYS_fgetxattr, "fgetxattr", true),
        (SYS_setxattr, "setxattr", false),
        (SYS_fsetxattr, "fsetxattr", false),
        (SYS_listxattr, "listxattr", true),
        (SYS_flistxattr, "flistxattr", true),
        (SYS_removexattr, "removexattr", false),
        (SYS_fremovexattr, "fremovexattr", false),
        (SYS_close_nocancel, "close", false),
        (SYS_open_nocancel, "open", false),
        (SYS_openat_nocancel, "openat", false),
        (SYS_fcntl_nocancel, "fcntl", false),
        (SYS_connect_nocancel, "connect", false),
        (SYS_flock, "flock", false),
        (SYS_link, "link", false),
        (SYS_chown, "chown", false),
        (SYS_lchown, "lchown", false),
        (SYS_fchflags, "fchflags", false),
        (SYS_getpeername, "getpeername", false),
        (SYS_getsockname, "getsockname", false),
        (SYS_bind, "bind", false),
        (SYS_setsockopt, "setsockopt", false),
        (SYS_getsockopt, "getsockopt", false),
        (SYS_connectx, "connectx", false),
        (SYS_setuid, "setuid", false),
        (SYS_setgid, "setgid", false),
        (SYS_seteuid, "seteuid", false),
        (SYS_setegid, "setegid", false),
        (SYS_setreuid, "setreuid", false),
        (SYS_setregid, "setregid", false),
        (SYS_getgroups, "getgroups", false),
        (SYS_setgroups, "setgroups", false),
        (SYS_sigpending, "sigpending", false),
        (SYS_waitid, "waitid", false),
        (SYS_waitid_nocancel, "waitid", false),
        (SYS_pathconf, "pathconf", true),
        (SYS_fpathconf, "fpathconf", true),
        (SYS_getattrlist, "getattrlist", false),
        (SYS_setattrlist, "setattrlist", false),
        (SYS_fgetattrlist, "fgetattrlist", false),
        (SYS_fsetattrlist, "fsetattrlist", false),
        (SYS_getattrlistat, "getattrlistat", false),
        (SYS_getattrlistbulk, "getattrlistbulk", false),
        (SYS_kqueue, "kqueue", false),
        (SYS_kevent, "kevent", false),
        (SYS_kevent64, "kevent64", false),
        (SYS_pselect, "pselect", false),
        (SYS_pselect_nocancel, "pselect", false),
        (SYS_getfsstat, "getfsstat", false),
        (SYS_gethostuuid, "gethostuuid", false),
        (SYS_settimeofday, "settimeofday", false),
        (SYS_fsctl, "fsctl", false),
        (SYS_ffsctl, "ffsctl", false),
        (SYS_clonefileat, "clonefileat", false),
        (SYS_renameat, "renameat", false),
        (SYS_renameatx_np, "renameatx_np", false),
        (SYS_faccessat, "faccessat", false),
        (SYS_fchmodat, "fchmodat", false),
        (SYS_fchownat, "fchownat", false),
        (SYS_linkat, "linkat", false),
        (SYS_unlinkat, "unlinkat", false),
        (SYS_readlinkat, "readlinkat", true),
        (SYS_symlinkat, "symlinkat", false),
        (SYS_mkdirat, "mkdirat", false),
        (SYS_sendfile, "sendfile", false),
        (SYS_ftruncate, "ftruncate", false),
        (SYS_fchmod, "fchmod", false),
        (SYS_fchdir, "fchdir", false),
        (SYS_umask, "umask", false),
        (SYS_getpriority, "getpriority", false),
        (SYS_setpriority, "setpriority", false),
        (SYS_getdtablesize, "getdtablesize", false),
        (SYS_mincore, "mincore", false),
        (SYS_getdirentries64, "__getdirentries64", true),
        (SYS_fstatat64, "fstatat", false),
        (SYS___pthread_sigmask, "pthread_sigmask", false),
        (SYS_shutdown, "shutdown", false),
        (SYS_listen, "listen", false),
        (SYS_setsid, "setsid", false),
        (SYS_getsid, "getsid", false),
        (SYS_setpgid, "setpgid", false),
        (SYS_getpgid, "getpgid", false),
        (SYS_getpgrp, "getpgrp", false),
        (SYS_execve, "execve", false),
        (SYS_ulock_wait, "__ulock_wait", false),
        (SYS_ulock_wait2, "__ulock_wait2", false),
        (SYS_ulock_wake, "__ulock_wake", false),
    ]
};

fn by_name(number: u32, args: [u64; 6]) -> Option<Result<u64, i32>> {
    let &(_, name, wide) = BY_NAME.iter().find(|&&(n, _, _)| n == number)?;
    // Rosemary's own function sets the guest's errno; the host's, where native
    // mode passes the call through, sets the host's.
    let (f, own) = match crate::own(name) {
        Some(f) => (f, true),
        None => (crate::host_symbol(name)?, false),
    };
    let f: unsafe extern "C" fn(u64, u64, u64, u64, u64, u64) -> u64 =
        unsafe { std::mem::transmute(f as usize as *const ()) };
    let value = unsafe { f(args[0], args[1], args[2], args[3], args[4], args[5]) };
    let failed = match wide {
        true => value as i64 == -1,
        false => value as i32 == -1,
    };
    Some(match failed {
        true if own => Err(errno::guest_errno()),
        true => Err(errno::from_host(std::io::Error::last_os_error().raw_os_error().unwrap_or(0))),
        false if wide => Ok(value),
        false => Ok(value as i32 as i64 as u64),
    })
}

/// XNU's flag asking for POSIX rather than legacy `RLIMIT_NOFILE` semantics,
/// which the kernel strips and the C functions never see.
const RLIMIT_POSIX_FLAG: u64 = 0x1000;

fn handle_unix_syscall(number: u32, mut args: [u64; 6]) -> Result<u64, i32> {
    if matches!(number, numbers::bsd::SYS_getrlimit | numbers::bsd::SYS_setrlimit) {
        args[0] &= !RLIMIT_POSIX_FLAG;
    }
    if let Some(result) = by_name(number, args) {
        return result;
    }
    match number {
        numbers::bsd::SYS_sigaction => {
            // The kernel's `struct __sigaction` carries libc's trampoline before
            // the mask; Rosemary delivers signals through its own.
            #[repr(C)]
            struct KernelAction {
                handler: u64,
                _trampoline: u64,
                mask: u32,
                flags: u32,
            }
            let act = unsafe { (args[1] as *const KernelAction).as_ref() }.map(|k| {
                crate::signal::Disposition { handler: k.handler, mask: k.mask, flags: k.flags }
            });
            let act = act.as_ref().map_or(std::ptr::null(), |a| a as *const _);
            let old = args[2] as *mut crate::signal::Disposition;
            match unsafe { crate::signal::entry::sigaction_(args[0] as i32, act, old) } {
                -1 => Err(errno::guest_errno()),
                _ => Ok(0),
            }
        }
        numbers::bsd::SYS___semwait_signal => {
            // libc's nanosleep: no semaphores, only a timeout that is meant to
            // run out, which XNU reports as ETIMEDOUT.
            let [cond, mutex, timeout, relative, sec, nsec] = args;
            if cond != 0 || mutex != 0 || timeout == 0 {
                return Err(DARWIN_ENOSYS);
            }
            let at = libc::timespec { tv_sec: sec as _, tv_nsec: nsec as _ };
            let rc = match relative {
                0 => unsafe {
                    libc::clock_nanosleep(libc::CLOCK_REALTIME, libc::TIMER_ABSTIME, &at, std::ptr::null_mut())
                },
                _ => match unsafe { libc::nanosleep(&at, std::ptr::null_mut()) } {
                    0 => 0,
                    _ => std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EINTR),
                },
            };
            Err(errno::from_host(match rc {
                0 => libc::ETIMEDOUT,
                error => error,
            }))
        }
        numbers::bsd::SYS_getentropy => {
            let (buf, len) = (args[0] as *mut libc::c_void, args[1] as usize);
            match unsafe { libc::getentropy(buf, len) } {
                0 => Ok(0),
                _ => Err(errno::from_host(std::io::Error::last_os_error().raw_os_error().unwrap_or(0))),
            }
        }
        numbers::bsd::SYS_openat => {
            unix_call!(unsafe crate::stat::openat(args[0], args[1], args[2], args[3]))
        }
        numbers::bsd::SYS_open | numbers::bsd::SYS_open_nocancel => {
            unix_call!(unsafe crate::stat::open(args[0], args[1], args[2]))
        }
        numbers::bsd::SYS_close => {
            unix_call!(unsafe crate::net::descriptor::close(args[0]))
        }
        numbers::bsd::SYS_dup => {
            unix_call!(unsafe crate::net::descriptor::dup(args[0]))
        }
        numbers::bsd::SYS_dup2 => {
            unix_call!(unsafe crate::net::descriptor::dup2(args[0], args[1]))
        }
        numbers::bsd::SYS_getpid => Ok(crate::process::getpid() as _),
        numbers::bsd::SYS_getppid => Ok(crate::process::getppid() as _),
        numbers::bsd::SYS_munmap => {
            unix_call!(unsafe crate::vmmap::munmap(args[0], args[1]))
        }
        numbers::bsd::SYS_mprotect => {
            unix_call!(unsafe crate::vmmap::mprotect(args[0], args[1], args[2]))
        }
        numbers::bsd::SYS_madvise => {
            unix_call!(unsafe crate::vmmap::madvise(args[0], args[1], args[2]))
        }
        numbers::bsd::SYS_fcntl => {
            unix_call!(unsafe crate::fcntl::entry::fcntl(args[0], args[1], args[2]))
        }
        numbers::bsd::SYS_socket => {
            unix_call!(unsafe crate::net::socket::socket(args[0], args[1], args[2]))
        }
        numbers::bsd::SYS_connect => {
            unix_call!(unsafe crate::net::socket::connect(args[0], args[1], args[2]))
        }
        numbers::bsd::SYS_disconnectx => {
            unix_call!(unsafe crate::net::socket::disconnectx(args[0], args[1], args[2]))
        }
        numbers::bsd::SYS_socketpair => {
            unix_call!(unsafe crate::net::socket::socketpair(args[0], args[1], args[2], args[3]))
        }
        numbers::bsd::SYS_exit => unsafe {
            libc::_exit(args[0] as _);
        },
        numbers::bsd::SYS_open_dprotected_np => {
            unix_call!(unsafe crate::stat::open_dprotected_np(args[0], args[1], args[2], args[3], args[4]))
        }
        numbers::bsd::SYS_access => {
            unix_call!(unsafe crate::stat::access(args[0], args[1]))
        }
        numbers::bsd::SYS_stat | numbers::bsd::SYS_stat64 => {
            unix_call!(unsafe crate::stat::stat(args[0], args[1]))
        }
        numbers::bsd::SYS_fstat | numbers::bsd::SYS_fstat64 => {
            unix_call!(unsafe crate::stat::fstat(args[0], args[1]))
        }
        numbers::bsd::SYS_statfs | numbers::bsd::SYS_statfs64 => {
            unix_call!(unsafe crate::stat::statfs(args[0], args[1]))
        }
        numbers::bsd::SYS_fstatfs | numbers::bsd::SYS_fstatfs64 => {
            unix_call!(unsafe crate::stat::fstatfs(args[0], args[1]))
        }
        _ => Err(DARWIN_ENOSYS),
    }
}

fn handle_mach_syscall(number: u32, args: [u64; 6]) -> Result<u64, i32> {
    match number {
        numbers::mach::task_self_trap => Ok(mach::task::mach_task_self().into()),
        numbers::mach::_kernelrpc_mach_vm_allocate_trap => Ok(unsafe {
            mach::vm::vm_allocate(args[0] as _, args[1] as _, args[2], args[3] as _) as _
        }),
        numbers::mach::_kernelrpc_mach_vm_protect_trap => Ok(unsafe {
            mach::vm::vm_protect(args[0] as _, args[1], args[2], args[3] as _, args[4] as _) as _
        }),
        numbers::mach::_kernelrpc_mach_vm_map_trap => Ok(unsafe {
            mach::vm::mach_vm_map_trap(
                args[0] as _,
                args[1] as _,
                args[2],
                args[3],
                args[4] as _,
                args[5] as _,
            ) as _
        }),
        numbers::mach::_kernelrpc_mach_vm_deallocate_trap => {
            Ok(unsafe { mach::vm::vm_deallocate(args[0] as _, args[1], args[2]) as _ })
        }
        numbers::mach::thread_self_trap => Ok(mach::task::mach_thread_self().into()),
        numbers::mach::host_self_trap => Ok(mach::task::mach_host_self().into()),
        // FIXME (ACCCURAY): task_for_pid is the privileged variant of task_name_for_pid, they are not equal
        numbers::mach::task_name_for_pid | numbers::mach::task_for_pid => {
            Ok(unsafe { mach::tasks::task_for_pid(args[0] as _, args[1] as _, args[2] as _) } as _)
        }
        numbers::mach::mach_wait_until_trap => Ok(unsafe { mach::wait_until(args[0]) } as _),
        _ => Err(DARWIN_ENOSYS),
    }
}

/// A Darwin syscall the guest made directly: `number` as it was in `%rax`, class
/// bits included, and the six argument registers. Answers the value for `%rax`,
/// or a Darwin `errno`.
///
/// Must be async-signal-safe: it runs in the `SIGSYS` handler.
pub(crate) fn generic_syscall_entry(class: u32, number: u32, args: [u64; 6]) -> Result<u64, i32> {
    let tracing_mode = get_syscall_tracing_mode();

    if tracing_mode == SyscallTracingMode::All {
        eprintln!("rosemary: SYSCALL BEGIN: {number:#x} CLASS {class:#x} ARGS {args:?}");
    }

    let res = match class {
        SYSCALL_CLASS_UNIX => handle_unix_syscall(number, args),
        SYSCALL_CLASS_MACH => handle_mach_syscall(number, args),
        _ => Err(DARWIN_ENOSYS),
    };

    if tracing_mode == SyscallTracingMode::All {
        match res {
            Ok(res) => {
                eprintln!("rosemary: SYSCALL SUCCESS: {number:#x} CLASS {class:#x} RES {res}")
            }
            Err(errno) => {
                eprintln!("rosemary: SYSCALL FAILED: {number:#x} CLASS {class:#x} ERR {errno}")
            }
        }
    } else if tracing_mode == SyscallTracingMode::Unknown
        && let Err(errno) = res
        && errno == DARWIN_ENOSYS
    {
        eprintln!("rosemary: UNRECOGNIZED SYSCALL {number:#x} CLASS {class:#x} ARGS {args:?}");
    }
    res
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_call_by_name_has_a_function() {
        for &(number, name, _) in super::BY_NAME {
            let found = crate::own(name).or_else(|| crate::host_symbol(name));
            assert!(found.is_some(), "{name} ({number})");
        }
    }
}
