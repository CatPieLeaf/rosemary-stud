// Vendored from maclator (see UPSTREAM); kept close to it so updates merge.
#![allow(unused, function_casts_as_integer)]

//! JIT runtime: code cache, dispatcher, block chaining, indirect-branch
//! cache, invalidation. Blocks can also come from the AOT cache (`aot.rs`).

pub mod emit;
mod tier2;
#[cfg(feature = "llvm")]
mod llvm;
#[cfg(test)]
mod budget_flags_selftest;
#[cfg(test)]
mod csel_selftest;
#[cfg(test)]
mod fp_mode_selftest;
#[cfg(test)]
mod loop_selftest;
#[cfg(test)]
mod selftest;
#[cfg(test)]
mod signal_budget_selftest;

use emit::{StubKind, Unit, EXIT_CONTINUE, EXIT_PENDING, EXIT_SPENT, EXIT_SVC, HELPER_COMMPAGE, HELPER_INTERP};
use iced_x86::BlockEncoderOptions;
use maclator_core::cpu::Cpu;
use maclator_core::interp::{self, Exit};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;

/// Cheap multiplicative hasher for u64 keys (guest pcs / host addresses).
#[derive(Default, Clone, Copy)]
pub struct Fx(u64);
impl std::hash::Hasher for Fx {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, b: &[u8]) {
        for &x in b {
            self.0 = (self.0.rotate_left(5) ^ x as u64).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    }
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}
type FastMap<K, V> = HashMap<K, V, std::hash::BuildHasherDefault<Fx>>;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, RwLock};

/// Entries in each thread's indirect-branch translation cache.
pub const IBTC_SIZE: usize = 32768;

const CODE_CACHE_SIZE: u64 = 4 << 30;

// Mach-O prefixes C symbols with an underscore; ELF does not.
#[cfg(target_vendor = "apple")]
macro_rules! sym {
    ($name:literal) => {
        concat!("_", $name)
    };
}
#[cfg(not(target_vendor = "apple"))]
macro_rules! sym {
    ($name:literal) => {
        $name
    };
}

std::arch::global_asm!(
    concat!(".globl ", sym!("maclator_jit_enter_register")),
    concat!(".globl ", sym!("maclator_jit_enter_memory")),
    concat!(".globl ", sym!("maclator_jit_exit_register")),
    concat!(".globl ", sym!("maclator_jit_exit_memory")),
    concat!(".globl ", sym!("maclator_jit_anchor")),
    ".p2align 4",
    concat!(sym!("maclator_jit_enter_register"), ":"),
    "push rbp",
    "mov rbp, rsp",
    "push rbx",
    "push r12",
    "push r13",
    "push r14",
    "push r15",
    // An outer entry's anchor, for entries nested on one Cpu.
    "push qword ptr [rdi + {host_sp}]",
    // The anchor: a waiting-call frame for guest pc 0, so a RET compares
    // with the top frame unconditionally.
    "push 0",
    concat!("lea rax, [rip + ", sym!("maclator_jit_anchor"), "]"),
    "push rax",
    "mov r15, rdi",
    "mov [r15 + {host_sp}], rsp",
    "mov r14, [r15 + {budget}]",
    // Pinned guest registers (emit::PIN_GUEST -> PIN_HOST); rsi is the target.
    "mov rax, rsi",
    "mov rsi, [r15 + {p0}]",
    "mov rdi, [r15 + {p1}]",
    "mov r10, [r15 + {p2}]",
    "mov r11, [r15 + {p3}]",
    "jmp rax",
    ".p2align 4",
    concat!(sym!("maclator_jit_enter_memory"), ":"),
    "push rbp",
    "mov rbp, rsp",
    "push rbx",
    "push r12",
    "push r13",
    "push r14",
    "push r15",
    // An outer entry's anchor, for entries nested on one Cpu.
    "push qword ptr [rdi + {host_sp}]",
    // The anchor: a waiting-call frame for guest pc 0, so a RET compares
    // with the top frame unconditionally.
    "push 0",
    concat!("lea rax, [rip + ", sym!("maclator_jit_anchor"), "]"),
    "push rax",
    "mov r15, rdi",
    "mov [r15 + {host_sp}], rsp",
    // Pinned guest registers (emit::PIN_GUEST -> PIN_HOST); rsi is the target.
    "mov rax, rsi",
    "mov rsi, [r15 + {p0}]",
    "mov rdi, [r15 + {p1}]",
    "mov r10, [r15 + {p2}]",
    "mov r11, [r15 + {p3}]",
    "jmp rax",
    ".p2align 4",
    concat!(sym!("maclator_jit_exit_register"), ":"),
    "mov [r15 + {budget}], r14",
    concat!(sym!("maclator_jit_exit_memory"), ":"),
    // Pinned guest registers back to Cpu (emit::PIN_GUEST <- PIN_HOST).
    "mov [r15 + {p0}], rsi",
    "mov [r15 + {p1}], rdi",
    "mov [r15 + {p2}], r10",
    "mov [r15 + {p3}], r11",
    // Drops guest calls still waiting as host frames.
    "mov rsp, [r15 + {host_sp}]",
    "add rsp, 16",
    "pop qword ptr [r15 + {host_sp}]",
    "pop r15",
    "pop r14",
    "pop r13",
    "pop r12",
    "pop rbx",
    "pop rbp",
    "ret",
    ".p2align 4",
    // A guest return to pc 0 reached the anchor; the dispatcher faults it.
    concat!(sym!("maclator_jit_anchor"), ":"),
    "mov [r15 + {pc}], rax",
    "mov qword ptr [r15 + {reason}], {cont}",
    "mov qword ptr [r15 + {data}], 0",
    "jmp [r15 + {jit_exit}]",
    budget = const maclator_core::cpu::off::BUDGET,
    p0 = const maclator_core::cpu::off::xreg(emit::PIN_GUEST[0] as usize),
    p1 = const maclator_core::cpu::off::xreg(emit::PIN_GUEST[1] as usize),
    p2 = const maclator_core::cpu::off::xreg(emit::PIN_GUEST[2] as usize),
    p3 = const maclator_core::cpu::off::xreg(emit::PIN_GUEST[3] as usize),
    host_sp = const maclator_core::cpu::off::HOST_SP,
    pc = const maclator_core::cpu::off::PC,
    reason = const maclator_core::cpu::off::EXIT_REASON,
    data = const maclator_core::cpu::off::EXIT_DATA,
    jit_exit = const maclator_core::cpu::off::JIT_EXIT,
    cont = const emit::EXIT_CONTINUE,
);

