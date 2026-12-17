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

/// A routed routine whose entry has no room for a stub: the call it stands for
/// is found by the instruction's own address, and returns to x30.
const ROUTED_SVC: u16 = 0x4;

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

/// Routed entries patched with [`ROUTED_SVC`], and their stubs' indices.
static ROUTED: std::sync::LazyLock<Mutex<std::collections::HashMap<u64, u64>>> =
    std::sync::LazyLock::new(Default::default);

/// The thread the program started on, which runs on the guest stack built for
/// it. By kernel id, which a thread still has while its destructors run guest
/// code.
static MAIN_THREAD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// The process's stub page, for host addresses handed to the guest after link.
static STUB_PAGE: std::sync::OnceLock<Stubs> = std::sync::OnceLock::new();

/// What a guest can call for `addr`: guest code and host data stay as they
/// are, host code becomes its stub.
pub fn guest_callable(addr: u64) -> u64 {
    if addr == 0 || STUB_PAGE.get().is_some_and(|stubs| stubs.contains(addr)) {
        return addr;
    }
    if crate::fault::image_of(addr).is_some() || !host_code(addr) {
        return addr;
    }
    STUB_PAGE.get().map_or(addr, |stubs| stubs.stub_for(addr))
}

/// A guest branch into host code (a host block's invoke, a host callback)
/// runs through that function's stub, like an import.
fn host_branch_target(pc: u64) -> Option<u64> {
    let stub = guest_callable(pc);
    (stub != pc).then_some(stub)
}

/// Host functions live in executable host files (this binary, host
/// libraries); guest code a guest generates sits in anonymous mappings,
/// which can be host-executable too.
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
        let file_backed = fields.nth(3).is_some_and(|path| path.starts_with('/'));
        let parse = |s| u64::from_str_radix(s, 16).unwrap_or(0);
        (parse(start)..parse(end)).contains(&addr) && perms.contains('x') && file_backed
    })
}

/// Whether an arm64 program is running under the translator.
pub fn running() -> bool {
    !ACTIVE.load(Ordering::Acquire).is_null()
}

/// The guest's stack pointer for the host call this thread is making: where an
/// arm64 caller left its variadic arguments, one 8-byte slot each.
pub fn guest_stack_args() -> Option<u64> {
    let sp = GUEST_SP.get();
    (sp != 0).then_some(sp)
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

/// Host functions whose signature carries an aggregate, by stub index, and
/// their shapes from the ABI table.
static HOST_AGGREGATE: [AtomicU8; MAX_IMPORTS] = [const { AtomicU8::new(0) }; MAX_IMPORTS];
static AGGREGATES: std::sync::LazyLock<Mutex<std::collections::HashMap<usize, std::sync::Arc<Vec<crate::abi::aggregate::Shape>>>>> =
    std::sync::LazyLock::new(Default::default);

/// How a host function sends a message, if it does.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Send {
    None,
    /// `objc_msgSend`: the receiver's class answers.
    Receiver,
    /// `objc_msgSendSuper2`: `objc_super`'s class is the sender's; its
    /// superclass answers.
    Super2,
    /// `objc_msgSendSuper`: `objc_super`'s class answers.
    Super,
}

/// The host functions that send messages, whose arguments and result follow
/// the method a message finds.
static HOST_SENDS: [AtomicU8; MAX_IMPORTS] = [const { AtomicU8::new(0) }; MAX_IMPORTS];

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
    /// `symbol` is the Mach-O name (`_` + C name), which the ABI table expects.
    fn stub_for_named(&self, host: u64, symbol: &str) -> u64 {
        let stub = self.stub_for(host);
        let name = symbol.strip_prefix('_').unwrap_or(symbol);
        let index = ((stub - self.base) / STUB_BYTES - 1) as usize;
        if let Some(at) = STACK_ARGS.iter().position(|&(n, _)| n == name) {
            HOST_STACK_ARGS[index].store(at as u8, Ordering::Release);
        }
        if let crate::abi::Lookup::Aggregate(abi) = crate::abi::table::lookup(0, symbol) {
            AGGREGATES.lock().unwrap_or_else(|e| e.into_inner()).insert(index, std::sync::Arc::new(abi.shapes.clone()));
            HOST_AGGREGATE[index].store(1, Ordering::Release);
        }
        let send = match name {
            "objc_msgSend" => Send::Receiver,
            "objc_msgSendSuper2" => Send::Super2,
            "objc_msgSendSuper" => Send::Super,
            _ => Send::None,
        };
        HOST_SENDS[index].store(send as u8, Ordering::Release);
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
    /// Libraries Rosemary answers for in place of the guest's own image, each
    /// with the one provider that speaks for it.
    claims: &'a [(&'a str, &'a dyn SymbolProvider)],
}

