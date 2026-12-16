//! Runs an arm64 guest on an x86-64 host. The image links as for the native
//! backend, against the same providers, except that every function import
//! becomes a stub in guest code that exits to the host with `svc`; the guest
//! itself runs in maclator's JIT.

use std::cell::Cell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

use machish::fixups::SymbolRef;
use machish::loader::Loader;
use machish::memory::MmapSpace;
use machish::report::LinkReport;
use machish::resolve::{Resolved, SymbolKind, SymbolProvider, eager_binding_shims};
use machish::spec::arch::Arm64;
use maclator_core::cpu::Cpu;
use maclator_core::interp::Exit;

use crate::exec::Execution;
use crate::stack::GuestStack;
use crate::vm::VmError;

/// `svc` immediate of an import stub; x16 holds the import's index.
const IMPORT_SVC: u16 = 0x1;
/// `svc` immediate the guest reaches when a call from the host returns.
const RETURN_SVC: u16 = 0x2;

/// Darwin arm64's system call instruction, `svc #0x80`.
const SYSCALL_SVC: u16 = 0x80;

/// A thread-local variable's thunk: the address for the descriptor in x0,
/// with every other register kept, as Darwin's tlv_get_addr does.
const TLV_SVC: u16 = 0x3;

/// `x16` for Darwin arm64's machine-dependent calls.
const PLATFORM_SYSCALL: u64 = 0x8000_0000;
/// Bytes per stub: `movz x16, #index; svc #IMPORT_SVC; ret`, padded.
const STUB_BYTES: u64 = 16;
/// Imports one stub page holds; `movz` alone reaches 16 bits of index.
const MAX_IMPORTS: usize = 1 << 16;

const RET: u32 = 0xd65f_03c0;

const fn movz_x16(index: u32) -> u32 {
    0xd280_0000 | (index << 5) | 16
}

const fn svc(imm: u16) -> u32 {
    0xd400_0001 | ((imm as u32) << 5)
}

/// The guest-visible stubs and the host functions they stand for.
#[derive(Clone, Copy)]
struct Stubs {
    base: u64,
}

/// The process's stub page, for host addresses handed to the guest after link.
static STUB_PAGE: std::sync::OnceLock<Stubs> = std::sync::OnceLock::new();

/// What a guest can call for `addr`: guest code and host data stay as they
/// are, host code becomes its stub.
pub fn guest_callable(addr: u64) -> u64 {
    if addr == 0 || crate::fault::image_of(addr).is_some() || !host_code(addr) {
        return addr;
    }
    STUB_PAGE.get().map_or(addr, |stubs| stubs.stub_for(addr))
}

fn host_code(addr: u64) -> bool {
    let Ok(maps) = std::fs::read_to_string("/proc/self/maps") else {
        return false;
    };
    maps.lines().any(|line| {
        let mut fields = line.split_whitespace();
        let (Some(range), Some(perms)) = (fields.next(), fields.next()) else {
            return false;
        };
        let Some((start, end)) = range.split_once('-') else {
            return false;
        };
        let parse = |s| u64::from_str_radix(s, 16).unwrap_or(0);
        (parse(start)..parse(end)).contains(&addr) && perms.contains('x')
    })
}

/// The guest's return address for the host call this thread is making.
pub fn guest_return_address() -> Option<u64> {
    let lr = GUEST_LR.get();
    (lr != 0).then_some(lr)
}

/// Host functions by import index; a process has one stub table.
static HOSTS: Mutex<Vec<u64>> = Mutex::new(Vec::new());

/// `HOSTS` for lookups on every import call, which must not take a lock.
static HOST_FNS: [AtomicU64; MAX_IMPORTS] = [const { AtomicU64::new(0) }; MAX_IMPORTS];

/// Each host function's entry in [`STACK_ARGS`].
static HOST_STACK_ARGS: [AtomicU8; MAX_IMPORTS] = [const { AtomicU8::new(0) }; MAX_IMPORTS];