// A tier-2 region's call to a function it does not inline: runs the callee's
// translated code as a guest call made as a host call (push the return address,
// call; the callee's RET returns here when x30 matches). The region has stored
// the guest state. Returns 0 when the callee returned, 1 when it could not be
// called (host stack at its limit, or the target not in the IBTC). A callee that
// leaves for the dispatcher unwinds past this frame and the region's.
std::arch::global_asm!(
    concat!(".globl ", sym!("maclator_tier2_call_register")),
    concat!(".globl ", sym!("maclator_tier2_call_memory")),
    ".p2align 4",
    concat!(sym!("maclator_tier2_call_register"), ":"),
    "push rbp",
    "mov rbp, rsp",
    "push rbx",
    "push r12",
    "push r13",
    "push r14",
    "push r15",
    "mov r15, rdi",
    "mov r14, [r15 + {budget}]",
    "call 2f",
    "mov [r15 + {budget}], r14",
    "jmp 3f",
    ".p2align 4",
    concat!(sym!("maclator_tier2_call_memory"), ":"),
    "push rbp",
    "mov rbp, rsp",
    "push rbx",
    "push r12",
    "push r13",
    "push r14",
    "push r15",
    "mov r15, rdi",
    "call 2f",
    "3:",
    "pop r15",
    "pop r14",
    "pop r13",
    "pop r12",
    "pop rbx",
    "pop rbp",
    "ret",
    "2:",
    "cmp rsp, [r15 + {limit}]",
    "jbe 4f",
    "mov rax, rsi",
    "mov ecx, esi",
    "shr ecx, 2",
    "and ecx, {mask}",
    "shl ecx, 4",
    "add rcx, [r15 + {ibtc}]",
    "cmp rax, [rcx]",
    "jne 4f",
    "mov rbx, [rcx + 8]",
    "mov rsi, [r15 + {p0}]",
    "mov rdi, [r15 + {p1}]",
    "mov r10, [r15 + {p2}]",
    "mov r11, [r15 + {p3}]",
    "push rdx",
    "call rbx",
    "add rsp, 8",
    "mov [r15 + {p0}], rsi",
    "mov [r15 + {p1}], rdi",
    "mov [r15 + {p2}], r10",
    "mov [r15 + {p3}], r11",
    "xor eax, eax",
    "ret",
    "4:",
    "mov eax, 1",
    "ret",
    budget = const maclator_core::cpu::off::BUDGET,
    limit = const maclator_core::cpu::off::HOST_SP_LIMIT,
    ibtc = const maclator_core::cpu::off::IBTC,
    mask = const IBTC_SIZE - 1,
    p0 = const maclator_core::cpu::off::xreg(emit::PIN_GUEST[0] as usize),
    p1 = const maclator_core::cpu::off::xreg(emit::PIN_GUEST[1] as usize),
    p2 = const maclator_core::cpu::off::xreg(emit::PIN_GUEST[2] as usize),
    p3 = const maclator_core::cpu::off::xreg(emit::PIN_GUEST[3] as usize),
);

extern "C" {
    fn maclator_jit_enter_register(cpu: *mut Cpu, code: u64);
    fn maclator_jit_enter_memory(cpu: *mut Cpu, code: u64);
    fn maclator_jit_exit_register();
    fn maclator_jit_exit_memory();
    pub(crate) fn maclator_tier2_call_register(cpu: *mut Cpu, target: u64, link: u64) -> u64;
    pub(crate) fn maclator_tier2_call_memory(cpu: *mut Cpu, target: u64, link: u64) -> u64;
}

/// Lowest host stack pointer at which generated code may still make a guest call
/// a host call: halfway between this thread's first entry and its stack bottom,
/// leaving the rest to host code the guest calls into. `u64::MAX` (never) when
/// the host does not report the stack holding this frame.
fn host_sp_limit() -> u64 {
    thread_local! {
        static LIMIT: u64 = {
            let probe = 0u8;
            let sp = &raw const probe as u64;
            match stack_bounds() {
                Some((low, high)) if (low..high).contains(&sp) => low + (sp - low) / 2,
                _ => u64::MAX,
            }
        };
    }
    LIMIT.with(|l| *l)
}

/// The calling thread's host stack as `low..high`.
fn stack_bounds() -> Option<(u64, u64)> {
    #[cfg(target_vendor = "apple")]
    {
        // SAFETY: the calling thread.
        let (top, size) = unsafe {
            let me = libc::pthread_self();
            (libc::pthread_get_stackaddr_np(me) as u64, libc::pthread_get_stacksize_np(me) as u64)
        };
        Some((top.checked_sub(size)?, top))
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        // SAFETY: a zeroed attribute object is what pthread_getattr_np fills in,
        // and it is only read on success.
        unsafe {
            let mut attr: libc::pthread_attr_t = std::mem::zeroed();
            if libc::pthread_getattr_np(libc::pthread_self(), &mut attr) != 0 {
                return None;
            }
            let mut low = std::ptr::null_mut();
            let mut size = 0;
            let ok = libc::pthread_attr_getstack(&attr, &mut low, &mut size) == 0;
            libc::pthread_attr_destroy(&mut attr);
            ok.then(|| (low as u64, low as u64 + size as u64))
        }
    }
}

#[inline(always)]
unsafe fn maclator_jit_enter(cpu: *mut Cpu, code: u64) {
    unsafe { (*cpu).host_sp_limit = host_sp_limit() };
    if emit::register_budget() {
        maclator_jit_enter_register(cpu, code);
    } else {
        maclator_jit_enter_memory(cpu, code);
    }
}

pub struct CodeCache {
    base: u64,
    end: u64,
    /// Code grows up from `base`.
    code_ptr: AtomicU64,
    /// Chaining slots grow down from `end`.
    slot_ptr: AtomicU64,
}

static CODE: OnceLock<CodeCache> = OnceLock::new();
/// guest pc -> host code
static BLOCKS: RwLock<Option<FastMap<u64, u64>>> = RwLock::new(None);
static TRANSLATE: Mutex<()> = Mutex::new(());
static EPOCH: AtomicU64 = AtomicU64::new(0);
pub static JIT_ENABLED: AtomicBool = AtomicBool::new(true);

/// One translated unit: the guest range it was built from and where its code lives.
struct UnitRec {
    entry: u64,
    host: u64,
    /// Guest byte range [lo, hi) the unit's instructions may come from.
    lo: u64,
    hi: u64,
    alive: bool,
    /// Return sites inside the unit that are entries for their guest pc.
    returns: Vec<(u64, u64)>,
}

/// Bookkeeping that makes invalidation precise: which units cover which guest
/// pages, which chained exit slots jump into which unit, and each slot's
/// default (return-to-dispatcher) continuation.
#[derive(Default)]
struct JitIndex {
    units: Vec<UnitRec>,
    /// 16 KiB guest page -> unit ids overlapping it.
    pages: FastMap<u64, Vec<u32>>,
    /// unit entry host address -> chain slots currently pointing at it.
    incoming: FastMap<u64, Vec<u64>>,
    slot_cont: FastMap<u64, u64>,
}

static INDEX: Mutex<Option<JitIndex>> = Mutex::new(None);
static STATS_BLOCKS: AtomicU64 = AtomicU64::new(0);
static STATS_INSNS: AtomicU64 = AtomicU64::new(0);
static STATS_FALLBACK: AtomicU64 = AtomicU64::new(0);

static STATS_TRANSLATE_NS: AtomicU64 = AtomicU64::new(0);
static STATS_INTERP_BLOCKS: AtomicU64 = AtomicU64::new(0);
static STATS_JIT_ENTRIES: AtomicU64 = AtomicU64::new(0);

/// Executions of a block in the interpreter before it is JIT-compiled.
fn hot_threshold() -> u32 {
    static T: OnceLock<u32> = OnceLock::new();
    *T.get_or_init(|| std::env::var("MACLATOR_JIT_THRESHOLD").ok().and_then(|v| v.parse().ok()).unwrap_or(24))
}

thread_local! {
    static HOT: RefCell<FastMap<u64, u32>> = RefCell::new(FastMap::default());
    static PENDING: Cell<Option<Exit>> = const { Cell::new(None) };
    static IBTC: RefCell<Option<Box<[[u64; 2]]>>> = const { RefCell::new(None) };
    static MY_EPOCH: Cell<u64> = const { Cell::new(0) };
}

pub fn code_cache() -> &'static CodeCache {
    CODE.get_or_init(|| unsafe {
        let p = libc::mmap(std::ptr::null_mut(), CODE_CACHE_SIZE as usize, libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
            libc::MAP_ANON | libc::MAP_PRIVATE, -1, 0);
        assert!(p != libc::MAP_FAILED, "cannot allocate the JIT code cache: {}", std::io::Error::last_os_error());
        let base = p as u64;
        CodeCache { base, end: base + CODE_CACHE_SIZE, code_ptr: AtomicU64::new(base), slot_ptr: AtomicU64::new(base + CODE_CACHE_SIZE) }
    })
}