impl SymbolProvider for StubbingProvider<'_> {
    fn provides(&self, install_name: &str) -> bool {
        self.inner.iter().any(|p| p.provides(install_name))
    }

    fn stands_for(&self, install_name: &str) -> bool {
        self.claims.iter().any(|&(name, _)| name == install_name)
    }

    fn resolve(&self, sym: &SymbolRef<'_>) -> Option<Resolved> {
        // A claimed library answers from its own provider only, never from a
        // flat one that would take any name asked of it.
        let claimed = match sym.library {
            machish::fixups::LibraryRef::InstallName(name) => {
                self.claims.iter().find(|&&(claim, _)| claim == name).map(|&(_, p)| p)
            }
            _ => None,
        };
        let resolved = match claimed {
            Some(provider) => machish::resolve::resolve_in(&[provider], sym)?,
            None => machish::resolve::resolve_in(self.inner, sym)?,
        };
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
        maclator_jit::set_foreign_code(host_branch_target);

        let eager = eager_binding_shims();
        let corecrypto = super::corecrypto::provider(|host| stubs.stub_for(host));
        // libdispatch is Rosemary's, as in native mode: the host's frameworks
        // and run loop use its queues, and `_dispatch_main_q` is data a guest
        // image binds to, so the guest's own copy cannot stand in.
        let mut dispatch = machish::resolve::SyntheticDylib::new(darwin::library::DISPATCH);
        (darwin::dispatch::MODULE.provide)(&mut exports::NonNull(&mut dispatch));
        // Blocks too: the Objective-C runtime copies and releases them, and the
        // block classes are its objects.
        let mut blocks = machish::resolve::SyntheticDylib::new(darwin::library::SYSTEM_BLOCKS);
        objc::block::provide(&mut exports::NonNull(&mut blocks));
        for (name, class) in objc::block::data_symbols() {
            blocks.define(&name, Resolved { addr: class, kind: SymbolKind::Data, tag: 0 });
        }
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
        inner.push(&dispatch);
        inner.push(&blocks);
        inner.push(&HostFunctions);
        let stubbing = StubbingProvider {
            inner: &inner,
            stubs: &stubs,
            claims: &[(darwin::library::DISPATCH, &dispatch), (darwin::library::SYSTEM_BLOCKS, &blocks)],
        };
        let providers: Vec<&dyn SymbolProvider> = vec![&stubbing];

        darwin::sysctl::set_guest_arch(darwin::sysctl::GuestArch::Arm64);
        // Guest calls reach host functions through stubs, never through the
        // emulator's trampolines.
        crate::trampoline::disarm();
        let loader = Loader::new(Arm64);
        let mut report = loader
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
        // dyld's `__interpose`, which an allocator such as mimalloc uses to own
        // every image's malloc and free.
        crate::interpose::apply(&mut report, &mut memory).map_err(|e| load_error(&e))?;
        crate::dyld::set_executable_path(path, report.root().map_or(0, |i| i.slide));
        if let Some(root) = report.root() {
            crate::dyld::set_executable_header(root.base);
        }
        crate::dyld::register_mapped_images(&report);
        crate::tls::set_translated_entry(stubs.thread_local_thunk());
        crate::tls::register(&report, crate::exec::Engine::Translated);
        // The host never runs arm64 code: a host call into it faults, and
        // `redirect` turns that into a call through the translator.
        let mut code = vec![(stubs.base, stubs.base + (MAX_IMPORTS as u64 + 1) * STUB_BYTES)];
        for seg in report.images.iter().flat_map(|i| &i.segments).filter(|s| s.executable && s.vmsize != 0) {
            unsafe { libc::mprotect(seg.vmaddr as *mut _, seg.vmsize as usize, libc::PROT_READ) };
            code.push((seg.vmaddr, seg.vmaddr + seg.vmsize));
        }
        let _ = GUEST_CODE.set(code);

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
        foundation::processinfo::set_arguments(args);
        Ok(Translated {
            report,
            memory,
            stack,
            stubs,
        })
    }

    /// Run guest code at `entry` until it returns; its x0 and v0.
    fn run(&self, entry: u64, args: &[u64], vectors: &[u64], sp: u64) -> Result<super::aapcs::GuestResult, VmError> {
        let mut cpu = Cpu::new();
        for (slot, &arg) in cpu.x.iter_mut().zip(args) {
            *slot = arg;
        }
        for (slot, &arg) in cpu.v.iter_mut().zip(vectors) {
            *slot = [arg, 0];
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
            Exit::Svc(IMPORT_SVC) if let Some((imp, receiver)) = guest_send_target(cpu) => {
                cpu.x[0] = receiver;
                cpu.pc = imp;
                true
            }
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
            Exit::Svc(ROUTED_SVC) => {
                let entry = cpu.pc - 4;
                let index = ROUTED.lock().unwrap_or_else(|e| e.into_inner()).get(&entry).copied();
                match index {
                    Some(index) => {
                        cpu.x[16] = index;
                        match Translated::call_host(cpu) {
                            Ok(()) => {
                                cpu.pc = cpu.x[30];
                                true
                            }
                            Err(e) => {
                                failure = Some(e);
                                false
                            }
                        }
                    }
                    None => {
                        failure = Some(VmError::Interpret { pc: entry, what: "an unrouted svc #4".into() });
                        false
                    }
                }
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
        let returned = super::aapcs::GuestResult {
            x: [cpu.x[0], cpu.x[1]],
            v: [cpu.v[0][0], cpu.v[1][0], cpu.v[2][0], cpu.v[3][0]],
        };
        failure.map_or(Ok(returned), Err)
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
    /// subsystems Rosemary does not serve, keep pthread keys in an allocator of
    /// their own over the TSD Rosemary's keys live in too, and have a heap of
    /// their own. Each of
    /// those routines that Rosemary implements becomes Rosemary's, as native
    /// mode binds it: the routine's entry turns into its host stub, which also
    /// catches the library's calls to itself. Must run before guest code does.
    fn route_to_host(&self) {
        let mach = (darwin::mach::MODULE.names)();
        self.route(darwin::library::SYSTEM_KERNEL, &mach);
        // Threads, their keys and their locks are darwin's: host threads that
        // enter guest code through the translator, over the TSD both share.
        self.route(darwin::library::SYSTEM_PTHREAD, &darwin_names_in(darwin::library::SYSTEM_PTHREAD));
        // One heap: Rosemary's functions hand the guest memory from darwin's
        // allocator, which the guest then frees.
        // ponytail: a malloc_zone_t's function pointers stay host addresses; a
        // guest calling one directly would need them as stubs.
        self.route(darwin::library::SYSTEM_MALLOC, &darwin_names_in(darwin::library::SYSTEM_MALLOC));
        // The kernel's spawn takes descriptors built from the guest library's
        // own attribute objects; darwin's spawn builds and reads its own.
        let spawn: Vec<&str> = (darwin::spawn::MODULE.names)()
            .into_iter()
            .filter(|name| name.starts_with("posix_spawn"))
            .collect();
        self.route(darwin::library::SYSTEM_KERNEL, &spawn);
    }

    fn route(&self, library: &str, names: &[&str]) {
        let Some(image) = self.report.images.iter().find(|i| i.name == library) else {
            return;
        };
        let code = |va: u64| {
            image.segments.iter().any(|s| s.executable && (s.vmaddr..s.vmaddr + s.vmsize).contains(&va))
        };
        let exports = crate::dyld::program_exports(library);
        // Every routine's start, the image's own ones too: an export can sit
        // just before one only `LC_FUNCTION_STARTS` names.
        let local = machish::Bytes::map(&image.path).ok().and_then(|bytes| {
            let obj = machish::image::MachObject::parse_any(&bytes, Arm64).ok()?;
            machish::image::function_starts(&obj).ok()
        });
        let mut starts: Vec<u64> = exports.iter().map(|&(_, at)| at).collect();
        starts.extend(local.unwrap_or_default().into_iter().map(|at| at.wrapping_add(image.slide)));
        starts.sort_unstable();
        starts.dedup();
        // A stub must not run into the next routine. An entry with no room is a
        // lone `b` to the routine that does the work, with the same arguments,
        // so the stub goes there instead.
        let fits = |entry: u64| {
            let next = starts.partition_point(|&at| at <= entry);
            starts.get(next).is_none_or(|&next| next - entry >= 3 * 4)
        };
        let branch_target = |entry: u64| {
            let insn = unsafe { (entry as *const u32).read() };
            (insn & 0xfc00_0000 == 0x1400_0000).then(|| {
                let offset = ((insn << 6) as i32 >> 6) as i64 * 4;
                entry.wrapping_add(offset as u64)
            })
        };
        let mut patched = std::collections::HashSet::new();
        for (name, entry) in exports.iter().map(|(name, at)| (name.as_str(), *at)) {
            if !code(entry) || !names.contains(&name) {
                continue;
            }
            let (entry, roomy) = match fits(entry) {
                true => (entry, true),
                false => match branch_target(entry).filter(|&target| code(target)) {
                    Some(target) => (target, fits(target)),
                    None => (entry, false),
                },
            };
            if !patched.insert(entry) {
                continue;
            }
            let Some(host) = darwin::own_symbol(name) else {
                continue;
            };
            let stub = self.stubs.stub_for_named(host, &format!("_{name}"));
            if !roomy {
                let index = (stub - self.stubs.base) / STUB_BYTES - 1;
                ROUTED.lock().unwrap_or_else(|e| e.into_inner()).insert(entry, index);
                let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
                let start = entry & !(page - 1);
                let len = (entry + 4 - start) as usize;
                unsafe {
                    libc::mprotect(start as *mut _, len, libc::PROT_READ | libc::PROT_WRITE);
                    (entry as *mut u32).write(svc(ROUTED_SVC));
                    libc::mprotect(start as *mut _, len, libc::PROT_READ);
                }
                continue;
            }
            let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
            let start = entry & !(page - 1);
            let len = (entry + STUB_BYTES - start) as usize;
            unsafe {
                libc::mprotect(start as *mut _, len, libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC);
                std::ptr::copy_nonoverlapping(stub as *const u32, entry as *mut u32, 3);
                libc::mprotect(start as *mut _, len, libc::PROT_READ);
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

    /// A call into guest code from this thread, below whatever guest frame it
    /// is already running.
    fn call_with(&self, entry: u64, args: &[u64], vectors: &[u64]) -> Result<(u64, u64), VmError> {
        self.call_full(entry, args, vectors, &[]).map(|r| (r.x[0], r.v[0]))
    }

    /// [`call_with`], with `stack` as the bytes the callee finds at its sp.
    fn call_full(
        &self,
        entry: u64,
        args: &[u64],
        vectors: &[u64],
        stack: &[u8],
    ) -> Result<super::aapcs::GuestResult, VmError> {
        let mut sp = match GUEST_SP.get() {
            0 if unsafe { libc::gettid() } == MAIN_THREAD.load(Ordering::Acquire) => {
                (self.stack.initial_rsp() + 8) & !0xf
            }
            0 => self.thread_stack()?,
            caller => (caller - RED_ZONE) & !0xf,
        };
        if !stack.is_empty() {
            sp = (sp - stack.len() as u64) & !0xf;
            unsafe { std::ptr::copy_nonoverlapping(stack.as_ptr(), sp as *mut u8, stack.len()) };
        }
        let _darwin = darwin::tls::DarwinThread::enter();
        self.run(entry, args, vectors, sp)
    }

    /// The top of this thread's own guest stack, as large as the main thread's.
    // ponytail: a thread's stack outlives it; reuse them if threads churn.
    fn thread_stack(&self) -> Result<u64, VmError> {
        thread_local! {
            static TOP: Cell<u64> = const { Cell::new(0) };
        }
        if TOP.get() == 0 {
            let range = self.stack.range();
            let stack = Box::leak(Box::new(GuestStack::bare((range.end - range.start) as usize)?));
            TOP.set((stack.initial_rsp() + 8) & !0xf);
        }
        Ok(TOP.get())
    }

    fn call_host(cpu: &mut Cpu) -> Result<(), VmError> {
        let host = Stubs::host(cpu.x[16]).ok_or_else(|| VmError::Interpret {
            pc: cpu.pc,
            what: format!("import stub {} has no host function", cpu.x[16]),
        })?;
        if HOST_AGGREGATE[cpu.x[16] as usize].load(Ordering::Acquire) != 0 {
            let shapes = AGGREGATES.lock().unwrap_or_else(|e| e.into_inner()).get(&(cpu.x[16] as usize)).cloned();
            if let Some(shapes) = shapes {
                let caller_sp = GUEST_SP.replace(cpu.x[31]);
                let caller_lr = GUEST_LR.replace(cpu.x[30]);
                let done = super::aapcs::call(cpu, host, &shapes);
                GUEST_SP.set(caller_sp);
                GUEST_LR.set(caller_lr);
                return done.map_err(|what| VmError::Interpret { pc: cpu.pc, what: what.to_string() });
            }
        }
        let send = HOST_SENDS[cpu.x[16] as usize].load(Ordering::Acquire);
        if let Some(class) = sender_class(send, cpu.x[0])
            && let Some((method, shapes)) = aggregate_send(class, cpu.x[1])
        {
            // A super send names `struct objc_super { receiver, class }`; the
            // implementation itself takes the receiver.
            if send != Send::Receiver as u8 {
                cpu.x[0] = unsafe { (cpu.x[0] as *const u64).read() };
            }
            // The method's own implementation, which takes an indirect result's
            // address first as SysV wants; objc_msgSend would read it as the
            // receiver.
            let imp = unsafe { crate::objc::host::method_getImplementation(method as crate::objc::host::Method) };
            let caller_sp = GUEST_SP.replace(cpu.x[31]);
            let caller_lr = GUEST_LR.replace(cpu.x[30]);
            let done = super::aapcs::call(cpu, imp as usize as u64, &shapes);
            GUEST_SP.set(caller_sp);
            GUEST_LR.set(caller_lr);
            return done.map_err(|what| VmError::Interpret { pc: cpu.pc, what: what.to_string() });
        }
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
        self.call_with(entry, args, &[]).map(|(x0, _)| x0)
    }

    fn prepare(&self) -> Result<(), VmError> {
        MAIN_THREAD.store(unsafe { libc::gettid() }, Ordering::Release);
        ACTIVE.store(self as *const Translated as *mut Translated, Ordering::Release);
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
        // libxpc's start, which libSystem's initializer runs on a Mac and the
        // base has no library for: the task's bootstrap port.
        if let Some(at) = guest("bootstrap_port") {
            use darwin::mach::{space::TASK_SELF, task};
            let mut port = 0;
            if unsafe { task::task_get_special_port(TASK_SELF, task::TASK_BOOTSTRAP_PORT, &mut port) } == 0 {
                unsafe { (at as *mut u32).write(port) };
            }
        }
        for name in ["__libplatform_init", "__pthread_init"] {
            if let Some(init) = guest(name) {
                self.call(init, &[0, envp, apple, 0])?;
            }
        }
        if let Some(init) = guest("_libc_initializer") {
            // Version 1 of _libc_functions, with libSystem's fork hooks; and the
            // ProgramVars dyld would keep for the program.
            let hook = |f: extern "C" fn()| self.stubs.stub_for(f as *const () as u64);
            let functions = [1, hook(fork_prepare), hook(fork_parent), hook(fork_child), 0];
            let functions = Box::leak(Box::new(functions)).as_ptr() as u64;
            let vars = self.program_vars();
            self.call(init, &[functions, envp, apple, vars])?;
        }
        if let Some(init) = guest("__malloc_init") {
            self.call(init, &[apple])?;
        }
        // libobjc's own start, which libSystem's initializer runs next on a Mac.
        if crate::frameworks::using_builtin() {
            crate::shims::variadic::install();
            crate::objc::realize_program(self)?;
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
    fn realize_loaded_objc(&self, report: &LinkReport) -> Result<(), VmError> {
        crate::objc::realize_loaded(self, report)
    }

    fn run_loaded_load_methods(&self, report: &LinkReport) -> Result<usize, VmError> {
        match crate::objc::published() {
            Some(rt) => crate::objc::call_loaded_load_methods(self, rt, report),
            None => Ok(0),
        }
    }

    fn objc_realizer(&self) -> &dyn crate::objc::Realizer {
        self
    }
}

/// Calls an import's host function from translated code without leaving
/// the JIT; anything else, or a failing call, takes the exit path, which
/// reports it.
extern "C" fn host_svc(cpu: *mut Cpu, imm: u32, _next: u64) -> u64 {
    // SAFETY: the JIT passes the Cpu of the thread it is running.
    let cpu = unsafe { &mut *cpu };
    match imm as u16 {
        // A send to a guest method continues at the method itself, which only
        // the exit path can do.
        IMPORT_SVC if guest_send_target(cpu).is_some() => 0,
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

impl crate::objc::Realizer for Translated {
    fn report(&self) -> &LinkReport {
        &self.report
    }

    fn memory(&self) -> Box<dyn crate::abi::GuestMemory + '_> {
        Box::new(super::native::HostView(&self.memory))
    }

    fn is_guest_address(&self, va: u64) -> bool {
        use machish::memory::Regions;
        self.memory.region_at(va).is_some() || crate::dyld::contains(va)
    }

    fn call(&self, f: u64, args: &[u64]) -> Result<u64, VmError> {
        Execution::call(self, f, args)
    }

    /// The guest's own code: a host call into it is redirected into the
    /// translator, so it needs no trampoline.
    fn imp_for(
        &self,
        m: &machish::extensions::objc::ObjcMethod,
    ) -> Result<(u64, Option<&'static str>), &'static str> {
        if let Ok(signature) = crate::objc::encoding::signature(&m.types)
            && signature.shapes.iter().any(|s| matches!(s, crate::abi::aggregate::Shape::Struct(_)))
        {
            let shapes = std::sync::Arc::new(signature.shapes);
            GUEST_METHODS.lock().unwrap_or_else(|e| e.into_inner()).insert(m.imp, shapes);
        }
        Ok((m.imp, None))
    }

    /// The registered class, as for a native image: nothing intercepts the
    /// sends guest code makes.
    fn class_value(&self, rt: &crate::objc::ObjcRuntime, guest_va: u64) -> u64 {
        rt.host_or(guest_va)
    }
}

/// Where a guest's message send goes when the method it finds is guest code,
/// and the receiver it takes: a jump there with every register as the caller
/// set it, as objc_msgSend's own tail call is, so no calling convention is
/// crossed and nothing (such as a C++ result's x8) is lost on the way.
fn guest_send_target(cpu: &Cpu) -> Option<(u64, u64)> {
    let send = HOST_SENDS.get(cpu.x[16] as usize)?.load(Ordering::Acquire);
    let class = sender_class(send, cpu.x[0])?;
    let imp = unsafe {
        crate::objc::host::class_getMethodImplementation(class as crate::objc::host::Class, cpu.x[1] as crate::objc::host::Sel)
    } as usize as u64;
    let images = GUEST_CODE.get()?.get(1..)?;
    if !images.iter().any(|&(start, end)| (start..end).contains(&imp)) {
        return None;
    }
    let receiver = match send == Send::Receiver as u8 {
        true => cpu.x[0],
        false => unsafe { (cpu.x[0] as *const u64).read() },
    };
    Some((imp, receiver))
}

/// The class whose method a send by `send` with first argument `x0` runs.
fn sender_class(send: u8, x0: u64) -> Option<u64> {
    use crate::objc::host;
    if x0 == 0 {
        return None;
    }
    let read = |at: u64| unsafe { (at as *const u64).read() };
    let class = match send {
        s if s == Send::Receiver as u8 => (unsafe { host::object_getClass(x0 as host::Class) }) as u64,
        s if s == Send::Super2 as u8 => (unsafe { host::class_getSuperclass(read(x0 + 8) as host::Class) }) as u64,
        s if s == Send::Super as u8 => read(x0 + 8),
        _ => return None,
    };
    (class != 0).then_some(class)
}

/// The method `class` answers `sel` with, and its argument and result shapes,
/// when any of them is an aggregate the register map cannot carry.
// ponytail: one lock per send; per-thread caches if sends show up in profiles.
fn aggregate_send(class: u64, sel: u64) -> Option<(u64, std::sync::Arc<Vec<crate::abi::aggregate::Shape>>)> {
    use crate::abi::aggregate::Shape;
    use crate::objc::host;
    type Shapes = Option<(u64, std::sync::Arc<Vec<Shape>>)>;
    static KNOWN: std::sync::LazyLock<Mutex<std::collections::HashMap<(u64, u64), Shapes>>> =
        std::sync::LazyLock::new(Default::default);
    if let Some(known) = KNOWN.lock().unwrap_or_else(|e| e.into_inner()).get(&(class, sel)) {
        return known.clone();
    }
    let shapes = (|| {
        let method = unsafe { host::class_getInstanceMethod(class as host::Class, sel as host::Sel) };
        if method.is_null() {
            return None;
        }
        let encoding = unsafe { host::method_getTypeEncoding(method) };
        if encoding.is_null() {
            return None;
        }
        let encoding = unsafe { std::ffi::CStr::from_ptr(encoding) }.to_str().ok()?;
        let signature = crate::objc::encoding::signature(encoding).ok()?;
        signature
            .shapes
            .iter()
            .any(|s| matches!(s, Shape::Struct(_)))
            .then(|| (method as u64, std::sync::Arc::new(signature.shapes)))
    })();
    KNOWN.lock().unwrap_or_else(|e| e.into_inner()).insert((class, sel), shapes.clone());
    shapes
}

/// Guest methods whose signature carries an aggregate, by implementation: a
/// host call into one needs its arguments laid out for AAPCS64.
static GUEST_METHODS: std::sync::LazyLock<
    Mutex<std::collections::HashMap<u64, std::sync::Arc<Vec<crate::abi::aggregate::Shape>>>>,
> = std::sync::LazyLock::new(Default::default);

/// The running translated program, for host calls into its code.
static ACTIVE: std::sync::atomic::AtomicPtr<Translated> = std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

/// Every range of guest code: the images' executable segments and the stub page.
static GUEST_CODE: std::sync::OnceLock<Vec<(u64, u64)>> = std::sync::OnceLock::new();

/// From the fault handler: a SIGSEGV whose pc is guest code is the host calling
/// into it, which continues in [`host_entry`] with the target in r10.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub fn redirect(signal: i32, context: *mut libc::c_void) -> bool {
    let Some(code) = GUEST_CODE.get() else {
        return false;
    };
    if signal != libc::SIGSEGV || context.is_null() {
        return false;
    }
    let regs = unsafe { &mut (*(context as *mut libc::ucontext_t)).uc_mcontext.gregs };
    let pc = regs[libc::REG_RIP as usize] as u64;
    if !code.iter().any(|&(start, end)| (start..end).contains(&pc)) {
        return false;
    }
    regs[libc::REG_R10 as usize] = pc as i64;
    regs[libc::REG_RIP as usize] = host_entry as *const () as usize as i64;
    true
}

/// A SysV function standing for the guest code in r10: it saves the argument
/// registers, runs the guest on them, and returns x0 in rax and v0 in xmm0.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[unsafe(naked)]
unsafe extern "C" fn host_entry() {
    core::arch::naked_asm!(
        "push rbp",
        "mov rbp, rsp",
        "sub rsp, 0x90",
        "mov [rsp], rdi",
        "mov [rsp + 0x08], rsi",
        "mov [rsp + 0x10], rdx",
        "mov [rsp + 0x18], rcx",
        "mov [rsp + 0x20], r8",
        "mov [rsp + 0x28], r9",
        "movsd [rsp + 0x30], xmm0",
        "movsd [rsp + 0x38], xmm1",
        "movsd [rsp + 0x40], xmm2",
        "movsd [rsp + 0x48], xmm3",
        "movsd [rsp + 0x50], xmm4",
        "movsd [rsp + 0x58], xmm5",
        "movsd [rsp + 0x60], xmm6",
        "movsd [rsp + 0x68], xmm7",
        "mov rdi, r10",
        "mov rsi, rsp",
        "lea rdx, [rbp + 0x10]",
        "call {enter}",
        "mov rax, [rsp + 0x70]",
        "movsd xmm0, [rsp + 0x78]",
        "mov rdx, [rsp + 0x80]",
        "movsd xmm1, [rsp + 0x88]",
        "leave",
        "ret",
        enter = sym enter,
    )
}

/// [`host_entry`]'s frame: six integer arguments, eight vector ones, then the
/// results: rax, xmm0, rdx, xmm1. `stack` is the caller's stack arguments, the 7th integer on.
// ponytail: past eight integer arguments the guest would want them on its own
// stack; no callback has needed that yet.
extern "C" fn enter(target: u64, frame: *mut [u64; 18], stack: *const u64) {
    let frame = unsafe { &mut *frame };
    let translated = ACTIVE.load(Ordering::Acquire);
    if translated.is_null() {
        eprintln!("rosemary: the host called guest code at {target:#x} before the program started");
        std::process::abort();
    }
    let translated = unsafe { &*translated };
    let method = GUEST_METHODS.lock().unwrap_or_else(|e| e.into_inner()).get(&target).cloned();
    if let Some(shapes) = method {
        let ints: [u64; 6] = frame[0..6].try_into().unwrap();
        let sse: [u64; 8] = frame[6..14].try_into().unwrap();
        let run = |call: &super::aapcs::GuestCall| {
            translated.call_full(target, &call.x, &call.v, &call.stack).map_err(|e| e.to_string())
        };
        match super::aapcs::from_host(&shapes, &ints, &sse, stack, run) {
            Ok(out) => {
                frame[14] = out.rax;
                frame[15] = out.xmm0;
                frame[16] = out.rdx;
                frame[17] = out.xmm1;
            }
            Err(e) => {
                eprintln!("rosemary: guest method {target:#x}, called by the host: {e}");
                std::process::abort();
            }
        }
        return;
    }
    let stack = unsafe { std::slice::from_raw_parts(stack, 2) };
    let args = [frame[0], frame[1], frame[2], frame[3], frame[4], frame[5], stack[0], stack[1]];
    match translated.call_with(target, &args, &frame[6..14]) {
        Ok((x0, v0)) => {
            frame[14] = x0;
            frame[15] = v0;
        }
        Err(e) => {
            eprintln!("rosemary: guest code {target:#x}, called by the host: {e}");
            std::process::abort();
        }
    }
}

/// Every routine darwin implements for `library`, whichever module defines it.
fn darwin_names_in(library: &str) -> Vec<&'static str> {
    darwin::implemented_names()
        .into_iter()
        .filter(|name| darwin::library_of(name) == Some(library))
        .collect()
}

/// libSystem's fork hooks, which a Mac's libSystem.B carries and the base's
/// does not: each library's handlers, in libSystem's order. libmalloc is
/// darwin's here; libpthread and Mach are the guest's.
extern "C" fn fork_prepare() {
    run_guest_hooks(&["__pthread_atfork_prepare_handlers"]);
    host_hook("_malloc_fork_prepare");
    run_guest_hooks(&["__pthread_atfork_prepare"]);
}

extern "C" fn fork_parent() {
    run_guest_hooks(&["__pthread_atfork_parent"]);
    host_hook("_malloc_fork_parent");
    run_guest_hooks(&["__pthread_atfork_parent_handlers"]);
}

extern "C" fn fork_child() {
    run_guest_hooks(&["__pthread_atfork_child", "__mach_fork_child"]);
    host_hook("_malloc_fork_child");
    run_guest_hooks(&["__pthread_atfork_child_handlers"]);
}

fn run_guest_hooks(names: &[&str]) {
    let translated = ACTIVE.load(Ordering::Acquire);
    if translated.is_null() {
        return;
    }
    for name in names {
        if let Some(hook) = crate::dyld::global_symbol(name) {
            let _ = unsafe { &*translated }.call_with(hook, &[], &[]);
        }
    }
}

fn host_hook(name: &str) {
    if let Some(f) = darwin::own_symbol(name) {
        let f: unsafe extern "C" fn() = unsafe { std::mem::transmute(f as usize as *const ()) };
        unsafe { f() };
    }
}

/// XNU's pipe: both descriptors come back in registers, x0 and x1.
fn pipe(cpu: &mut Cpu) {
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        let error = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        cpu.x[0] = darwin::errno::from_host(error) as u64;
        cpu.cf = 1;
        return;
    }
    cpu.x[0] = fds[0] as u32 as u64;
    cpu.x[1] = fds[1] as u32 as u64;
    cpu.cf = 0;
}

/// XNU's fork: the pid in x0 and, in x1, whether this is the child, which
/// libsystem_kernel's wrapper branches on.
fn fork(cpu: &mut Cpu) {
    let Some(f) = darwin::own_symbol("fork") else {
        cpu.x[0] = libc::ENOSYS as u64;
        cpu.cf = 1;
        return;
    };
    let f: unsafe extern "C" fn() -> i32 = unsafe { std::mem::transmute(f as usize as *const ()) };
    match unsafe { f() } {
        -1 => {
            cpu.x[0] = darwin::errno::guest_errno() as u64;
            cpu.cf = 1;
        }
        pid => {
            cpu.x[0] = pid as u32 as u64;
            cpu.x[1] = (pid == 0) as u64;
            cpu.cf = 0;
        }
    }
}

/// Darwin returns a failed system call's errno in x0 with the carry flag set.
fn syscall(cpu: &mut Cpu) {
    if cpu.x[16] == u64::from(darwin::syscall::numbers::bsd::SYS_fork) {
        return fork(cpu);
    }
    if cpu.x[16] == u64::from(darwin::syscall::numbers::bsd::SYS_pipe) {
        return pipe(cpu);
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn struct_returning_imports_take_the_aggregate_path() {
        let stubs = Stubs::new().expect("stub page");
        let host = struct_returning_imports_take_the_aggregate_path as usize as u64;
        let stub = stubs.stub_for_named(host, "___sincos_stret");
        let index = ((stub - stubs.base) / STUB_BYTES - 1) as usize;
        assert_eq!(HOST_AGGREGATE[index].load(Ordering::Acquire), 1);
    }
}