/// Apple arm64 puts arguments past the eighth on the stack, each at its own size
/// and alignment, where SysV gives each an 8-byte slot. The sizes, for the host
/// functions that take any; the first entry is everyone else's.
const STACK_ARGS: &[(&str, &[u8])] = &[
    ("", &[]),
    ("mach_msg_overwrite", &[4]),
    ("mach_vm_map", &[4, 4, 4]),
    ("mach_vm_remap", &[8, 8, 4]),
    ("thread_swap_exception_ports", &[8, 8]),
];

impl Stubs {
    fn new() -> Result<Self, VmError> {
        let len = (MAX_IMPORTS as u64 + 1) * STUB_BYTES;
        // SAFETY: a fresh anonymous mapping, owned by the process from here on.
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(VmError::Load {
                path: String::new(),
                reason: format!(
                    "no memory for import stubs: {}",
                    std::io::Error::last_os_error()
                ),
            });
        }
        let stubs = Stubs { base: base as u64 };
        let _ = STUB_PAGE.set(stubs);
        stubs.write(0, &[svc(RETURN_SVC), RET, svc(TLV_SVC), RET]);
        Ok(stubs)
    }

    fn write(&self, slot: u64, words: &[u32]) {
        let at = (self.base + slot * STUB_BYTES) as *mut u32;
        for (i, w) in words.iter().enumerate() {
            // SAFETY: inside the stub mapping, which `new` sized for every slot.
            unsafe { at.add(i).write(*w) };
        }
    }

    /// Where a call from the host returns to.
    fn return_address(&self) -> u64 {
        self.base
    }

    fn thread_local_thunk(&self) -> u64 {
        self.base + 8
    }

    /// A bare `ret`, the one after the return stub's `svc`.
    fn ret(&self) -> u64 {
        self.base + 4
    }

    fn contains(&self, addr: u64) -> bool {
        (self.base..self.base + (MAX_IMPORTS as u64 + 1) * STUB_BYTES).contains(&addr)
    }

    /// The stub for `host`, the function a guest knows as `name`.
    fn stub_for_named(&self, host: u64, name: &str) -> u64 {
        let stub = self.stub_for(host);
        let name = name.strip_prefix('_').unwrap_or(name);
        if let Some(at) = STACK_ARGS.iter().position(|&(n, _)| n == name) {
            let index = (stub - self.base) / STUB_BYTES - 1;
            HOST_STACK_ARGS[index as usize].store(at as u8, Ordering::Release);
        }
        stub
    }

    fn stub_for(&self, host: u64) -> u64 {
        let mut hosts = HOSTS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = hosts.iter().position(|&h| h == host) {
            return self.base + (i as u64 + 1) * STUB_BYTES;
        }
        let index = hosts.len();
        assert!(
            index < MAX_IMPORTS,
            "more function imports than the stub page holds"
        );
        hosts.push(host);
        HOST_FNS[index].store(host, Ordering::Release);
        let slot = index as u64 + 1;
        self.write(slot, &[movz_x16(index as u32), svc(IMPORT_SVC), RET]);
        self.base + slot * STUB_BYTES
    }

    fn host(index: u64) -> Option<u64> {
        let host = HOST_FNS.get(index as usize)?.load(Ordering::Acquire);
        (host != 0).then_some(host)
    }
}

/// Resolves through Rosemary's providers and hands the guest a stub for
/// every function.
/// Last in line, as native mode passes the host's C library through: a host
/// function a guest names and nothing else provides, reached through its stub.
/// Host data is never handed to the guest.
struct HostFunctions;

impl SymbolProvider for HostFunctions {
    fn provides(&self, _install_name: &str) -> bool {
        true
    }