impl CodeCache {
    /// Reserve `len` bytes of code space (16-byte aligned).
    pub fn alloc(&self, len: u64) -> u64 {
        let len = (len + 15) & !15;
        let p = self.code_ptr.fetch_add(len, Ordering::SeqCst);
        if p + len > self.slot_ptr.load(Ordering::SeqCst) {
            panic!("maclator: JIT code cache exhausted");
        }
        p
    }
    pub fn cursor(&self) -> u64 {
        self.code_ptr.load(Ordering::SeqCst)
    }
    pub fn contains(&self, a: u64) -> bool {
        a >= self.base && a < self.end
    }
}

pub fn lookup(pc: u64) -> Option<u64> {
    BLOCKS.read().unwrap().as_ref().and_then(|m| m.get(&pc).copied())
}

/// Register externally produced code (AOT) for `pc`.
pub fn register_block(pc: u64, host: u64) {
    let mut g = BLOCKS.write().unwrap();
    g.get_or_insert_with(FastMap::default).entry(pc).or_insert(host);
}

/// Register a complete AOT image without taking the global write lock for
/// every block. Keep any live JIT translation that was already published.
pub fn register_blocks(blocks: impl ExactSizeIterator<Item = (u64, u64)>) {
    let mut g = BLOCKS.write().unwrap();
    let map = g.get_or_insert_with(FastMap::default);
    map.reserve(blocks.len());
    for (pc, host) in blocks {
        map.entry(pc).or_insert(host);
    }
}

// ---------------- helpers called from generated code ----------------

static HIST_ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| std::env::var_os("MACLATOR_FALLBACK_HIST").is_some());
static HIST: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);
static HIST_N: AtomicU64 = AtomicU64::new(0);

/// Count executions of instructions that fall back to the interpreter, by mnemonic,
/// and periodically write the top of the histogram to /tmp/maclator-hist-<pid>.txt.
fn note_fallback_exec(insn: u32) {
    thread_local! { static TICK: Cell<u32> = const { Cell::new(0) }; }
    // Sample 1 in 16 executions to keep the overhead small.
    let t = TICK.with(|c| { c.set(c.get().wrapping_add(1)); c.get() });
    if t % 16 != 0 {
        return;
    }
    let text = maclator_core::disasm::disasm(insn);
    // mnemonic plus operand shape (register numbers and immediates collapsed)
    let mn: String = text.chars().map(|c| if c.is_ascii_digit() { 'N' } else { c }).collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ");
    let mn = if mn.len() > 60 { mn[..60].to_string() } else { mn };
    let mut g = HIST.lock().unwrap();
    *g.get_or_insert_with(HashMap::new).entry(mn).or_insert(0) += 1;
    if HIST_N.fetch_add(1, Ordering::Relaxed) % 5_000 == 4_999 {
        let mut v: Vec<_> = g.as_ref().unwrap().iter().collect();
        v.sort_by(|a, b| b.1.cmp(a.1));
        let mut out = String::new();
        for (k, n) in v.iter().take(60) {
            out.push_str(&format!("{n:>12} {k}\n"));
        }
        if let Some(path) = std::env::var_os("MACLATOR_FALLBACK_HIST") {
            let _ = std::fs::write(path, out);
        }
    }
}

extern "C" fn helper_interp(cpu: *mut Cpu, insn: u32, pc: u64) -> u64 {
    if *HIST_ON {
        note_fallback_exec(insn);
    }
    let cpu = unsafe { &mut *cpu };
    cpu.pc = pc;
    match interp::exec(cpu, insn) {
        Ok(()) => 0,
        Err(e) => {
            PENDING.with(|p| p.set(Some(e)));
            cpu.exit_reason = EXIT_PENDING;
            1
        }
    }
}

extern "C" fn helper_commpage(addr: u64) -> u64 {
    maclator_core::mem::host(addr) as u64
}

pub fn commpage_checks() -> bool {
    maclator_core::mem::COMMPAGE_REDIRECT.load(Ordering::Relaxed) != 0
}

/// Read guest instruction words, verifying page readability once per page.
pub fn guest_reader() -> impl Fn(u64) -> Option<u32> {
    let last_ok = Cell::new(u64::MAX);
    move |a: u64| {
        let page = a & !0xfff;
        if last_ok.get() != page {
            let mut b = [0u8; 4];
            if !readable(a, &mut b) {
                return None;
            }
            last_ok.set(page);
        }
        Some(unsafe { std::ptr::read_unaligned(a as *const u32) })
    }
}

// ---------------- translation ----------------

/// Whether the guest can read `a`, without faulting the host.
fn readable(a: u64, out: &mut [u8]) -> bool {
    let local = libc::iovec { iov_base: out.as_mut_ptr().cast(), iov_len: out.len() };
    let remote = libc::iovec { iov_base: a as *mut libc::c_void, iov_len: out.len() };
    // SAFETY: the kernel checks `remote` and copies into `out`, which we own.
    let n = unsafe { libc::process_vm_readv(libc::getpid(), &local, 1, &remote, 1, 0) };
    n == out.len() as isize
}

fn verify_mode() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var_os("MACLATOR_JIT_VERIFY").is_some())
}

fn emit_unit(pc: u64, slot_padding: usize) -> Unit {
    let mut u = Unit::new(StubKind::Patchable, commpage_checks());
    u.slot_padding = slot_padding;
    u.no_internal_jumps = verify_mode();
    let l = u.a.create_label();
    u.labels.insert(pc, l);
    let read = guest_reader();
    emit::emit_block(&mut u, pc, &read);
    u.finish();
    u
}

fn translate(pc: u64) -> u64 {
    let t0 = std::time::Instant::now();
    let r = translate_inner(pc);
    STATS_TRANSLATE_NS.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
    r
}

fn translate_inner(pc: u64) -> u64 {
    let _g = TRANSLATE.lock().unwrap();
    if let Some(h) = lookup(pc) {
        return h;
    }
    let cc = code_cache();
    let ip = cc.cursor();
    // Assemble; if the slot table isn't 8-byte aligned, redo with padding so
    // slot patches are single aligned stores.
    let mut u = emit_unit(pc, 0);
    let mut res = u.a.assemble_options(ip, BlockEncoderOptions::RETURN_NEW_INSTRUCTION_OFFSETS).expect("assemble");
    if let Some(first) = u.first_slot {
        let at = res.label_ip(&first).expect("slot label");
        if at % 8 != 0 {
            let pad = (8 - (at % 8)) as usize;
            u = emit_unit(pc, pad);
            res = u.a.assemble_options(ip, BlockEncoderOptions::RETURN_NEW_INSTRUCTION_OFFSETS).expect("assemble");
        }
    }
    STATS_BLOCKS.fetch_add(1, Ordering::Relaxed);
    STATS_INSNS.fetch_add(u.insns_translated, Ordering::Relaxed);
    STATS_FALLBACK.fetch_add(u.insns_fallback, Ordering::Relaxed);
    let bytes = &res.inner.code_buffer;
    let at = cc.alloc(bytes.len() as u64);
    assert_eq!(at, ip, "code cache raced");
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), at as *mut u8, bytes.len()) };
    let mut ix_guard = INDEX.lock().unwrap();
    let ix = ix_guard.get_or_insert_with(JitIndex::default);
    for s in &u.finished_stubs {
        let cont = res.label_ip(&s.cont).expect("stub label");
        let slot = res.label_ip(&s.slot).expect("slot label");
        unsafe { std::ptr::write_volatile(slot as *mut u64, cont) };
        ix.slot_cont.insert(slot, cont);
    }
    let (mut lo, mut hi) = (pc, pc);
    for &lpc in u.labels.keys() {
        lo = lo.min(lpc);
        hi = hi.max(lpc);
    }
    // The last block can run up to MAX_BLOCK_INSNS instructions past its label.
    let hi = hi + (emit::MAX_BLOCK_INSNS as u64 + 1) * 4;
    let returns: Vec<(u64, u64)> = u.returns.iter().map(|(next, l)| (*next, res.label_ip(l).expect("return label"))).collect();
    let id = ix.units.len() as u32;
    ix.units.push(UnitRec { entry: pc, host: at, lo, hi, alive: true, returns: returns.clone() });
    for page in (lo >> 14)..=((hi - 1) >> 14) {
        ix.pages.entry(page).or_default().push(id);
    }
    drop(ix_guard);
    let mut g = BLOCKS.write().unwrap();
    let blocks = g.get_or_insert_with(FastMap::default);
    blocks.insert(pc, at);
    for (next, host) in returns {
        blocks.entry(next).or_insert(host);
    }
    at
}

fn lookup_or_translate(pc: u64) -> u64 {
    lookup(pc).unwrap_or_else(|| translate(pc))
}

/// Drop the translations built from guest code in [addr, addr+len) (self-modifying code,
/// JIT-generated code being rewritten). Chained jumps into dropped units are reset to
/// return to the dispatcher; threads currently inside old code leave it through their
/// exit slots.
pub fn invalidate_range(addr: u64, len: u64) {
    let _g = TRANSLATE.lock().unwrap();
    let mut ix_guard = INDEX.lock().unwrap();
    let Some(ix) = ix_guard.as_mut() else { return };
    let end = addr.saturating_add(len.max(1));
    tier2::invalidate(addr, end);
    let (p0, p1) = (addr >> 14, (end - 1) >> 14);
    let mut victims: Vec<u32> = Vec::new();
    if p1 - p0 < ix.pages.len() as u64 {
        for p in p0..=p1 {
            if let Some(v) = ix.pages.get(&p) {
                victims.extend(v.iter().copied());
            }
        }
    } else {
        for (p, v) in ix.pages.iter() {
            if *p >= p0 && *p <= p1 {
                victims.extend(v.iter().copied());
            }
        }
    }
    victims.retain(|&id| {
        let u = &ix.units[id as usize];
        u.alive && u.lo < end && u.hi > addr
    });
    if victims.is_empty() {
        return;
    }
    victims.sort_unstable();
    victims.dedup();
    if std::env::var_os("MACLATOR_TRACE").is_some() {
        eprintln!("[maclator] invalidating {} units ({:#x}+{:#x})", victims.len(), addr, len);
    }
    let mut blocks = BLOCKS.write().unwrap();
    for id in victims {
        let entries = {
            let u = &mut ix.units[id as usize];
            u.alive = false;
            let mut e = std::mem::take(&mut u.returns);
            e.push((u.entry, u.host));
            e
        };
        for (entry, host) in entries {
            if let Some(m) = blocks.as_mut() {
                if m.get(&entry) == Some(&host) {
                    m.remove(&entry);
                }
            }
            if let Some(slots) = ix.incoming.remove(&host) {
                for slot in slots {
                    if let Some(cont) = ix.slot_cont.get(&slot) {
                        unsafe { std::ptr::write_volatile(slot as *mut u64, *cont) };
                    }
                }
            }
        }
    }
    drop(blocks);
    // Stale pages entries (dead units) are dropped lazily.
    for p in p0..=p1.min(p0 + 64) {
        if let Some(v) = ix.pages.get_mut(&p) {
            let units = &ix.units;
            v.retain(|&id| units[id as usize].alive);
        }
    }
    EPOCH.fetch_add(1, Ordering::SeqCst);
}

/// Point an exit slot straight at the block for `pc`, remembering the link so the
/// target can be unlinked if it is invalidated.
/// Guest pcs in `lo..hi` that already have a translation: the targets
/// execution has reached there so far.
pub(crate) fn translated_in(lo: u64, hi: u64) -> Vec<u64> {
    let blocks = BLOCKS.read().unwrap();
    blocks.as_ref().map_or_else(Vec::new, |b| b.keys().copied().filter(|pc| (lo..hi).contains(pc)).collect())
}

/// Makes `host` the block for `pc` and unlinks chains into the old one, so
/// they find `host` next time; invalidation of `lo..hi` drops it.
pub(crate) fn promote(pc: u64, host: u64, lo: u64, hi: u64, pages: &std::collections::BTreeSet<u64>) {
    let _g = TRANSLATE.lock().unwrap();
    promote_held(pc, host, lo, hi, pages);
}

/// `promote` for a caller already holding `TRANSLATE`.
pub(crate) fn promote_held(pc: u64, host: u64, lo: u64, hi: u64, pages: &std::collections::BTreeSet<u64>) {
    let mut ix_guard = INDEX.lock().unwrap();
    let ix = ix_guard.get_or_insert_with(JitIndex::default);
    let old = BLOCKS.write().unwrap().get_or_insert_with(FastMap::default).insert(pc, host);
    if let Some(slots) = old.and_then(|old| ix.incoming.remove(&old)) {
        for slot in slots {
            if let Some(cont) = ix.slot_cont.get(&slot) {
                unsafe { std::ptr::write_volatile(slot as *mut u64, *cont) };
            }
        }
    }
    let id = ix.units.len() as u32;
    ix.units.push(UnitRec { entry: pc, host, lo, hi, alive: true, returns: Vec::new() });
    for &page in pages {
        ix.pages.entry(page).or_default().push(id);
    }
    EPOCH.fetch_add(1, Ordering::SeqCst);
}

fn chain_slot(slot: u64, pc: u64, target: u64) {
    let _g = TRANSLATE.lock().unwrap();
    if lookup(pc) != Some(target) {
        return;
    }
    let mut ix_guard = INDEX.lock().unwrap();
    let ix = ix_guard.get_or_insert_with(JitIndex::default);
    if !ix.slot_cont.contains_key(&slot) {
        return; // not a slot we own (AOT code)
    }
    unsafe { std::ptr::write_volatile(slot as *mut u64, target) };
    ix.incoming.entry(target).or_default().push(slot);
}

/// (blocks translated, ms translating, cold blocks interpreted, translated-block entries, fallback insns)
pub fn stats_snapshot() -> (u64, u64, u64, u64, u64) {
    (
        STATS_BLOCKS.load(Ordering::Relaxed),
        STATS_TRANSLATE_NS.load(Ordering::Relaxed) / 1_000_000,
        STATS_INTERP_BLOCKS.load(Ordering::Relaxed),
        STATS_JIT_ENTRIES.load(Ordering::Relaxed),
        STATS_FALLBACK.load(Ordering::Relaxed),
    )
}

pub fn flush_profile() {
    if std::env::var_os("MACLATOR_STATS").is_some() {
        eprintln!(
            "[maclator] jit: {} blocks, {} insns translated ({} via interpreter helper), {:.1} ms translating; {} block entries; {} blocks interpreted (cold)",
            STATS_BLOCKS.load(Ordering::Relaxed),
            STATS_INSNS.load(Ordering::Relaxed),
            STATS_FALLBACK.load(Ordering::Relaxed),
            STATS_TRANSLATE_NS.load(Ordering::Relaxed) as f64 / 1e6,
            STATS_JIT_ENTRIES.load(Ordering::Relaxed),
            STATS_INTERP_BLOCKS.load(Ordering::Relaxed),
        );
        eprintln!("[maclator] loop cache: {} blocks ({} with vector registers)",
            emit::LOOP_CACHE_BLOCKS.load(Ordering::Relaxed),
            emit::VECTOR_LOOP_CACHE_BLOCKS.load(Ordering::Relaxed));
    }
}

// ---------------- dispatcher ----------------