    fn resolve(&self, sym: &SymbolRef<'_>) -> Option<Resolved> {
        // <dlfcn.h> and <elf.h>.
        const RTLD_DL_SYMENT: libc::c_int = 1;
        const STT_FUNC: u8 = 2;
        const STT_GNU_IFUNC: u8 = 10;
        let addr = darwin::symbol(sym.name)?;
        let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
        let mut entry: *const libc::Elf64_Sym = std::ptr::null();
        let found = unsafe {
            libc::dladdr1(
                addr as *const _,
                &mut info,
                (&raw mut entry).cast(),
                RTLD_DL_SYMENT,
            )
        };
        // Builtins are Rosemary's own functions, which the dynamic symbol table
        // may not list; anything it does list must be code.
        let code = found == 0 || entry.is_null() || {
            let kind = unsafe { (*entry).st_info } & 0xf;
            kind == STT_FUNC || kind == STT_GNU_IFUNC
        };
        code.then(|| Resolved::function(addr))
    }
}

struct StubbingProvider<'a> {
    inner: &'a [&'a dyn SymbolProvider],
    stubs: &'a Stubs,
}

impl SymbolProvider for StubbingProvider<'_> {
    fn provides(&self, install_name: &str) -> bool {
        self.inner.iter().any(|p| p.provides(install_name))
    }

    fn resolve(&self, sym: &SymbolRef<'_>) -> Option<Resolved> {
        let resolved = machish::resolve::resolve_in(self.inner, sym)?;
        Some(match resolved.kind {
            SymbolKind::Function if resolved.addr != 0 && !self.stubs.contains(resolved.addr) => Resolved {
                addr: self.stubs.stub_for_named(resolved.addr, sym.name),
                ..resolved
            },
            _ => resolved,
        })
    }
}

pub struct Translated {
    report: LinkReport,
    #[allow(dead_code)]
    memory: MmapSpace,
    stack: GuestStack,
    stubs: Stubs,
}

// SAFETY: the stub table is behind a mutex; the rest is read-only after load.
unsafe impl Sync for Translated {}

thread_local! {
    /// The stack pointer of the guest code that called the host, so a call
    /// back into the guest runs below it.
    static GUEST_SP: Cell<u64> = const { Cell::new(0) };
    static GUEST_LR: Cell<u64> = const { Cell::new(0) };
}

/// Room left below a calling guest's stack pointer, for its red zone.
const RED_ZONE: u64 = 128;

impl Translated {
    pub fn load(path: &str, args: &[std::ffi::OsString]) -> Result<Self, VmError> {
        let load_error = |e: &dyn std::fmt::Display| VmError::Load {
            path: path.to_string(),
            reason: e.to_string(),
        };
        let bytes = machish::Bytes::map(path).map_err(|e| load_error(&e))?;
        let mut memory = MmapSpace::new().file_backed(true);
        let stubs = Stubs::new()?;

        let eager = eager_binding_shims();
        let corecrypto = super::corecrypto::provider(|host| stubs.stub_for(host));
        let runtime = crate::shims::runtime::provider();
        let platform = darwin::provider();
        let objc = crate::objc::dispatch::provider();
        let frameworks = crate::frameworks::provider();
        let base_reexports = crate::frameworks::base_reexports();
        let dyld = crate::dyld::provider();
        let opengl = crate::gl::provider();
        let openal = crate::openal::provider();
        // The native backend's builtin providers; host libraries are x86-64 code and
        // never bind into an arm64 guest directly.
        // Guest stacks are mapped whole, so probing one is a return; darwin's
        // probe walks the stack of whatever thread runs it, the host's.
        let mut guest = machish::resolve::SyntheticDylib::new("<translated guest>");
        guest.flat(true).define_fn("___chkstk_darwin", stubs.ret() as *const ());
        let mut inner: Vec<&dyn SymbolProvider> = vec![
            &guest,
            &eager,
            &runtime,
            &platform,
            &objc,
            &frameworks,
            &dyld,
            &opengl,
            &openal,
        ];
        inner.extend(base_reexports.iter().map(|lib| lib as &dyn SymbolProvider));
        inner.push(&corecrypto);
        inner.push(&HostFunctions);
        let stubbing = StubbingProvider {
            inner: &inner,
            stubs: &stubs,
        };
        let providers: Vec<&dyn SymbolProvider> = vec![&stubbing];

        darwin::sysctl::set_guest_arch(darwin::sysctl::GuestArch::Arm64);
        // Guest calls reach host functions through stubs, never through the
        // emulator's trampolines.
        crate::trampoline::disarm();
        let loader = Loader::new(Arm64);
        let report = loader
            .link_with(
                bytes,
                path,
                &mut memory,
                &mut crate::dyld::GuestSearchPaths(crate::cxxlib::source(
                    crate::cxxlib::Flavor::Arm,
                )),
                &providers,
            )
            .map_err(|e| load_error(&e))?;
        crate::dyld::set_executable_path(path, report.root().map_or(0, |i| i.slide));
        if let Some(root) = report.root() {
            crate::dyld::set_executable_header(root.base);
        }
        crate::dyld::register_mapped_images(&report);
        crate::tls::set_translated_entry(stubs.thread_local_thunk());
        crate::tls::register(&report, crate::exec::Engine::Translated);

        let unbound = crate::program::announce_unbound_imports(&report, path);
        if !unbound.is_empty() && crate::program::strict_imports() {
            return Err(VmError::Load {
                path: path.to_string(),
                reason: format!("{} unbound import(s)", unbound.len()),
            });
        }
        crate::dyld::set_executable_path(path, report.root().map_or(0, |i| i.slide));

        let stack = GuestStack::new(crate::stack::DEFAULT_STACK, path, args)?;
        let (argc, argv, _, _) = stack.main_args();
        crate::shims::runtime::set_process_args(argc, argv);
        Ok(Translated {
            report,
            memory,
            stack,
            stubs,
        })
    }

    fn run(&self, entry: u64, args: &[u64], sp: u64) -> Result<u64, VmError> {
        let mut cpu = Cpu::new();
        for (slot, &arg) in cpu.x.iter_mut().zip(args) {
            *slot = arg;
        }
        cpu.x[30] = self.stubs.return_address();
        cpu.helpers[maclator_jit::emit::HELPER_SVC] = host_svc as *const () as usize as u64;
        cpu.x[31] = sp;
        // Darwin arm64 code finds its thread's TSD block through TPIDRRO_EL0.
        cpu.tpidrro_el0 = darwin::tls::tsd_base();
        cpu.pc = entry;
        let outer = crate::fault::set_translated_cpu(&*cpu);
        let mut failure = None;
        let mut on_exit = |cpu: &mut Cpu, exit: Exit| match exit {
            Exit::Svc(IMPORT_SVC) => match Self::call_host(cpu) {
                Ok(()) => true,
                Err(e) => {
                    failure = Some(e);
                    false
                }
            },
            Exit::Svc(SYSCALL_SVC) => {
                syscall(cpu);
                true
            }
            Exit::Svc(TLV_SVC) => {
                thread_local(cpu);
                true
            }
            Exit::Svc(RETURN_SVC) => false,
            other => {
                let at = |va: u64| crate::fault::image_of(va).unwrap_or_else(|| format!("{va:#x}"));
                let mut what = format!("{other:?} in {}, return address {}", at(cpu.pc), at(cpu.x[30]));
                for ret in self.frames(cpu.x[29]) {
                    what += &format!("\n  from {}", at(ret));
                }
                failure = Some(VmError::Interpret { pc: cpu.pc, what });
                false
            }
        };
        maclator_jit::run(&mut cpu, &mut on_exit);
        crate::fault::set_translated_cpu(outer);
        failure.map_or(Ok(cpu.x[0]), Err)
    }