fn setup_cpu(cpu: &mut Cpu) {
    cpu.budget = JIT_BUDGET;
    cpu.jit_exit = if emit::register_budget() {
        maclator_jit_exit_register as *const () as usize as u64
    } else {
        maclator_jit_exit_memory as *const () as usize as u64
    };
    cpu.helpers[HELPER_INTERP] = helper_interp as usize as u64;
    cpu.helpers[HELPER_COMMPAGE] = helper_commpage as usize as u64;
    IBTC.with(|t| {
        let mut t = t.borrow_mut();
        if t.is_none() {
            *t = Some(vec![[1, 0]; IBTC_SIZE].into_boxed_slice());
        }
        cpu.ibtc = t.as_mut().unwrap().as_mut_ptr() as u64;
    });
}

/// A long chained loop must return regularly to deliver signals and observe
/// cache invalidation. This is a guest instruction limit, not a timer.
const JIT_BUDGET: u64 = 65_536;

fn ibtc_insert(pc: u64, host: u64) {
    IBTC.with(|t| {
        if let Some(t) = t.borrow_mut().as_mut() {
            t[((pc >> 2) as usize) & (IBTC_SIZE - 1)] = [pc, host];
        }
    });
}

fn ibtc_clear() {
    IBTC.with(|t| {
        if let Some(t) = t.borrow_mut().as_mut() {
            for e in t.iter_mut() {
                *e = [1, 0];
            }
        }
    });
}

fn cpu_clone(c: &Cpu) -> Box<Cpu> {
    let mut n = Cpu::new();
    n.x = c.x;
    n.pc = c.pc;
    n.set_nzcv(c.nzcv());
    n.v = c.v;
    n.fpcr = c.fpcr;
    n.fpsr = c.fpsr;
    n.tpidr_el0 = c.tpidr_el0;
    n.tpidrro_el0 = c.tpidrro_el0;
    n.excl_addr = c.excl_addr;
    n.excl_val = c.excl_val;
    n.excl_val2 = c.excl_val2;
    n.excl_size = c.excl_size;
    n
}

/// Run one block in the interpreter (reference), undo its memory writes,
/// then run the translated block and compare.
/// Instructions the JIT checker cannot run twice: memory other threads use
/// (exclusive and ordered accesses, atomics) and svc. Undoing the reference
/// run's stores would erase other threads' updates.
pub(crate) fn shares_memory(i: u32) -> bool {
    (i & 0x3F00_0000 == 0x0800_0000)
        || (i & 0x3B20_0C00 == 0x3820_0000 && (i >> 26) & 1 == 0)
        || (i & 0x3F20_0C00 == 0x1900_0000)
        || (i & 0xFFE0_001F == 0xD400_0001)
}

/// MACLATOR_JIT_VERIFY_TIER2 also checks tier-2 regions.
pub(crate) fn verify_tier2() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| verify_mode() && std::env::var_os("MACLATOR_JIT_VERIFY_TIER2").is_some())
}

fn verify_block(cpu: &mut Cpu, host: u64) {
    use maclator_core::mem;
    mem::LOGGING_ENABLED.store(true, Ordering::Relaxed);
    let start_pc = cpu.pc;

    // MACLATOR_JIT_VERIFY=<n> checks each block address only n times, so hot
    // loops stop paying for the reference run.
    static LIMIT: OnceLock<u32> = OnceLock::new();
    let limit = *LIMIT.get_or_init(|| std::env::var("MACLATOR_JIT_VERIFY").ok().and_then(|v| v.parse().ok()).unwrap_or(u32::MAX));
    thread_local! { static CHECKED: RefCell<FastMap<u64, u32>> = RefCell::new(FastMap::default()); }
    let seen = CHECKED.with(|c| { let mut c = c.borrow_mut(); let n = c.entry(start_pc).or_insert(0); *n = n.saturating_add(1); *n });

    let region = tier2::checked_region(host);
    let racy = match region {
        Some((shared, _)) => shared,
        None => (0..emit::MAX_BLOCK_INSNS as u64)
            .map(|k| unsafe { mem::r32(start_pc + 4 * k) })
            .scan(false, |done, i| (!std::mem::replace(done, emit::is_terminator(i))).then_some(i))
            .any(shares_memory),
    };
    // Checking only tier 2: plain blocks run with their full budget, which
    // is also what lets hot code reach tier 2.
    let unchecked = region.is_none() && verify_tier2();
    if racy || seen > limit || unchecked {
        cpu.budget = JIT_BUDGET;
        unsafe { maclator_jit_enter(cpu, host) };
        return;
    }
    // A tier-2 region runs on a small budget, which bounds how far its loops
    // go and so how far the reference has to follow.
    let tier2_budget = emit::MAX_BLOCK_INSNS as u64;
    let most = match region {
        Some((_, len)) => tier2_budget as usize + 2 * len,
        None => emit::MAX_BLOCK_INSNS,
    };
    let initial = cpu_clone(cpu);
    let mut r = cpu_clone(cpu);

    // The reference runs one instruction at a time so the translated code can
    // be compared against the matching reference step.
    let mut steps: Vec<(Box<Cpu>, Vec<(u64, [u8; 16], usize)>)> = Vec::new();
    let mut ref_exit = None;
    let mut executed = Vec::new();
    for _ in 0..most {
        let insn = unsafe { mem::r32(r.pc) };
        executed.push((r.pc, insn));
        let term = emit::is_terminator(insn);
        mem::log_start();
        let res = interp::exec(&mut r, insn);
        steps.push((cpu_clone(&r), mem::log_stop()));
        if let Err(e) = res {
            ref_exit = Some(e);
            break;
        }
        if term && region.is_none() {
            break;
        }
    }

    // Memory as each step left it: walk the undo log backwards.
    let touched: Vec<(u64, usize)> = steps.iter().flat_map(|(_, l)| l.iter().map(|(a, _, n)| (*a, *n))).collect();
    let read = |a: u64, n: usize| {
        let mut b = vec![0u8; n];
        unsafe { std::ptr::copy_nonoverlapping(mem::host(a), b.as_mut_ptr(), n) };
        b
    };
    let mut mem_after: Vec<Vec<Vec<u8>>> = vec![Vec::new(); steps.len()];
    for k in (0..steps.len()).rev() {
        mem_after[k] = touched.iter().map(|&(a, n)| read(a, n)).collect();
        for (a, old, n) in steps[k].1.iter().rev() {
            unsafe { std::ptr::copy_nonoverlapping(old.as_ptr(), mem::host(*a), *n) };
        }
    }
    let mem_before: Vec<Vec<u8>> = touched.iter().map(|&(a, n)| read(a, n)).collect();

    // Budget is charged per instruction in tier 1, so this stops the unit
    // (and any loop it contains) where the reference stopped.
    cpu.budget = match region {
        Some(_) => tier2_budget,
        None => executed.len() as u64,
    };
    cpu.tier2_insns = 0;
    unsafe { maclator_jit_enter(cpu, host) };

    let jit_exited = cpu.exit_reason == EXIT_PENDING || cpu.exit_reason == EXIT_SVC;
    // The reference step to compare with; None is the state before the first.
    let pick: Option<usize> = match region {
        Some(_) => {
            let count = cpu.tier2_insns as i64;
            // Zero: the region did not run; negative: it called out, so the
            // count no longer says how far the reference should go.
            if count <= 0 || count as usize > steps.len() {
                return;
            }
            let k = count as usize - 1;
            // An exit that redoes an instruction elsewhere counted it unrun.
            match steps[k].0.pc != cpu.pc && executed[k].0 == cpu.pc {
                true => k.checked_sub(1),
                false => Some(k),
            }
        }
        // A tier-1 unit may end before the reference block does.
        None => match (!jit_exited && r.pc != cpu.pc)
            .then(|| executed.iter().skip(1).position(|&(pc, _)| pc == cpu.pc))
            .flatten()
        {
            Some(k) => Some(k),
            None => steps.len().checked_sub(1),
        },
    };
    let last = steps.len().checked_sub(1);
    let ref_exit = if pick == last { ref_exit } else { None };
    let (r, want_mem) = match pick {
        Some(k) => (&*steps[k].0, &mem_after[k]),
        None => (&*initial, &mem_before),
    };
    let mut diffs = Vec::new();
    if ref_exit.is_some() != jit_exited {
        diffs.push(format!("exit: ref={:?} jit reason={}", ref_exit, cpu.exit_reason));
    }
    for i in 0..32 {
        if r.x[i] != cpu.x[i] {
            diffs.push(format!("x{i}: ref={:#x} jit={:#x}", r.x[i], cpu.x[i]));
        }
    }
    // Flags the code at the exit overwrites before reading are left unstored.
    let flags_dead = emit::flags_dead_at(cpu.pc, &|a| Some(unsafe { mem::r32(a) }));
    if r.nzcv() != cpu.nzcv() && !flags_dead {
        diffs.push(format!("nzcv: ref={:x} jit={:x}", r.nzcv(), cpu.nzcv()));
    }
    if r.pc != cpu.pc && ref_exit.is_none() {
        diffs.push(format!("pc: ref={:#x} jit={:#x}", r.pc, cpu.pc));
    }
    for i in 0..32 {
        if r.v[i] != cpu.v[i] {
            diffs.push(format!("v{i}: ref={:x?} jit={:x?}", r.v[i], cpu.v[i]));
        }
    }
    for (&(a, n), want) in touched.iter().zip(want_mem) {
        let got = read(a, n);
        if &got != want {
            diffs.push(format!("mem {:#x}: ref={:x?} jit={:x?}", a, want, got));
        }
    }
    if !diffs.is_empty() {
        // Another thread can change memory between the two runs; a block that
        // only ever mismatches once is reported once, real bugs keep counting.
        static SEEN: std::sync::Mutex<Option<HashMap<u64, u32>>> = std::sync::Mutex::new(None);
        let n = {
            let mut g = SEEN.lock().unwrap();
            let c = g.get_or_insert_with(HashMap::new).entry(start_pc).or_insert(0);
            *c += 1;
            *c
        };
        if n == 1 || n.is_power_of_two() {
            let what = match region {
                Some(_) => format!("tier-2 region at {start_pc:#x} after {} insns", pick.map_or(0, |k| k + 1)),
                None => format!("block at {start_pc:#x}"),
            };
            let mut out = format!("\n[verify] MISMATCH #{n} in {what}\n");
            let shown = pick.map_or(0, |k| k + 1).max(1).min(executed.len());
            for (pc, insn) in &executed[shown.saturating_sub(24)..shown] {
                out += &format!("    {:#x}: {:08x}  {}\n", pc, insn, maclator_core::disasm::disasm(*insn));
            }
            for d in diffs.iter().take(12) {
                out += &format!("  {d}\n");
            }
            unsafe { libc::write(2, out.as_ptr() as *const libc::c_void, out.len()) };
        }
    }
}