    // ponytail: integer and pointer arguments in x0-x5 only; floating point
    // arguments and results, and the seventh argument on, need the ABI table.
    /// Return addresses along the frame-record chain from `fp`, while it stays on
    /// the guest stack and moves toward its base.
    fn frames(&self, mut fp: u64) -> Vec<u64> {
        let stack = self.stack.range();
        let mut frames = Vec::new();
        while fp % 16 == 0 && stack.contains(&fp) && stack.contains(&(fp + 15)) {
            let record = fp as *const u64;
            let (next, ret) = unsafe { (record.read(), record.add(1).read()) };
            frames.push(ret);
            if next <= fp {
                break;
            }
            fp = next;
        }
        frames
    }

    /// The guest's system libraries reach the kernel through Mach traps and MIG
    /// subsystems Rosemary does not serve, and keep pthread keys in an
    /// allocator of their own over the TSD Rosemary's keys live in too. Each of
    /// those routines that Rosemary implements becomes Rosemary's, as native
    /// mode binds it: the routine's entry turns into its host stub, which also
    /// catches the library's calls to itself. Must run before guest code does.
    fn route_to_host(&self) {
        let mach = (darwin::mach::MODULE.names)();
        self.route(darwin::library::SYSTEM_KERNEL, &mach);
        // ponytail: guest key destructors then run as host calls into guest
        // code at thread exit, which needs host-to-guest calls (bring-up step 3).
        // One allocator owns the keys, so every routine that checks them is its.
        let keys = [
            "pthread_key_create",
            "pthread_key_delete",
            "pthread_key_init_np",
            "pthread_getspecific",
            "pthread_setspecific",
        ];
        self.route(darwin::library::SYSTEM_PTHREAD, &keys);
    }

    fn route(&self, library: &str, names: &[&str]) {
        let Some(image) = self.report.images.iter().find(|i| i.name == library) else {
            return;
        };
        let code = |va: u64| {
            image.segments.iter().any(|s| s.executable && (s.vmaddr..s.vmaddr + s.vmsize).contains(&va))
        };
        let exports = crate::dyld::program_exports(library);
        let mut starts: Vec<u64> = exports.iter().map(|&(_, at)| at).collect();
        starts.sort_unstable();
        // A stub must not run into the next routine. Entries too close together
        // are branches to a routine of their own (vm_* to mach_vm_*), which
        // gets the stub instead.
        let fits = |entry: u64| {
            let next = starts.partition_point(|&at| at <= entry);
            starts.get(next).is_none_or(|&next| next - entry >= 3 * 4)
        };
        for (name, entry) in exports.iter().map(|(name, at)| (name.as_str(), *at)) {
            if !code(entry) || !names.contains(&name) || !fits(entry) {
                continue;
            }
            let Some(host) = darwin::own_symbol(name) else {
                continue;
            };
            let stub = self.stubs.stub_for_named(host, name);
            let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
            let start = entry & !(page - 1);
            let len = (entry + STUB_BYTES - start) as usize;
            unsafe {
                libc::mprotect(start as *mut _, len, libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC);
                std::ptr::copy_nonoverlapping(stub as *const u32, entry as *mut u32, 3);
                libc::mprotect(start as *mut _, len, libc::PROT_READ | libc::PROT_EXEC);
            }
        }
    }

    /// `struct ProgramVars`: the program's header and where its argc, argv,
    /// environment and name live.
    fn program_vars(&self) -> u64 {
        let (argc, argv, envp, _) = self.main_args();
        let argv0 = unsafe { *(argv as *const u64) };
        let progname = match argv0 {
            0 => 0,
            at => {
                let path = unsafe { std::ffi::CStr::from_ptr(at as *const std::ffi::c_char) };
                let slash = path.to_bytes().iter().rposition(|&b| b == b'/');
                at + slash.map_or(0, |i| i as u64 + 1)
            }
        };
        let cells = Box::leak(Box::new([argc, argv, envp, progname]));
        let header = self.report.root().map_or(0, |root| root.base);
        let [argc, argv, envp, progname] = std::array::from_fn(|i| &cells[i] as *const u64 as u64);
        Box::leak(Box::new([header, argc, argv, envp, progname])).as_ptr() as u64
    }

    fn call_host(cpu: &mut Cpu) -> Result<(), VmError> {
        let host = Stubs::host(cpu.x[16]).ok_or_else(|| VmError::Interpret {
            pc: cpu.pc,
            what: format!("import stub {} has no host function", cpu.x[16]),
        })?;
        // SAFETY: the address a provider resolved for a function import.
        let mut stack = [0u64; 8];
        let mut at = cpu.x[31];
        let sizes = STACK_ARGS[HOST_STACK_ARGS[cpu.x[16] as usize].load(Ordering::Acquire) as usize].1;
        for (slot, &size) in stack.iter_mut().zip(sizes) {
            at = at.next_multiple_of(size as u64);
            *slot = unsafe {
                match size {
                    4 => (at as *const u32).read_unaligned() as u64,
                    _ => (at as *const u64).read_unaligned(),
                }
            };
            at += size as u64;
        }
        // SysV takes six integer registers and eight vector ones, then the
        // rest of the integers on the stack in order; a { u64, f64 } comes back
        // in rax and xmm0, so either kind of result reaches the guest.
        #[repr(C)]
        struct Both(u64, f64);
        type Host = extern "C" fn(
            u64, u64, u64, u64, u64, u64,
            f64, f64, f64, f64, f64, f64, f64, f64,
            u64, u64, u64, u64, u64, u64, u64, u64, u64, u64,
        ) -> Both;
        let f: Host = unsafe { std::mem::transmute(host as usize as *const ()) };
        let caller_sp = GUEST_SP.replace(cpu.x[31]);
        let caller_lr = GUEST_LR.replace(cpu.x[30]);
        let [x0, x1, x2, x3, x4, x5, x6, x7] = [0, 1, 2, 3, 4, 5, 6, 7].map(|r| cpu.x[r]);
        let [v0, v1, v2, v3, v4, v5, v6, v7] = [0, 1, 2, 3, 4, 5, 6, 7].map(|r| f64::from_bits(cpu.v[r][0]));
        let [s0, s1, s2, s3, s4, s5, s6, s7] = stack;
        let Both(result, vector) = f(
            x0, x1, x2, x3, x4, x5, v0, v1, v2, v3, v4, v5, v6, v7, x6, x7, s0, s1, s2, s3, s4, s5,
            s6, s7,
        );
        GUEST_SP.set(caller_sp);
        GUEST_LR.set(caller_lr);
        cpu.x[0] = result;
        cpu.v[0] = [vector.to_bits(), 0];
        Ok(())
    }
}

impl Execution for Translated {
    fn engine(&self) -> crate::exec::Engine {
        crate::exec::Engine::Translated
    }

    fn report(&self) -> &LinkReport {
        &self.report
    }

    fn main_args(&self) -> (u64, u64, u64, u64) {
        self.stack.main_args()
    }

    fn call(&self, entry: u64, args: &[u64]) -> Result<u64, VmError> {
        let sp = match GUEST_SP.get() {
            0 => (self.stack.initial_rsp() + 8) & !0xf,
            caller => (caller - RED_ZONE) & !0xf,
        };
        let _darwin = darwin::tls::DarwinThread::enter();
        self.run(entry, args, sp)
    }