pub type OnExit<'a> = &'a mut dyn FnMut(&mut Cpu, Exit) -> bool;

static FOREIGN_CODE: OnceLock<fn(u64) -> Option<u64>> = OnceLock::new();

/// Installs the check for branch targets that are not guest code: host
/// functions the runtime handed to the guest (block invokes, callbacks). It
/// returns the guest-callable stand-in to run instead.
pub fn set_foreign_code(stand_in: fn(u64) -> Option<u64>) {
    let _ = FOREIGN_CODE.set(stand_in);
}

/// The stand-in for `pc` if it is not guest code, asked once per thread and pc.
fn foreign(pc: u64) -> Option<u64> {
    thread_local! { static SEEN: RefCell<FastMap<u64, Option<u64>>> = RefCell::new(FastMap::default()); }
    let stand_in = FOREIGN_CODE.get()?;
    SEEN.with(|s| *s.borrow_mut().entry(pc).or_insert_with(|| stand_in(pc)))
}

fn interp_block(cpu: &mut Cpu, on_exit: &mut OnExit) -> bool {
    for _ in 0..emit::MAX_BLOCK_INSNS {
        let insn = unsafe { maclator_core::mem::r32(cpu.pc) };
        // LOCAL DEBUG: follow mimalloc's _NSGetEnviron call.
        let term = emit::is_terminator(insn);
        if let Err(e) = interp::exec(cpu, insn) {
            return on_exit(cpu, e);
        }
        if term {
            break;
        }
    }
    true
}

pub fn run(cpu: &mut Cpu, mut on_exit: OnExit) {
    // A thread's last destructors can run guest code after its JIT state is
    // gone; the interpreter needs none.
    if !JIT_ENABLED.load(Ordering::Relaxed) || HOT.try_with(|_| ()).is_err() {
        while interp_block(cpu, &mut on_exit) {}
        return;
    }
    setup_cpu(cpu);
    let (mut last_pc, mut repeats) = (u64::MAX, 0u64);
    loop {
        if cpu.pc == last_pc {
            repeats += 1;
            if repeats == 20000 && std::env::var_os("MACLATOR_SPIN_DEBUG").is_some() {
                let found = lookup(cpu.pc);
                let hot = HOT.with(|h| h.borrow().get(&cpu.pc).copied());
                let msg = format!("[spin] pc={:#x} lookup={:?} hot={:?} exit_reason={} exit_data={:#x} epoch={} my_epoch={}\n", cpu.pc, found, hot, cpu.exit_reason, cpu.exit_data, EPOCH.load(Ordering::Relaxed), MY_EPOCH.with(|e| e.get()));
                unsafe { libc::write(2, msg.as_ptr() as *const libc::c_void, msg.len()) };
                if let Some(h) = found {
                    let bytes = unsafe { std::slice::from_raw_parts(h as *const u8, 160) };
                    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
                    let m2 = format!("[spin] code {hex}\n");
                    unsafe { libc::write(2, m2.as_ptr() as *const libc::c_void, m2.len()) };
                }
            }
        } else {
            last_pc = cpu.pc;
            repeats = 0;
        }
        let epoch = EPOCH.load(Ordering::Relaxed);
        if MY_EPOCH.with(|e| e.get()) != epoch {
            ibtc_clear();
            MY_EPOCH.with(|e| e.set(epoch));
        }
        let pc = cpu.pc;
        let host = match lookup(pc) {
            Some(h) => h,
            None => {
                if let Some(to) = foreign(pc) {
                    cpu.pc = to;
                    continue;
                }
                // Tiering: interpret cold blocks, compile hot ones.
                let n = HOT.with(|h| {
                    let mut h = h.borrow_mut();
                    let c = h.entry(pc).or_insert(0);
                    *c += 1;
                    *c
                });
                if n < hot_threshold() {
                    STATS_INTERP_BLOCKS.fetch_add(1, Ordering::Relaxed);
                    if !interp_block(cpu, &mut on_exit) {
                        return;
                    }
                    continue;
                }
                translate(pc)
            }
        };
        STATS_JIT_ENTRIES.fetch_add(1, Ordering::Relaxed);
        #[cfg(test)]
        tests::ENTRIES.with(|c| c.set(c.get() + 1));
        cpu.budget = JIT_BUDGET;
        if verify_mode() {
            verify_block(cpu, host);
        } else {
            ibtc_insert(pc, host);
            unsafe { maclator_jit_enter(cpu, host) };
        }
        match cpu.exit_reason {
            EXIT_CONTINUE | EXIT_SPENT => {
                if cpu.budget > JIT_BUDGET && (!verify_mode() || verify_tier2()) {
                    tier2::sample(cpu.pc, &cpu.x, cpu.x[29]);
                }
                let slot = cpu.exit_data;
                // Checking tier 2 keeps chaining, which is what runs code long
                // enough to make it hot, but not into a region to check.
                if slot != 0 && (!verify_mode() || verify_tier2()) {
                    // Chain: point the exit slot straight at the target block.
                    let target = lookup_or_translate(cpu.pc);
                    if !verify_mode() || tier2::checked_region(target).is_none() {
                        chain_slot(slot, cpu.pc, target);
                    }
                }
            }
            EXIT_SVC => {
                let imm = cpu.exit_data as u16;
                if !on_exit(cpu, Exit::Svc(imm)) {
                    return;
                }
            }
            EXIT_PENDING => {
                let e = PENDING.with(|p| p.take()).expect("pending exit");
                if !on_exit(cpu, e) {
                    return;
                }
            }
            r => panic!("bad exit reason {r}"),
        }
        cpu.exit_reason = EXIT_CONTINUE;
        cpu.exit_data = 0;
    }
}