    fn prepare(&self) -> Result<(), VmError> {
        // The base's libSystem has no initializer, so this does the start of
        // Apple's libSystem_initializer: the kernel, platform and pthread layers,
        // in its order, each on the arguments it takes.
        self.route_to_host();
        let guest = crate::dyld::global_symbol;
        let (_, _, envp, apple) = self.main_args();
        if let Some(init) = guest("__libkernel_init") {
            // Version 1 of _libkernel_functions; a null dlsym is allowed.
            let functions = [
                1,
                0,
                guest("malloc").unwrap_or(0),
                guest("free").unwrap_or(0),
                guest("realloc").unwrap_or(0),
                guest("_pthread_exit_if_canceled").unwrap_or(0),
            ];
            let functions = Box::leak(Box::new(functions)).as_ptr() as u64;
            self.call(init, &[functions, envp, apple, 0])?;
        }
        for name in ["__libplatform_init", "__pthread_init"] {
            if let Some(init) = guest(name) {
                self.call(init, &[0, envp, apple, 0])?;
            }
        }
        if let Some(init) = guest("_libc_initializer") {
            // Version 1 of _libc_functions, no fork handlers; and the
            // ProgramVars dyld would keep for the program.
            let functions = Box::leak(Box::new([1u64, 0, 0, 0, 0])).as_ptr() as u64;
            let vars = self.program_vars();
            self.call(init, &[functions, envp, apple, vars])?;
        }
        if let Some(init) = guest("__malloc_init") {
            self.call(init, &[apple])?;
        }
        Ok(())
    }

    fn enter_main(&self) -> Result<u64, VmError> {
        let root = self
            .report
            .root()
            .ok_or(VmError::NoCode { pc: 0, from: None })?;
        let entry = root.entry.ok_or(VmError::NoCode { pc: 0, from: None })?;
        darwin::pthread::commit_main_stack();
        let (argc, argv, envp, apple) = self.main_args();
        self.call(entry, &[argc, argv, envp, apple])
    }

    // ponytail: no Objective-C for arm64 guests yet; the spike's programs are plain C.
    fn realize_loaded_objc(&self, _report: &LinkReport) -> Result<(), VmError> {
        Ok(())
    }

    fn run_loaded_load_methods(&self, _report: &LinkReport) -> Result<usize, VmError> {
        Ok(0)
    }

    fn objc_realizer(&self) -> &dyn crate::objc::Realizer {
        unimplemented!("Objective-C for arm64 guests")
    }
}

/// Calls an import's host function from translated code without leaving
/// the JIT; anything else, or a failing call, takes the exit path, which
/// reports it.
extern "C" fn host_svc(cpu: *mut Cpu, imm: u32, _next: u64) -> u64 {
    // SAFETY: the JIT passes the Cpu of the thread it is running.
    let cpu = unsafe { &mut *cpu };
    match imm as u16 {
        IMPORT_SVC => Translated::call_host(cpu).is_ok() as u64,
        SYSCALL_SVC => {
            syscall(cpu);
            1
        }
        TLV_SVC => {
            thread_local(cpu);
            1
        }
        _ => 0,
    }
}

fn thread_local(cpu: &mut Cpu) {
    cpu.x[0] = crate::tls::tlv_allocate(cpu.x[0] as *const u8) as u64;
}

/// Darwin returns a failed system call's errno in x0 with the carry flag set.
fn syscall(cpu: &mut Cpu) {
    // XNU's arm64 platform_syscall: x3 picks the call, and the two that touch the
    // thread's TSD base are this CPU's own register.
    if cpu.x[16] == PLATFORM_SYSCALL {
        match cpu.x[3] {
            2 => cpu.tpidrro_el0 = cpu.x[0],
            3 => cpu.x[0] = cpu.tpidrro_el0,
            _ => {
                cpu.x[0] = libc::ENOSYS as u64;
                cpu.cf = 1;
                return;
            }
        }
        cpu.cf = 0;
        return;
    }
    let args = [cpu.x[0], cpu.x[1], cpu.x[2], cpu.x[3], cpu.x[4], cpu.x[5]];
    let (value, failed) = match darwin::syscall::arm64_syscall(cpu.x[16], args) {
        Ok(value) => (value, false),
        Err(errno) => (errno as u64, true),
    };
    cpu.x[0] = value;
    cpu.cf = failed as u8;
}