#[cfg(test)]
mod tests {
    use maclator_core::cpu::Cpu;
    use std::cell::Cell;
    use maclator_core::interp::Exit;

    /// Once translated, an `svc` the embedder's handler takes runs inline
    /// instead of reaching `on_exit`.
    #[test]
    fn handled_svc_continues_inline() {
        const HANDLED: u32 = 7;
        const STOP: u16 = 1;
        const ROUNDS: u64 = 100_000;
        const SUBS: u32 = 0xF100_079C; // subs x28, x28, #1
        const BNE_START: u32 = 0x54FF_FFC1; // b.ne .-8
        const fn svc(imm: u32) -> u32 {
            0xD400_0001 | (imm << 5)
        }
        extern "C" fn handler(cpu: *mut Cpu, imm: u32, _next: u64) -> u64 {
            if imm != HANDLED {
                return 0;
            }
            // SAFETY: the JIT passes the running Cpu.
            unsafe { (*cpu).x[0] += 1 };
            1
        }
        let code = [svc(HANDLED), SUBS, BNE_START, svc(STOP as u32)];
        // Leaked: translations are keyed by address and outlive a test.
        let page = vec![0u32; 1024].leak();
        let start = (page.as_ptr() as u64 + 63) & !63;
        for (i, w) in code.iter().enumerate() {
            unsafe { ((start + i as u64 * 4) as *mut u32).write(*w) };
        }
        let mut cpu = Cpu::new();
        cpu.pc = start;
        cpu.x[28] = ROUNDS;
        cpu.helpers[crate::emit::HELPER_SVC] = handler as *const () as usize as u64;
        let mut exited = 0;
        super::run(&mut cpu, &mut |cpu: &mut Cpu, exit: Exit| match exit {
            Exit::Svc(imm) if imm as u32 == HANDLED => {
                exited += 1;
                cpu.x[0] += 1;
                true
            }
            Exit::Svc(STOP) => false,
            other => panic!("unexpected {other:?}"),
        });
        assert_eq!(cpu.x[0], ROUNDS);
        assert!(exited < ROUNDS / 2, "{exited} of {ROUNDS} left the JIT");
    }

    fn run_words(code: &[u32], setup: impl FnOnce(&mut Cpu)) -> Box<Cpu> {
        const STOP: u16 = 1;
        // Leaked: translations are keyed by address and outlive a test.
        let page = vec![0u32; 1024].leak();
        let start = (page.as_ptr() as u64 + 63) & !63;
        for (i, w) in code.iter().enumerate() {
            unsafe { ((start + i as u64 * 4) as *mut u32).write(*w) };
        }
        let mut cpu = Cpu::new();
        cpu.pc = start;
        setup(&mut cpu);
        super::run(&mut cpu, &mut |_: &mut Cpu, exit: Exit| match exit {
            Exit::Svc(STOP) => false,
            other => panic!("unexpected {other:?}"),
        });
        cpu
    }

    const SVC_STOP: u32 = 0xD400_0021;
    const SVC_BAD: u32 = 0xD400_0041;
    const RET: u32 = 0xD65F_03C0;

    /// Recursion deeper than the host-call stack allowance still returns to
    /// every caller.
    #[test]
    fn casa_hands_back_the_old_word_and_stores_the_new() {
        let word = Box::new(0u32);
        let at = &*word as *const u32 as u64;
        // mov w8, #0; mov w9, #1; casa w8, w9, [x20]
        let code = [0x5280_0008, 0x5280_0029, 0x88E8_7E89, SVC_STOP];
        let cpu = run_words(&code, |cpu| cpu.x[20] = at);
        assert_eq!(cpu.x[8], 0, "the old value");
        assert_eq!(*word, 1, "the stored value");
    }

    #[test]
    fn deep_recursion_returns_to_each_caller() {
        const DEPTH: u64 = 200_000;
        let code = [
            0x9400_0002, // bl f
            SVC_STOP,
            0xB400_00C1, // f: cbz x1, done
            0xF81F_0FFE, // str x30, [sp, #-16]!
            0xD100_0421, // sub x1, x1, #1
            0x97FF_FFFD, // bl f
            0xF841_07FE, // ldr x30, [sp], #16
            0x9100_0400, // add x0, x0, #1
            RET,         // done
        ];
        let stack = vec![0u64; DEPTH as usize * 2 + 16];
        let cpu = run_words(&code, |cpu| {
            cpu.x[1] = DEPTH;
            cpu.x[31] = (stack.as_ptr() as u64 + stack.len() as u64 * 8) & !15;
        });
        assert_eq!(cpu.x[0], DEPTH);
    }

    /// Code after a call sees the registers the callee wrote.
    #[test]
    fn code_after_call_sees_callee_writes() {
        const ROUNDS: u64 = 100_000;
        let code = [
            0xD280_00A1, // loop: mov x1, #5
            0x9100_0422, // add x2, x1, #1
            0x9400_0005, // bl f
            0x8B01_0000, // add x0, x0, x1
            0xF100_079C, // subs x28, x28, #1
            0x54FF_FF61, // b.ne loop
            SVC_STOP,
            0xD280_00E1, // f: mov x1, #7
            RET,
        ];
        let cpu = run_words(&code, |cpu| cpu.x[28] = ROUNDS);
        assert_eq!(cpu.x[0], 7 * ROUNDS);
    }

    /// A block ending right after a call leaves for the next block; the return
    /// site is no entry for it, which would lead back to itself.
    #[test]
    fn call_ending_a_full_block_is_no_entry() {
        let mut code = vec![0x9100_0463u32; crate::emit::MAX_BLOCK_INSNS - 1]; // add x3, x3, #1
        code.push(0x9400_0002); // bl f
        code.push(SVC_STOP);
        code.push(RET); // f
        // Leaked: translations are keyed by address and outlive a test.
        let page = vec![0u32; 1024].leak();
        let start = (page.as_ptr() as u64 + 63) & !63;
        for (i, w) in code.iter().enumerate() {
            unsafe { ((start + i as u64 * 4) as *mut u32).write(*w) };
        }
        let u = super::emit_unit(start, 0);
        assert!(u.returns.is_empty());
    }

    /// A branch to host code runs the stand-in the runtime names for it,
    /// never the host bytes as guest instructions.
    #[test]
    fn branch_into_host_code_runs_its_stand_in() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static HOST: AtomicU64 = AtomicU64::new(0);
        static STAND_IN: AtomicU64 = AtomicU64::new(0);
        fn host_function() -> u64 {
            0
        }
        let page = vec![0u32; 64].leak();
        let start = (page.as_ptr() as u64 + 63) & !63;
        for (i, w) in [0xD280_0540u32 /* mov x0, #42 */, RET].iter().enumerate() {
            unsafe { ((start + i as u64 * 4) as *mut u32).write(*w) };
        }
        HOST.store(host_function as usize as u64, Ordering::Relaxed);
        STAND_IN.store(start, Ordering::Relaxed);
        super::set_foreign_code(|pc| {
            (pc == HOST.load(Ordering::Relaxed)).then(|| STAND_IN.load(Ordering::Relaxed))
        });
        let code = [0xD63F_0020, SVC_STOP]; // blr x1
        let cpu = run_words(&code, |cpu| cpu.x[1] = HOST.load(Ordering::Relaxed));
        assert_eq!(cpu.x[0], 42);
    }

    thread_local! {
        /// Dispatcher entries on this thread.
        pub static ENTRIES: Cell<u64> = const { Cell::new(0) };
    }

    /// A tier-2 region that spends the budget hands it back to the
    /// dispatcher, not to tier 1 with the budget wrapped around.
    #[test]
    fn spent_budget_in_tier2_returns_to_the_dispatcher() {
        const OUTER: u64 = 4096;
        const INNER: u64 = 1024;
        let code = [
            0xD282_0003, // mov x3, #OUTER
            0xD280_8004, // outer: mov x4, #INNER
            0x9400_0004, // bl f
            0xF100_0463, // subs x3, x3, #1
            0x54FF_FFA1, // b.ne outer
            SVC_STOP,
            0xF100_0484, // f: subs x4, x4, #1
            0x54FF_FFE1, // b.ne f
            RET,
        ];
        let before = ENTRIES.with(Cell::get);
        run_words(&code, |_| {});
        let spent = OUTER * (INNER * 2 + 4) / super::JIT_BUDGET;
        assert!(ENTRIES.with(Cell::get) - before >= spent, "{} entries", ENTRIES.with(Cell::get) - before);
    }

    /// Pinned registers stay current across tier 1 and a tier-2 loop in both
    /// directions (the call slot leads to the region's bridge).
    #[test]
    fn tier2_calls_out_to_a_function_it_shares_with_two_call_sites() {
        const OUTER: u64 = 1 << 20;
        const PAGE: u64 = 16384;
        let buf = vec![0u32; 3 * PAGE as usize / 4].leak();
        let start = (buf.as_ptr() as u64 + PAGE - 1) & !(PAGE - 1);
        let far = start + PAGE;
        let bl = |from: u64| 0x9400_0000 | ((far - from) / 4) as u32;
        let code = [
            (start, 0xD2A0_0203),
            (start + 4, bl(start + 4)),
            (start + 8, bl(start + 8)),
            (start + 12, 0x9100_0421),
            (start + 16, 0xF100_0463),
            (start + 20, 0x54FF_FF81),
            (start + 24, SVC_STOP),
            (far, 0x9100_0400),
            (far + 4, RET),
        ];
        for (at, w) in code {
            unsafe { (at as *mut u32).write(w) };
        }
        let mut cpu = Cpu::new();
        cpu.pc = start;
        super::run(&mut cpu, &mut |_: &mut Cpu, exit: Exit| match exit {
            Exit::Svc(1) => false,
            other => panic!("unexpected {other:?}"),
        });
        assert_eq!(cpu.x[0], 2 * OUTER);
        assert_eq!(cpu.x[1], OUTER);
        assert_eq!(cpu.x[30], start + 12);
        let read = super::guest_reader();
        let region = super::tier2::discover_for_test(start + 4, &read).expect("loop calling out has a region");
        assert!(!region.contains(&far), "a callee with two call sites is called, not inlined");
    }

    #[test]
    fn tier2_blr_runs_the_seen_target_inline_and_calls_others() {
        const OUTER: u64 = 1 << 20;
        const PAGE: u64 = 16384;
        let buf = vec![0u32; 3 * PAGE as usize / 4].leak();
        let start = (buf.as_ptr() as u64 + PAGE - 1) & !(PAGE - 1);
        let far = start + PAGE;
        let code = [
            (start, 0xD63F_0280),
            (start + 4, 0x9100_0421),
            (start + 8, 0xD63F_02A0),
            (start + 12, 0xAA14_03E9),
            (start + 16, 0xAA15_03F4),
            (start + 20, 0xAA09_03F5),
            (start + 24, 0xF100_0463),
            (start + 28, 0x54FF_FF21),
            (start + 32, SVC_STOP),
            (far, 0x9100_0400),
            (far + 4, RET),
            (far + 8, 0x9100_0800),
            (far + 12, RET),
        ];
        for (at, w) in code {
            unsafe { (at as *mut u32).write(w) };
        }
        let mut cpu = Cpu::new();
        cpu.pc = start;
        cpu.x[3] = OUTER;
        cpu.x[20] = far;
        cpu.x[21] = far + 8;
        super::run(&mut cpu, &mut |_: &mut Cpu, exit: Exit| match exit {
            Exit::Svc(1) => false,
            other => panic!("unexpected {other:?}"),
        });
        assert_eq!(cpu.x[0], 3 * OUTER);
        assert_eq!(cpu.x[1], OUTER);
        assert_eq!((cpu.x[20], cpu.x[21]), (far, far + 8));
        assert_eq!(cpu.x[30], start + 12);
    }

    #[test]
    fn tier1_sees_pinned_writes_of_tier2() {
        // Calls well under the budget, so most return through the bridge
        // rather than the dispatcher. x10 is pinned to rdi, which the bridge
        // passes the Cpu in; the hot return site reads it after every call
        // and resets it, which the region must see in turn.
        const OUTER: u64 = 256;
        const INNER: u64 = 1024;
        let code = [
            0xD280_000A, // mov x10, #0
            0xD280_0005, // mov x5, #0
            0xD280_2003, // mov x3, #OUTER
            0xD280_8004, // outer: mov x4, #INNER
            0x9400_0006, // bl f
            0x8B0A_00A5, // add x5, x5, x10
            0xD280_000A, // mov x10, #0
            0xF100_0463, // subs x3, x3, #1
            0x54FF_FF61, // b.ne outer
            SVC_STOP,
            0x9100_054A, // f: add x10, x10, #1
            0xF100_0484, // subs x4, x4, #1
            0x54FF_FFC1, // b.ne f
            RET,
        ];
        let cpu = run_words(&code, |_| {});
        assert_eq!(cpu.x[5], INNER * OUTER);
    }

    /// A RET to somewhere other than its call site (longjmp) goes there.
    #[test]
    fn return_elsewhere_skips_the_call_site() {
        const ROUNDS: u64 = 100_000;
        let code = [
            0x9400_0003, // loop: bl f
            SVC_BAD,
            SVC_BAD,
            0x1000_005E, // f: adr x30, other
            RET,
            0x9100_0400, // other: add x0, x0, #1
            0xF100_079C, // subs x28, x28, #1
            0x54FF_FF21, // b.ne loop
            SVC_STOP,
        ];
        let cpu = run_words(&code, |cpu| cpu.x[28] = ROUNDS);
        assert_eq!(cpu.x[0], ROUNDS);
    }

    // Differential runs against the interpreter; one test per upstream class.
    macro_rules! classes {
        ($($name:ident => $class:literal, $count:literal;)*) => {$(
            #[test]
            fn $name() {
                super::selftest::run_selftest($class, $count);
            }
        )*};
    }
    classes! {
        dpimm => "dpimm", 20000;
        dpreg => "dpreg", 20000;
        ldst => "ldst", 20000;
        branch => "branch", 20000;
        fma => "fma", 20000;
        operandcache => "operandcache", 2000;
        branchcache => "branchcache", 2000;
        fuse => "fuse", 2000;
        fuse2 => "fuse2", 2000;
        blocks => "blocks", 2000;
        cselchain => "cselchain", 2000;
        fp_modes => "fp-modes", 2000;
        simdfp_probe => "0e000000:0e000000", 200000;
        loopcache => "loopcache", 2000;
        budgetflags => "budgetflags", 0;
        signal_budget => "signal-budget", 0;
        fmla_vector => "bf20fc00:0e20cc00", 20000;
        ext => "bfe08400:2e000000", 20000;
        barriers => "fffff01f:d503301f", 2000;
        ordered_ldst => "mem:3fbf7c00:089f7c00", 20000;
    }
}
