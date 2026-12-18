//! Tier 2: a hot arm64 loop lifted to Cranelift IR as one function and
//! compiled for the host CPU, so guest registers live in host registers across
//! the whole loop and Cranelift picks the host's own instructions (AVX2, FMA,
//! BMI2 as `cranelift-native` finds them). Instructions it does not lift run
//! in the interpreter through `helper_interp`; control leaving the loop
//! returns to the dispatcher, which carries on in tier 1.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, mpsc};

use cranelift_codegen::Context;
use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::types::{
    F32, F32X4, F64, F64X2, I8, I8X16, I16, I16X8, I32, I32X4, I64, I64X2,
};
use cranelift_codegen::ir::{
    AbiParam, AtomicRmwOp, Block, ConstantData, Endianness, Function, InstBuilder, MemFlagsData,
    Signature, Type, UserFuncName, Value,
};
use cranelift_codegen::isa::{CallConv, OwnedTargetIsa};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Switch, Variable};
use maclator_core::cpu::{Cpu, off};

use crate::emit::{EXIT_CONTINUE, EXIT_PENDING, EXIT_SPENT, EXIT_SVC, FPCR_FZ, HELPER_INTERP, native_fma};

/// Regions stay inside their entry's guest page, the unit maclator tracks
/// translations and invalidation by.
const PAGE_SHIFT: u32 = 14;

const SP: usize = 31;
const TBI_MASK: i64 = 0x00FF_FFFF_FFFF_FFFF;

static TRIED: Mutex<Option<BTreeSet<u64>>> = Mutex::new(None);
/// Counts guest code invalidations, so a region compiled meanwhile is dropped.
static INVALIDATIONS: AtomicU64 = AtomicU64::new(0);

/// Tier-2 entry stubs, for the JIT checker: whether the region touches
/// shared memory, and how many instructions it holds.
static BRIDGES: Mutex<Option<HashMap<u64, (bool, usize)>>> = Mutex::new(None);

pub(crate) fn checked_region(host: u64) -> Option<(bool, usize)> {
    BRIDGES.lock().unwrap().as_ref()?.get(&host).copied()
}

pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("MACLATOR_TIER2").as_deref() != Ok("0") && !crate::commpage_checks()
    })
}

/// `pc` was where a budget ran out: compile its loop once, if it has one,
/// and make every entry of it the block tier 1 finds for that pc. A budget
/// often runs out in a function a loop calls, so when `pc` has no loop the
/// return sites are tried outward: `ret` (x30), then the frame records the
/// Apple arm64 ABI keeps at `fp` (x29: caller's x29, then its return address).
pub fn sample(pc: u64, x: &[u64], mut fp: u64) {
    let ret = x[30];
    // Only a pc's first sample looks outward; later ones were answered then.
    if !enabled() || !first_try(pc) {
        return;
    }
    let read = crate::guest_reader();
    if build(pc, x) || sample_at(ret, x) {
        return;
    }
    let word = |a: u64| Some(read(a)? as u64 | (read(a + 4)? as u64) << 32);
    while fp != 0 && fp & 7 == 0 {
        let (Some(next), Some(back)) = (word(fp), word(fp + 8)) else {
            return;
        };
        if sample_at(back, x) || next <= fp {
            return;
        }
        fp = next;
    }
}

fn first_try(pc: u64) -> bool {
    TRIED
        .lock()
        .unwrap()
        .get_or_insert_with(BTreeSet::new)
        .insert(pc)
}

fn sample_at(pc: u64, x: &[u64]) -> bool {
    first_try(pc) && build(pc, x)
}

/// `x` is the guest registers when the budget ran out: a BLR's register then
/// is the target guessed for it, if tier 1 has run code there.
fn build(pc: u64, x: &[u64]) -> bool {
    let read = crate::guest_reader();
    let page = pc >> PAGE_SHIFT;
    let seen = crate::translated_in(page << PAGE_SHIFT, (page + 1) << PAGE_SHIFT);
    let guess = |_: u64, insn: u32| {
        let t = *x.get(bits(insn, 9, 5) as usize)?;
        crate::lookup(t).map(|_| t)
    };
    let Some(region) = discover_calling(pc, &read, &seen, &guess) else {
        return false;
    };
    let generation = INVALIDATIONS.load(Ordering::SeqCst);
    // Taken now: the loop's other entries keep sampling until it is installed.
    TRIED
        .lock()
        .unwrap()
        .get_or_insert_with(BTreeSet::new)
        .extend(&region.entries);
    let Some(code) = compile(&region) else {
        return false;
    };
    install(pc, &region, &code, generation, "cranelift");
    #[cfg(feature = "llvm")]
    let _ = compiler().send((pc, region, generation));
    true
}

/// LLVM builds run on their own thread, so the guest keeps running the
/// Cranelift build meanwhile; the LLVM build then replaces it.
#[cfg(feature = "llvm")]
fn compiler() -> &'static mpsc::Sender<(u64, RegionCode, u64)> {
    static TX: OnceLock<mpsc::Sender<(u64, RegionCode, u64)>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<(u64, RegionCode, u64)>();
        std::thread::Builder::new()
            .name("tier2".into())
            .spawn(move || {
                for (pc, region, generation) in rx {
                    if let Some(code) = compile_llvm(&region) {
                        install(pc, &region, &code, generation, "llvm");
                    }
                }
            })
            .expect("tier-2 compiler thread");
        tx
    })
}

fn install(pc: u64, region: &RegionCode, code: &Code, generation: u64, backend: &str) {
    let _g = crate::TRANSLATE.lock().unwrap();
    // Guest code changed while the region compiled: it may describe old code.
    if INVALIDATIONS.load(Ordering::SeqCst) != generation {
        return;
    }
    let lo = *region.insns.keys().next().unwrap();
    let hi = *region.insns.keys().last().unwrap() + 4;
    let func = place(&code.bytes, code.align);
    let stubs: Option<Vec<(u64, u64)>> = region
        .entries
        .iter()
        .map(|&e| Some((e, place(&bridge(func, e)?, 1))))
        .collect();
    let Some(stubs) = stubs else { return };
    if crate::verify_tier2() {
        let shared = region.insns.values().any(|&i| crate::shares_memory(i));
        let mut bridges = BRIDGES.lock().unwrap();
        for &(_, at) in &stubs {
            bridges.get_or_insert_with(HashMap::new).insert(at, (shared, region.insns.len()));
        }
    }
    let pages: BTreeSet<u64> = region.insns.keys().map(|pc| pc >> PAGE_SHIFT).collect();
    for (entry, at) in stubs {
        crate::promote_held(entry, at, lo, hi, &pages);
    }
    if std::env::var_os("MACLATOR_STATS").is_some() {
        eprintln!(
            "[maclator] tier2 {backend}: {:#x}: {} insns, {} entries, {} bytes",
            pc,
            region.insns.len(),
            region.entries.len(),
            code.bytes.len()
        );
    }
}

#[cfg(test)]
pub(crate) fn discover_for_test(
    pc: u64,
    read: &dyn Fn(u64) -> Option<u32>,
) -> Option<BTreeSet<u64>> {
    discover(pc, read, &[]).map(|r| r.insns.keys().copied().collect())
}

fn place(code: &[u8], align: u64) -> u64 {
    let pad = align.saturating_sub(CODE_ALIGN);
    let at = crate::code_cache()
        .alloc(code.len() as u64 + pad)
        .next_multiple_of(align);
    // SAFETY: freshly allocated space in the RWX code cache.
    unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), at as *mut u8, code.len()) };
    at
}

/// Forgets which pcs were tried in written guest code.
pub fn invalidate(addr: u64, end: u64) {
    INVALIDATIONS.fetch_add(1, Ordering::SeqCst);
    if let Some(t) = TRIED.lock().unwrap().as_mut() {
        t.retain(|&pc| pc < addr || pc >= end);
    }
}

/// A tier-1-shaped entry: tier 1 keeps all guest state in `Cpu` between
/// blocks, so entering tier 2 is a call; its exit then leaves like tier 1's.
/// Tier 1 does not keep `pc` current or the stack aligned, so this does.
fn bridge(func: u64, entry: u64) -> Option<Vec<u8>> {
    use iced_x86::code_asm::*;
    let mut a = CodeAssembler::new(64).ok()?;
    // The region reads Cpu.
    crate::emit::pin_flush(&mut a);
    if crate::emit::register_budget() {
        a.mov(qword_ptr(r15 + off::BUDGET), r14).ok()?;
    }
    a.mov(rax, entry).ok()?;
    a.mov(qword_ptr(r15 + off::PC), rax).ok()?;
    a.push(r12).ok()?;
    a.mov(r12, rsp).ok()?;
    a.and(rsp, -16).ok()?;
    a.mov(rdi, r15).ok()?;
    a.mov(rax, func).ok()?;
    a.call(rax).ok()?;
    a.mov(rsp, r12).ok()?;
    a.pop(r12).ok()?;
    // The region changed Cpu and clobbered caller-saved registers.
    crate::emit::pin_reload(&mut a);
    if crate::emit::register_budget() {
        a.mov(r14, qword_ptr(r15 + off::BUDGET)).ok()?;
    }
    // Continuing at the newest waiting guest call's return address returns to
    // it; elsewhere chains through the IBTC. Waiting calls survive either way,
    // since an exit need not be a RET.
    let mut exit = a.create_label();
    let mut lookup = a.create_label();
    a.cmp(qword_ptr(r15 + off::EXIT_REASON), EXIT_CONTINUE as i32)
        .ok()?;
    a.jne(exit).ok()?;
    // A spent budget (wrapped past JIT_BUDGET) goes to the dispatcher, which
    // samples and checks signals; chaining on would leave tier 1 unbounded.
    a.mov(rax, qword_ptr(r15 + off::PC)).ok()?;
    a.cmp(rax, qword_ptr(rsp + 8)).ok()?;
    a.jne(lookup).ok()?;
    a.ret().ok()?;
    a.set_label(&mut lookup).ok()?;
    a.mov(rcx, rax).ok()?;
    a.shr(ecx, 2).ok()?;
    a.and(ecx, (crate::IBTC_SIZE - 1) as i32).ok()?;
    a.shl(ecx, 4).ok()?;
    a.add(rcx, qword_ptr(r15 + off::IBTC)).ok()?;
    a.cmp(rax, qword_ptr(rcx)).ok()?;
    a.jne(exit).ok()?;
    a.jmp(qword_ptr(rcx + 8)).ok()?;
    a.set_label(&mut exit).ok()?;
    a.jmp(qword_ptr(r15 + off::JIT_EXIT)).ok()?;
    a.assemble(0).ok()
}

fn bits(v: u32, hi: u32, lo: u32) -> u32 {
    (v >> lo) & ((1u32 << (hi - lo + 1)) - 1)
}

fn bit(v: u32, b: u32) -> u32 {
    (v >> b) & 1
}

fn sext(v: u64, n: u32) -> i64 {
    ((v << (64 - n)) as i64) >> (64 - n)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Flow {
    /// Falls through to the next instruction.
    Next,
    /// Always goes to the target.
    Jump(u64),
    /// Goes to the target or falls through.
    Branch(u64),
    /// BL to a known target.
    Link(u64),
    /// Calls out of the region; the callee returns to the next instruction.
    Call,
    /// BR: anywhere execution has been.
    Indirect,
    /// Leaves the region (register branches, svc, system).
    Leave,
}

fn flow(pc: u64, insn: u32) -> Flow {
    if insn & 0x7C00_0000 == 0x1400_0000 {
        let target = pc.wrapping_add((sext((insn & 0x03FF_FFFF) as u64, 26) << 2) as u64);
        return if insn & 0x8000_0000 != 0 {
            Flow::Link(target)
        } else {
            Flow::Jump(target)
        };
    }
    if insn & 0xFF00_0010 == 0x5400_0000 {
        let target = pc.wrapping_add((sext(bits(insn, 23, 5) as u64, 19) << 2) as u64);
        return if bits(insn, 3, 0) >= 14 {
            Flow::Jump(target)
        } else {
            Flow::Branch(target)
        };
    }
    if insn & 0x7E00_0000 == 0x3400_0000 {
        return Flow::Branch(pc.wrapping_add((sext(bits(insn, 23, 5) as u64, 19) << 2) as u64));
    }
    if insn & 0x7E00_0000 == 0x3600_0000 {
        return Flow::Branch(pc.wrapping_add((sext(bits(insn, 18, 5) as u64, 14) << 2) as u64));
    }
    if insn & 0xFFFF_FC1F == 0xD63F_0000 {
        return Flow::Call;
    }
    if insn & 0xFFFF_FC1F == 0xD61F_0000 {
        return Flow::Indirect;
    }
    if crate::emit::is_terminator(insn) {
        return Flow::Leave;
    }
    Flow::Next
}

struct RegionCode {
    entry: u64,
    insns: BTreeMap<u64, u32>,
    /// Return addresses of the BLs whose leaf callees are inlined; RET
    /// continues at the one that matches x30.
    links: Vec<u64>,
    /// Where tier 1 may come in: branch targets, fall-throughs after branches,
    /// and returns from calls.
    entries: Vec<u64>,
    /// Region pcs a BR has been seen to reach.
    indirect: Vec<u64>,
    /// For each RET in an inlined function: the return addresses of the BLs
    /// that call that function (a RET reached through tail jumps counts for
    /// every function it is reached from).
    returns: BTreeMap<u64, Vec<u64>>,
    /// BLRs whose seen target is inlined: pc to target.
    guesses: BTreeMap<u64, u64>,
}

/// `ret`, through x30.
const RET_X30: u32 = 0xD65F_03C0;

/// A load or store; its base (writeback) and second register can change.
fn is_ldst(insn: u32) -> bool {
    insn & 0x0A00_0000 == 0x0800_0000
}

/// The loop through `entry`: instructions in its page that `entry` reaches
/// and that reach `entry` back, plus the bodies of the functions its BLs call
/// (inlined: a BL writes its link to x30 and every RET dispatches on x30 over
/// the links). A BR may go to any pc in `seen`, the profile of where
/// execution has been.
fn discover(entry: u64, read: &dyn Fn(u64) -> Option<u32>, seen: &[u64]) -> Option<RegionCode> {
    discover_calling(entry, read, seen, &|_, _| None)
}

/// `guess` gives a BLR (pc, word) a likely target, inlined like a BL's
/// callee and guarded by a compare.
fn discover_calling(
    entry: u64,
    read: &dyn Fn(u64) -> Option<u32>,
    seen: &[u64],
    guess: &dyn Fn(u64, u32) -> Option<u64>,
) -> Option<RegionCode> {
    let callee = |pc: u64, insn: u32| match flow(pc, insn) {
        Flow::Link(t) => Some(t),
        Flow::Call => guess(pc, insn),
        _ => None,
    };
    let page = entry >> PAGE_SHIFT;
    let mut insns = BTreeMap::new();
    let mut succ: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
    let mut work = vec![entry];
    while let Some(pc) = work.pop() {
        if insns.contains_key(&pc) || pc >> PAGE_SHIFT != page {
            continue;
        }
        let insn = read(pc)?;
        insns.insert(pc, insn);
        let next: Vec<u64> = match flow(pc, insn) {
            Flow::Next => vec![pc + 4],
            Flow::Jump(t) => vec![t],
            Flow::Branch(t) => vec![t, pc + 4],
            // A call is a step to its return site: callees join below and
            // never connect unrelated code to the loop.
            Flow::Link(_) | Flow::Call => vec![pc + 4],
            Flow::Indirect => seen
                .iter()
                .copied()
                .filter(|t| t >> PAGE_SHIFT == page)
                .collect(),
            Flow::Leave => vec![],
        };
        work.extend(next.iter().copied());
        succ.insert(pc, next);
    }
    let mut pred: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
    for (&from, tos) in &succ {
        for &to in tos {
            pred.entry(to).or_default().push(from);
        }
    }
    let mut back = BTreeSet::new();
    let mut work: Vec<u64> = pred.get(&entry).cloned().unwrap_or_default();
    while let Some(pc) = work.pop() {
        if !insns.contains_key(&pc) || !back.insert(pc) {
            continue;
        }
        work.extend(pred.get(&pc).cloned().unwrap_or_default());
    }
    if !back.contains(&entry) {
        // Nothing walked lies on a cycle: no pc in it starts a loop either, so
        // later samples there need no walk.
        let mut indeg: BTreeMap<u64, usize> = insns.keys().map(|&pc| (pc, 0)).collect();
        for t in succ.values().flatten() {
            if let Some(d) = indeg.get_mut(t) {
                *d += 1;
            }
        }
        let mut ready: Vec<u64> = indeg
            .iter()
            .filter(|&(_, &d)| d == 0)
            .map(|(&pc, _)| pc)
            .collect();
        let mut sorted = 0;
        while let Some(pc) = ready.pop() {
            sorted += 1;
            for t in &succ[&pc] {
                if let Some(d) = indeg.get_mut(t) {
                    *d -= 1;
                    if *d == 0 {
                        ready.push(*t);
                    }
                }
            }
        }
        if sorted == insns.len() {
            TRIED
                .lock()
                .unwrap()
                .get_or_insert_with(BTreeSet::new)
                .extend(insns.keys());
        }
        return None;
    }
    insns.retain(|pc, _| back.contains(pc));
    let own: BTreeSet<u64> = insns.keys().copied().collect();
    let indirect_in = |insns: &BTreeMap<u64, u32>| -> Vec<u64> {
        if insns.values().any(|&i| i & 0xFFFF_FC1F == 0xD61F_0000) {
            seen.iter()
                .copied()
                .filter(|t| insns.contains_key(t))
                .collect()
        } else {
            Vec::new()
        }
    };
    // Tier 1 comes in at the loop only, never inside a callee other callers share.
    let mut entries = BTreeSet::from([entry]);
    entries.extend(indirect_in(&insns));
    for (&pc, &insn) in &insns {
        let after = match flow(pc, insn) {
            Flow::Jump(t) => vec![t],
            Flow::Branch(t) => vec![t, pc + 4],
            Flow::Link(_) | Flow::Call => vec![pc + 4],
            _ => vec![],
        };
        entries.extend(after.into_iter().filter(|t| insns.contains_key(t)));
    }
    let entries = entries.into_iter().collect();
    // Bodies of the called functions, nested calls included.
    // A callee on the loop's page is inlined and shared by its call sites; one
    // elsewhere only when the region calls it from one site. Any other BL
    // stays a call out of the region.
    let mut inlined = BTreeSet::new();
    loop {
        let mut sites: BTreeMap<u64, usize> = BTreeMap::new();
        for (&pc, &insn) in &insns {
            if let Some(t) = callee(pc, insn) {
                *sites.entry(t).or_default() += 1;
            }
        }
        let next: Vec<u64> = sites
            .into_iter()
            .filter(|&(t, n)| !inlined.contains(&t) && (t >> PAGE_SHIFT == page || n == 1))
            .map(|(t, _)| t)
            .collect();
        if next.is_empty() {
            break;
        }
        for f in next {
            inlined.insert(f);
            let mut work = vec![f];
            while let Some(pc) = work.pop() {
                if insns.contains_key(&pc) {
                    continue;
                }
                let insn = read(pc)?;
                insns.insert(pc, insn);
                match flow(pc, insn) {
                    Flow::Next | Flow::Call | Flow::Link(_) => work.push(pc + 4),
                    Flow::Jump(t) => work.push(t),
                    Flow::Branch(t) => work.extend([t, pc + 4]),
                    Flow::Indirect | Flow::Leave => {}
                }
            }
        }
    }
    // A call out costs more than tier 1's call, so the loop's own work has to
    // outweigh its calls out; a loop that is mostly calls stays in tier 1.
    // A BLR without a guessed target leaves the loop to tier 1.
    if insns
        .iter()
        .any(|(&pc, &insn)| flow(pc, insn) == Flow::Call && callee(pc, insn).is_none())
    {
        return None;
    }
    let out = |pc: &u64| match flow(*pc, insns[pc]) {
        Flow::Link(_) | Flow::Call => {
            !callee(*pc, insns[pc]).is_some_and(|t| insns.contains_key(&t))
        }
        _ => false,
    };
    let outs = insns.keys().filter(|pc| out(pc)).count();
    if own.iter().filter(|pc| !out(pc)).count() <= outs {
        // Every sample inside this loop would walk it again to the same answer.
        TRIED
            .lock()
            .unwrap()
            .get_or_insert_with(BTreeSet::new)
            .extend(insns.keys());
        return None;
    }
    let links = insns
        .iter()
        .filter(|&(&pc, &insn)| matches!(flow(pc, insn), Flow::Link(_) | Flow::Call))
        .map(|(&pc, _)| pc + 4)
        .collect();
    let guesses = insns
        .iter()
        .filter(|&(&pc, &insn)| flow(pc, insn) == Flow::Call)
        .filter_map(|(&pc, &insn)| Some((pc, callee(pc, insn).filter(|t| insns.contains_key(t))?)))
        .collect();
    let indirect = indirect_in(&insns);
    let mut callers: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
    for (&pc, &insn) in &insns {
        if let Some(t) = callee(pc, insn) {
            callers.entry(t).or_default().push(pc + 4);
        }
    }
    let mut returns: BTreeMap<u64, BTreeSet<u64>> = BTreeMap::new();
    for (&f, sites) in &callers {
        let mut seen = BTreeSet::new();
        let mut work = vec![f];
        while let Some(pc) = work.pop() {
            let Some(&insn) = insns.get(&pc) else {
                continue;
            };
            if !seen.insert(pc) {
                continue;
            }
            match flow(pc, insn) {
                Flow::Next | Flow::Call | Flow::Link(_) => work.push(pc + 4),
                Flow::Jump(t) => work.push(t),
                Flow::Branch(t) => work.extend([t, pc + 4]),
                Flow::Indirect => work.extend(indirect.iter().copied()),
                Flow::Leave if insn & 0xFFFF_FC1F == 0xD65F_0000 => {
                    returns.entry(pc).or_default().extend(sites.iter().copied())
                }
                Flow::Leave => {}
            }
        }
    }
    let returns = returns
        .into_iter()
        .map(|(pc, s)| (pc, s.into_iter().collect()))
        .collect();
    Some(RegionCode {
        entry,
        insns,
        links,
        entries,
        indirect,
        returns,
        guesses,
    })
}

/// SIMD&FP data processing, or a load or store of a vector register.
/// Vector FADD/FSUB/FMUL/FDIV/FMLA/FMLS: they write only their destination.
fn vector_fp(insn: u32) -> bool {
    let sz = bit(insn, 22) != 0;
    let q = bit(insn, 30) != 0;
    let kind = (bit(insn, 29), bit(insn, 23), bits(insn, 15, 11));
    let known = matches!(kind, (0, _, 0b11010) | (1, 0, 0b11011) | (1, 0, 0b11111))
        || (matches!(kind, (0, _, 0b11001)) && native_fma());
    insn & 0x9F20_C400 == 0x0E20_C400 && known && !(sz && !q)
}

fn touches_v(insn: u32) -> bool {
    (insn >> 25) & 7 == 7 || (insn & 0x0A00_0000 == 0x0800_0000 && bit(insn, 26) != 0)
}

impl RegionCode {
    /// Vector registers named by the region's SIMD&FP instructions.
    fn vregs(&self) -> Vec<usize> {
        let mut used = [false; 32];
        for &insn in self.insns.values().filter(|&&i| touches_v(i)) {
            for r in [
                bits(insn, 4, 0),
                bits(insn, 9, 5),
                bits(insn, 14, 10),
                bits(insn, 20, 16),
            ] {
                used[r as usize] = true;
            }
        }
        (0..32).filter(|&i| used[i]).collect()
    }

    /// Every register an instruction of the region names in any operand
    /// field; the others are never read or written, so they stay in `Cpu`.
    fn regs(&self) -> Vec<usize> {
        let mut used = [false; 32];
        // BL writes the link register without naming it.
        used[30] = !self.links.is_empty();
        for &insn in self.insns.values() {
            for r in [
                bits(insn, 4, 0),
                bits(insn, 9, 5),
                bits(insn, 14, 10),
                bits(insn, 20, 16),
            ] {
                used[r as usize] = true;
            }
        }
        (0..32).filter(|&i| used[i]).collect()
    }
}

fn isa() -> Option<&'static OwnedTargetIsa> {
    static ISA: OnceLock<Option<OwnedTargetIsa>> = OnceLock::new();
    ISA.get_or_init(|| {
        let mut flags = settings::builder();
        flags.set("opt_level", "speed").ok()?;
        flags.set("preserve_frame_pointers", "false").ok()?;
        flags.set("enable_verifier", "false").ok()?;
        cranelift_native::builder()
            .ok()?
            .finish(settings::Flags::new(flags))
            .ok()
    })
    .as_ref()
}

/// Machine code and the alignment its start needs.
pub(crate) struct Code {
    pub bytes: Vec<u8>,
    pub align: u64,
}

/// What `CodeCache::alloc` aligns to.
const CODE_ALIGN: u64 = 16;

fn lift(region: &RegionCode) -> Option<Function> {
    let isa = isa()?;
    let ptr = isa.pointer_type();
    let mut sig = Signature::new(CallConv::SystemV);
    sig.params.push(AbiParam::new(ptr));
    let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
    let mut fctx = FunctionBuilderContext::new();
    let mut b = FunctionBuilder::new(&mut func, &mut fctx);
    let mut l = Lifter::new(&mut b, region);
    l.lift();
    // ponytail: regions needing the interpreter stay in tier 1 until the
    // lifter covers what they use; a helper call per iteration loses to it.
    if l.interpreted > 0 {
        return None;
    }
    b.seal_all_blocks();
    b.finalize(isa.frontend_config());
    Some(func)
}

/// The LLVM build of a region, made after its Cranelift build is running.
#[cfg(feature = "llvm")]
fn compile_llvm(region: &RegionCode) -> Option<Code> {
    crate::llvm::compile(&lift(region)?)
}

/// With LLVM, tests run the code that ends up installed.
#[cfg(test)]
fn compile_for_test(region: &RegionCode) -> Option<Code> {
    #[cfg(feature = "llvm")]
    if let Some(code) = compile_llvm(region) {
        return Some(code);
    }
    compile(region)
}

fn compile(region: &RegionCode) -> Option<Code> {
    let isa = isa()?;
    let func = lift(region)?;
    let mut ctx = Context::for_function(func);
    let code = match ctx.compile(&**isa, &mut Default::default()) {
        Ok(code) => code,
        // A lifter bug, not a region property: tests must see it.
        Err(e) if cfg!(test) => panic!("tier 2 built invalid IR: {:?}", e.inner),
        Err(_) => return None,
    };
    if !code.buffer.relocs().is_empty() {
        return None;
    }
    Some(Code {
        bytes: code.code_buffer().to_vec(),
        align: CODE_ALIGN,
    })
}

/// Vector FP operations lifted with one NaN check for the whole run, so they
/// stay in one block: on a NaN the run is redone by the interpreter.
struct FpRun {
    pc: u64,
    v: [Value; 32],
    vlow: [Option<Value>; 32],
    /// Nonzero when the FPCR asks for more than default NaNs.
    other_mode: Value,
    nan: Option<Value>,
    /// Lanes that would differ under FPCR.FZ.
    flushed: Option<Value>,
}

struct Lifter<'a, 'b> {
    b: &'a mut FunctionBuilder<'b>,
    region: &'a RegionCode,
    cpu: Value,
    x: [Variable; 32],
    v: [Variable; 32],
    /// FPCR is the default, so host FP gives the guest's rounding.
    fp_default: Variable,
    /// FPCR is exactly FZ: host FP is right unless a denormal is involved.
    fp_fz: Variable,
    /// Scalar FP operands read by the instruction being lifted.
    fp_operands: Vec<Value>,
    /// Guest instructions executed, kept only for the JIT checker.
    counted: Option<Variable>,
    nzcv: [Variable; 4],
    /// Operands of the last flag-setting operation and its `Kind::tag`.
    fa: Variable,
    fb: Variable,
    fkind: Variable,
    /// The kind here when every path agrees on it; `None` reads `fkind`.
    kind: Option<Kind>,
    /// The kind on every edge into a pc so far; `None` where they disagree.
    edge_kinds: BTreeMap<u64, Option<Kind>>,
    budget: Variable,
    /// The next pc, exit reason and exit data for the exit block.
    exit: [Variable; 3],
    exit_block: Option<Block>,
    /// The instruction word and pc for the shared interpreter block.
    interp: [Variable; 2],
    interp_block: Option<Block>,
    /// Where interpreted instructions continue; their kind is only known at
    /// run time, as the shared block joins them late.
    interp_next: BTreeSet<u64>,
    /// The target and return address for the shared call-out block.
    call: [Variable; 2],
    call_block: Option<Block>,
    /// Return addresses of the calls made out of the region.
    call_links: BTreeSet<u64>,
    /// Scalar FP values whose zero-extended vector is the register's value,
    /// so scalar chains skip re-zeroing the upper lanes; exits rebuild the
    /// vector themselves.
    vlow: [Option<Value>; 32],
    /// `vlow` on entry to a forward-branch target, joined over its edges.
    edge_vlow: BTreeMap<u64, [Option<Value>; 32]>,
    /// pcs reached other than by falling through from the one before.
    joins: BTreeSet<u64>,
    run: Option<FpRun>,
    /// The scalar `lane0` last widened, for `fp` to shadow.
    last_scalar: Option<Value>,
    blocks: BTreeMap<u64, Block>,
    pc: u64,
    interpreted: usize,
}

/// What the guest's NZCV currently is: materialized in the flag variables,
/// or still the operands of the last flag-setting operation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Mat,
    Sub(bool),
    Add(bool),
    Logic(bool),
}

impl Kind {
    const ALL: [Kind; 7] = [
        Kind::Mat,
        Kind::Sub(false),
        Kind::Sub(true),
        Kind::Add(false),
        Kind::Add(true),
        Kind::Logic(false),
        Kind::Logic(true),
    ];

    fn tag(self) -> i64 {
        Kind::ALL.iter().position(|&k| k == self).unwrap() as i64
    }
}

const N: usize = 0;
const Z: usize = 1;
const C: usize = 2;
const V: usize = 3;
const FLAG_OFFSETS: [usize; 4] = [off::NF, off::ZF, off::CF, off::VF];

fn mem() -> MemFlagsData {
    MemFlagsData::trusted()
}

/// `Cpu::v` is only 8-byte aligned.
fn vmem() -> MemFlagsData {
    MemFlagsData::new().with_notrap()
}

fn guest() -> MemFlagsData {
    MemFlagsData::new()
}

impl<'a, 'b> Lifter<'a, 'b> {
    fn new(b: &'a mut FunctionBuilder<'b>, region: &'a RegionCode) -> Self {
        let x = std::array::from_fn(|_| b.declare_var(I64));
        let v = std::array::from_fn(|_| b.declare_var(I8X16));
        let fp_default = b.declare_var(I8);
        let fp_fz = b.declare_var(I8);
        let counted = crate::verify_tier2().then(|| b.declare_var(I64));
        let nzcv = std::array::from_fn(|_| b.declare_var(I8));
        let fa = b.declare_var(I64);
        let fb = b.declare_var(I64);
        let fkind = b.declare_var(I8);
        let budget = b.declare_var(I64);
        let exit = std::array::from_fn(|_| b.declare_var(I64));
        let interp = std::array::from_fn(|_| b.declare_var(I64));
        let call = std::array::from_fn(|_| b.declare_var(I64));
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let cpu = b.block_params(entry)[0];
        Lifter {
            b,
            region,
            cpu,
            x,
            v,
            fp_default,
            fp_fz,
            fp_operands: Vec::new(),
            counted,
            nzcv,
            fa,
            fb,
            fkind,
            kind: Some(Kind::Mat),
            edge_kinds: BTreeMap::new(),
            exit,
            exit_block: None,
            interp,
            interp_block: None,
            interp_next: BTreeSet::new(),
            call,
            call_block: None,
            call_links: BTreeSet::new(),
            vlow: [None; 32],
            edge_vlow: BTreeMap::new(),
            joins: BTreeSet::new(),
            run: None,
            last_scalar: None,
            budget,
            blocks: BTreeMap::new(),
            pc: 0,
            interpreted: 0,
        }
    }

    fn load_state(&mut self) {
        for i in self.region.regs() {
            let v = self.b.ins().load(I64, mem(), self.cpu, off::xreg(i) as i32);
            self.b.def_var(self.x[i], v);
        }
        for i in self.region.vregs() {
            let v = self
                .b
                .ins()
                .load(I8X16, vmem(), self.cpu, off::vreg(i) as i32);
            self.b.def_var(self.v[i], v);
        }
        let fpcr = self.b.ins().load(I64, mem(), self.cpu, off::FPCR as i32);
        let controls = self.b.ins().band_imm_s(fpcr, !(FPCR_FZ as i64));
        let default = self.b.ins().icmp_imm_s(IntCC::Equal, controls, 0);
        self.b.def_var(self.fp_default, default);
        let fz = self.b.ins().icmp_imm_s(IntCC::Equal, fpcr, FPCR_FZ as i64);
        self.b.def_var(self.fp_fz, fz);
        for f in 0..4 {
            let v = self
                .b
                .ins()
                .load(I8, mem(), self.cpu, FLAG_OFFSETS[f] as i32);
            self.b.def_var(self.nzcv[f], v);
        }
        let mat = self.b.ins().iconst(I8, Kind::Mat.tag());
        self.b.def_var(self.fkind, mat);
        self.kind = Some(Kind::Mat);
        let v = self.b.ins().load(I64, mem(), self.cpu, off::BUDGET as i32);
        self.b.def_var(self.budget, v);
    }

    fn store_state(&mut self) {
        for i in self.region.regs() {
            let v = self.b.use_var(self.x[i]);
            self.b.ins().store(mem(), v, self.cpu, off::xreg(i) as i32);
        }
        for i in self.region.vregs() {
            let v = self.b.use_var(self.v[i]);
            self.b.ins().store(vmem(), v, self.cpu, off::vreg(i) as i32);
        }
        let flags = self.materialized();
        for f in 0..4 {
            self.b
                .ins()
                .store(mem(), flags[f], self.cpu, FLAG_OFFSETS[f] as i32);
        }
        let v = self.b.use_var(self.budget);
        self.b.ins().store(mem(), v, self.cpu, off::BUDGET as i32);
        if let Some(counted) = self.counted {
            let n = self.b.use_var(counted);
            self.b.ins().store(mem(), n, self.cpu, off::TIER2_INSNS as i32);
        }
    }

    /// Leaves for the dispatcher through the region's one exit block, so
    /// the state stores exist once rather than at every exit.
    fn leave(&mut self, pc: Value, reason: u64, data: u64) {
        self.widen_shadows();
        let r = self.b.ins().iconst(I64, reason as i64);
        let d = self.b.ins().iconst(I64, data as i64);
        self.b.def_var(self.exit[0], pc);
        self.b.def_var(self.exit[1], r);
        self.b.def_var(self.exit[2], d);
        let blk = match self.exit_block {
            Some(blk) => blk,
            None => {
                let blk = self.cold_block();
                *self.exit_block.insert(blk)
            }
        };
        self.b.ins().jump(blk, &[]);
    }

    /// A block off the hot path, laid out after it.
    fn cold_block(&mut self) -> Block {
        let blk = self.b.create_block();
        self.b.set_cold_block(blk);
        blk
    }

    /// Stores state, the next pc and the exit, and returns.
    fn finish_exit(&mut self) {
        let Some(blk) = self.exit_block else { return };
        self.b.switch_to_block(blk);
        self.kind = None;
        self.store_state();
        for (var, at) in self
            .exit
            .into_iter()
            .zip([off::PC, off::EXIT_REASON, off::EXIT_DATA])
        {
            let v = self.b.use_var(var);
            self.b.ins().store(mem(), v, self.cpu, at as i32);
        }
        self.b.ins().return_(&[]);
    }

    /// At an exit whose target sets NZCV before reading it, the flags are
    /// dead: constants stand in so the loop need not keep their inputs live.
    fn forget_dead_flags(&mut self, target: u64) {
        let insns = &self.region.insns;
        if !crate::emit::flags_dead_at(target, &|pc| insns.get(&pc).copied()) {
            return;
        }
        let zero = self.b.ins().iconst(I8, 0);
        for f in 0..4 {
            self.b.def_var(self.nzcv[f], zero);
        }
        let mat = self.b.ins().iconst(I8, Kind::Mat.tag());
        self.b.def_var(self.fkind, mat);
        let zero = self.b.ins().iconst(I64, 0);
        self.b.def_var(self.fa, zero);
        self.b.def_var(self.fb, zero);
    }

    fn leave_to(&mut self, pc: u64) {
        self.forget_dead_flags(pc);
        let v = self.b.ins().iconst(I64, pc as i64);
        self.leave(v, EXIT_CONTINUE, 0);
    }

    fn lift(&mut self) {
        // The operands are only read under their own kind; any value will do.
        let zero = self.b.ins().iconst(I64, 0);
        self.b.def_var(self.fa, zero);
        self.b.def_var(self.fb, zero);
        if let Some(counted) = self.counted {
            self.b.def_var(counted, zero);
        }
        self.load_state();
        let pcs: Vec<u64> = self.region.insns.keys().copied().collect();
        for &pc in &pcs {
            let blk = self.b.create_block();
            self.blocks.insert(pc, blk);
        }
        let at = self.b.ins().load(I64, mem(), self.cpu, off::PC as i32);
        let mut switch = Switch::new();
        for &entry in &self.region.entries {
            switch.set_entry(entry as u128, self.blocks[&entry]);
        }
        let unknown = self.b.create_block();
        switch.emit(self.b, at, unknown);
        self.b.switch_to_block(unknown);
        self.b
            .ins()
            .trap(cranelift_codegen::ir::TrapCode::unwrap_user(1));
        // Where control can arrive from later code or from outside, the
        // kind is only known at run time.
        let mut merges: BTreeSet<u64> = self.region.entries.iter().copied().collect();
        for (&pc, &insn) in &self.region.insns {
            let targets = match flow(pc, insn) {
                Flow::Jump(t) | Flow::Branch(t) => vec![t],
                Flow::Indirect => self.region.indirect.clone(),
                _ => vec![],
            };
            merges.extend(targets.into_iter().filter(|&t| t <= pc));
            // Callee code is reached from every call site, links from every RET.
            if let Flow::Link(t) = flow(pc, insn) {
                merges.extend([t, pc + 4]);
            }
            if flow(pc, insn) == Flow::Call {
                merges.insert(pc + 4);
                merges.extend(self.region.guesses.get(&pc));
            }
        }
        self.joins = merges.clone();
        for (&pc, &insn) in &self.region.insns {
            match flow(pc, insn) {
                Flow::Jump(t) | Flow::Branch(t) => {
                    self.joins.insert(t);
                }
                Flow::Indirect => self.joins.extend(&self.region.indirect),
                _ => {}
            }
        }
        for &pc in &pcs {
            let blk = self.blocks[&pc];
            self.b.switch_to_block(blk);
            self.pc = pc;
            let merge = merges.contains(&pc) || self.interp_next.contains(&pc);
            self.kind = if merge {
                None
            } else {
                self.edge_kinds.get(&pc).copied().flatten()
            };
            self.vlow = match self.edge_vlow.get(&pc) {
                Some(v) if !merge => *v,
                _ => [None; 32],
            };
            let insn = self.region.insns[&pc];
            if let Some(counted) = self.counted {
                let n = self.b.use_var(counted);
                let n = self.b.ins().iadd_imm_s(n, 1);
                self.b.def_var(counted, n);
            }
            self.insn(insn);
        }
        self.finish_call();
        self.finish_interp();
        self.finish_exit();
    }

    /// Continues at `target`: inside the region by a jump, charging the
    /// budget on backward edges; outside it by leaving.
    fn goto(&mut self, target: u64) {
        let charge = if target <= self.pc {
            ((self.pc - target) / 4 + 1) as i64
        } else {
            0
        };
        self.goto_charging(target, charge);
    }

    /// An inlined call or return: one instruction of budget, whatever the
    /// distance (a call to lower code is no loop of that span).
    fn goto_call(&mut self, target: u64) {
        self.goto_charging(target, 1);
    }

    fn goto_charging(&mut self, target: u64, charge: i64) {
        let Some(&blk) = self.blocks.get(&target) else {
            self.leave_to(target);
            return;
        };
        let here = self.kind;
        let joined = self.edge_kinds.entry(target).or_insert(here);
        if *joined != here {
            *joined = None;
        }
        let low = self.vlow;
        let joined = self.edge_vlow.entry(target).or_insert(low);
        for (j, l) in joined.iter_mut().zip(low) {
            if *j != l {
                *j = None;
            }
        }
        if charge > 0 {
            let budget = self.b.use_var(self.budget);
            let left = self.b.ins().iadd_imm_s(budget, -charge);
            self.b.def_var(self.budget, left);
            let out = self
                .b
                .ins()
                .icmp_imm_u(IntCC::UnsignedLessThan, budget, charge);
            let stay = self.b.create_block();
            let exit = self.cold_block();
            self.b.ins().brif(out, exit, &[], stay, &[]);
            self.b.switch_to_block(exit);
            self.forget_dead_flags(target);
            let pc = self.b.ins().iconst(I64, target as i64);
            self.leave(pc, EXIT_SPENT, 0);
            self.b.switch_to_block(stay);
        }
        self.b.ins().jump(blk, &[]);
    }

    /// A BR inside the region: a jump table over the region's words, so the
    /// host predicts it like the guest's own table; targets the profile saw
    /// are charged like direct branches, anything else leaves.
    fn dispatch(&mut self, target: Value) {
        // BR targets are on the loop's page; inlined callees elsewhere are not.
        let page = self.region.entry >> PAGE_SHIFT;
        let mut here = self
            .region
            .insns
            .keys()
            .filter(|pc| *pc >> PAGE_SHIFT == page);
        let lo = *here.next().unwrap();
        let hi = here.last().copied().unwrap_or(lo);
        let other = self.cold_block();
        let mut switch = Switch::new();
        let mut arms = Vec::new();
        for pc in (lo..=hi).step_by(4) {
            let arm = if self.region.indirect.contains(&pc) {
                let arm = self.b.create_block();
                arms.push((pc, arm));
                arm
            } else {
                other
            };
            switch.set_entry(((pc - lo) / 4) as u128, arm);
        }
        // Misaligned or out-of-range targets rotate to an index past the table.
        let rel = self.b.ins().iadd_imm_s(target, -(lo as i64));
        let index = self.b.ins().rotr_imm_u(rel, 2);
        switch.emit(self.b, index, other);
        for (pc, arm) in arms {
            self.b.switch_to_block(arm);
            self.goto(pc);
        }
        self.b.switch_to_block(other);
        self.leave(target, EXIT_CONTINUE, 0);
    }

    fn branch(&mut self, cond: Value, target: u64) {
        let taken = self.b.create_block();
        let not = self.b.create_block();
        self.b.ins().brif(cond, taken, &[], not, &[]);
        self.b.switch_to_block(taken);
        self.goto(target);
        self.b.switch_to_block(not);
        self.goto(self.pc + 4);
    }

    fn fallthrough(&mut self) {
        self.goto(self.pc + 4);
    }

    /// A constant of `ty`, zero-extended as Cranelift wants narrow ones.
    fn k(&mut self, ty: Type, v: i64) -> Value {
        let v = if ty == I64 {
            v
        } else {
            v & ((1i64 << ty.bits()) - 1)
        };
        self.b.ins().iconst(ty, v)
    }

    // ---- registers ----

    /// Register `n` as `ty`; 31 is the zero register.
    fn r(&mut self, n: u32, ty: Type) -> Value {
        if n == 31 {
            return self.k(ty, 0);
        }
        self.rsp(n, ty)
    }

    /// Register `n` as `ty`; 31 is the stack pointer.
    fn rsp(&mut self, n: u32, ty: Type) -> Value {
        let v = self.b.use_var(self.x[n as usize]);
        if ty == I64 {
            v
        } else {
            self.b.ins().ireduce(ty, v)
        }
    }

    fn widen(&mut self, v: Value) -> Value {
        match self.b.func.dfg.value_type(v) {
            I64 => v,
            _ => self.b.ins().uextend(I64, v),
        }
    }

    /// Writes register `n`; writes to 31 are discarded.
    fn w(&mut self, n: u32, v: Value) {
        if n != 31 {
            self.wsp(n, v);
        }
    }

    /// Writes register `n`; 31 is the stack pointer.
    fn wsp(&mut self, n: u32, v: Value) {
        let v = self.widen(v);
        self.b.def_var(self.x[n as usize], v);
    }

    fn set_flags(&mut self, n: Value, z: Value, c: Value, v: Value) {
        for (f, val) in [(N, n), (Z, z), (C, c), (V, v)] {
            self.b.def_var(self.nzcv[f], val);
        }
        let mat = self.b.ins().iconst(I8, Kind::Mat.tag());
        self.b.def_var(self.fkind, mat);
        self.kind = Some(Kind::Mat);
    }

    /// Records a flag-setting operation without computing NZCV.
    fn set_lazy(&mut self, kind: Kind, a: Value, b: Value) {
        let a = self.widen(a);
        let b = self.widen(b);
        self.b.def_var(self.fa, a);
        self.b.def_var(self.fb, b);
        let tag = self.b.ins().iconst(I8, kind.tag());
        self.b.def_var(self.fkind, tag);
        self.kind = Some(kind);
    }

    fn set_nz(&mut self, res: Value) {
        let wide = self.b.func.dfg.value_type(res) == I64;
        self.set_lazy(Kind::Logic(wide), res, res);
    }

    /// The recorded operands at their width.
    fn operands(&mut self, wide: bool) -> (Value, Value) {
        let a = self.b.use_var(self.fa);
        let b = self.b.use_var(self.fb);
        if wide {
            (a, b)
        } else {
            (self.b.ins().ireduce(I32, a), self.b.ins().ireduce(I32, b))
        }
    }

    /// NZCV of a `kind` operation on `a` and `b`.
    fn compute(&mut self, kind: Kind, a: Value, b: Value) -> [Value; 4] {
        let zero = self.b.ins().iconst(I8, 0);
        let (res, c, v) = match kind {
            Kind::Sub(_) => {
                let r = self.b.ins().isub(a, b);
                let c = self.b.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, a, b);
                let x = self.b.ins().bxor(a, b);
                let y = self.b.ins().bxor(a, r);
                let both = self.b.ins().band(x, y);
                (
                    r,
                    c,
                    self.b.ins().icmp_imm_s(IntCC::SignedLessThan, both, 0),
                )
            }
            Kind::Add(_) => {
                let r = self.b.ins().iadd(a, b);
                let c = self.b.ins().icmp(IntCC::UnsignedLessThan, r, a);
                let x = self.b.ins().bxor(a, r);
                let y = self.b.ins().bxor(b, r);
                let both = self.b.ins().band(x, y);
                (
                    r,
                    c,
                    self.b.ins().icmp_imm_s(IntCC::SignedLessThan, both, 0),
                )
            }
            _ => (a, zero, zero),
        };
        let n = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, res, 0);
        let z = self.b.ins().icmp_imm_s(IntCC::Equal, res, 0);
        [n, z, c, v]
    }

    fn compute_recorded(&mut self, kind: Kind) -> [Value; 4] {
        if kind == Kind::Mat {
            return std::array::from_fn(|f| self.b.use_var(self.nzcv[f]));
        }
        let wide = matches!(kind, Kind::Sub(true) | Kind::Add(true) | Kind::Logic(true));
        let (a, b) = self.operands(wide);
        self.compute(kind, a, b)
    }

    /// NZCV as values, computed from the recorded operation if need be.
    fn materialized(&mut self) -> [Value; 4] {
        if let Some(kind) = self.kind {
            return self.compute_recorded(kind);
        }
        let join = self.b.create_block();
        for _ in 0..4 {
            self.b.append_block_param(join, I8);
        }
        let tag = self.b.use_var(self.fkind);
        let mut switch = Switch::new();
        let mut arms = Vec::new();
        for kind in Kind::ALL {
            let arm = self.b.create_block();
            switch.set_entry(kind.tag() as u128, arm);
            arms.push((kind, arm));
        }
        let mat = arms[0].1;
        switch.emit(self.b, tag, mat);
        for (kind, arm) in arms {
            self.b.switch_to_block(arm);
            let flags = self.compute_recorded(kind);
            let args: Vec<_> = flags.iter().map(|&v| v.into()).collect();
            self.b.ins().jump(join, &args);
        }
        self.b.switch_to_block(join);
        let p = self.b.block_params(join);
        [p[0], p[1], p[2], p[3]]
    }

    fn not8(&mut self, v: Value) -> Value {
        self.b.ins().bxor_imm_u(v, 1)
    }

    fn cond(&mut self, c: u32) -> Value {
        // A condition on the compare that set the flags is one host compare.
        if let Some(Kind::Sub(wide)) = self.kind {
            let cc = match c {
                0 => Some(IntCC::Equal),
                1 => Some(IntCC::NotEqual),
                2 => Some(IntCC::UnsignedGreaterThanOrEqual),
                3 => Some(IntCC::UnsignedLessThan),
                8 => Some(IntCC::UnsignedGreaterThan),
                9 => Some(IntCC::UnsignedLessThanOrEqual),
                10 => Some(IntCC::SignedGreaterThanOrEqual),
                11 => Some(IntCC::SignedLessThan),
                12 => Some(IntCC::SignedGreaterThan),
                13 => Some(IntCC::SignedLessThanOrEqual),
                _ => None,
            };
            if let Some(cc) = cc {
                let (a, b) = self.operands(wide);
                return self.b.ins().icmp(cc, a, b);
            }
        }
        if let Some(Kind::Logic(wide)) = self.kind {
            let cc = match c {
                0 => Some(IntCC::Equal),
                1 => Some(IntCC::NotEqual),
                4 | 11 => Some(IntCC::SignedLessThan),
                5 | 10 => Some(IntCC::SignedGreaterThanOrEqual),
                12 => Some(IntCC::SignedGreaterThan),
                13 => Some(IntCC::SignedLessThanOrEqual),
                _ => None,
            };
            if let Some(cc) = cc {
                let (r, _) = self.operands(wide);
                return self.b.ins().icmp_imm_s(cc, r, 0);
            }
        }
        let [n, z, cf, v] = self.materialized();
        let base = match c >> 1 {
            0 => z,
            1 => cf,
            2 => n,
            3 => v,
            4 => {
                let nz = self.not8(z);
                self.b.ins().band(cf, nz)
            }
            5 => self.b.ins().icmp(IntCC::Equal, n, v),
            6 => {
                let ge = self.b.ins().icmp(IntCC::Equal, n, v);
                let nz = self.not8(z);
                self.b.ins().band(ge, nz)
            }
            _ => return self.b.ins().iconst(I8, 1),
        };
        if c & 1 != 0 { self.not8(base) } else { base }
    }

    /// x + y + carry with the guest's NZCV.
    fn add_with_carry(&mut self, x: Value, y: Value, carry: Value, set: bool) -> Value {
        let ty = self.b.func.dfg.value_type(x);
        let c = self.b.ins().uextend(ty, carry);
        let r1 = self.b.ins().iadd(x, y);
        let res = self.b.ins().iadd(r1, c);
        if set {
            let c1 = self.b.ins().icmp(IntCC::UnsignedLessThan, r1, x);
            let c2 = self.b.ins().icmp(IntCC::UnsignedLessThan, res, r1);
            let cf = self.b.ins().bor(c1, c2);
            let a = self.b.ins().bxor(x, res);
            let bb = self.b.ins().bxor(y, res);
            let both = self.b.ins().band(a, bb);
            let vf = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, both, 0);
            let nf = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, res, 0);
            let zf = self.b.ins().icmp_imm_s(IntCC::Equal, res, 0);
            self.set_flags(nf, zf, cf, vf);
        }
        res
    }

    fn add_sub(&mut self, x: Value, y: Value, sub: bool, set: bool) -> Value {
        let res = if sub {
            self.b.ins().isub(x, y)
        } else {
            self.b.ins().iadd(x, y)
        };
        if set {
            let wide = self.b.func.dfg.value_type(x) == I64;
            self.set_lazy(
                if sub {
                    Kind::Sub(wide)
                } else {
                    Kind::Add(wide)
                },
                x,
                y,
            );
        }
        res
    }

    fn shift(&mut self, v: Value, ty: u32, amount: u32) -> Value {
        if amount == 0 {
            return v;
        }
        let a = amount as i64;
        match ty {
            0 => self.b.ins().ishl_imm_u(v, a),
            1 => self.b.ins().ushr_imm_u(v, a),
            2 => self.b.ins().sshr_imm_u(v, a),
            _ => self.b.ins().rotr_imm_u(v, a),
        }
    }

    /// The extended-register operand: Rm extended by `option`, shifted left.
    fn extend(&mut self, rm: u32, option: u32, shift: u32, ty: Type) -> Value {
        let v = self.r(rm, I64);
        let from = [I8, I16, I32, I64][(option & 3) as usize];
        let ext = if from == I64 {
            v
        } else {
            let narrow = self.b.ins().ireduce(from, v);
            if option & 4 != 0 {
                self.b.ins().sextend(I64, narrow)
            } else {
                self.b.ins().uextend(I64, narrow)
            }
        };
        let shifted = if shift != 0 {
            self.b.ins().ishl_imm_u(ext, shift as i64)
        } else {
            ext
        };
        if ty == I64 {
            shifted
        } else {
            self.b.ins().ireduce(ty, shifted)
        }
    }

    fn address(&mut self, v: Value) -> Value {
        self.b.ins().band_imm_u(v, TBI_MASK)
    }

    // ---- instructions ----

    fn insn(&mut self, insn: u32) {
        match bits(insn, 28, 25) {
            0b1000 | 0b1001 => self.dp_imm(insn),
            0b1010 | 0b1011 => self.branch_sys(insn),
            0b0101 | 0b1101 => self.dp_reg(insn),
            0b0100 | 0b0110 | 0b1100 | 0b1110 => self.ldst(insn),
            0b0111 | 0b1111 => self.fp_simd(insn),
            _ => self.interpret(insn),
        }
    }

    /// Runs one instruction in the interpreter, with state flushed around it.
    fn interpret(&mut self, insn: u32) {
        self.interpreted += 1;
        if crate::emit::is_terminator(insn) {
            self.leave_to(self.pc);
            return;
        }
        self.call_interp(insn);
    }

    /// The interpreter runs `insn` on flushed state, then the region goes
    /// on at the next instruction. All sites share one block, so the state
    /// flush exists once per region.
    fn call_interp(&mut self, insn: u32) {
        self.widen_shadows();
        let word = self.b.ins().iconst(I64, insn as i64);
        let pc = self.b.ins().iconst(I64, self.pc as i64);
        self.b.def_var(self.interp[0], word);
        self.b.def_var(self.interp[1], pc);
        self.interp_next.insert(self.pc + 4);
        let blk = match self.interp_block {
            Some(blk) => blk,
            None => {
                let blk = self.cold_block();
                *self.interp_block.insert(blk)
            }
        };
        self.b.ins().jump(blk, &[]);
    }

    /// A BL to a function the region does not inline: the shared call-out
    /// block runs it and comes back to the return address.
    fn call_out(&mut self, target: u64) {
        let t = self.b.ins().iconst(I64, target as i64);
        self.call_out_to(t);
    }

    fn call_out_to(&mut self, t: Value) {
        self.widen_shadows();
        let l = self.b.ins().iconst(I64, (self.pc + 4) as i64);
        self.b.def_var(self.call[0], t);
        self.b.def_var(self.call[1], l);
        self.call_links.insert(self.pc + 4);
        let blk = *self.call_block.get_or_insert_with(|| self.b.create_block());
        self.b.ins().jump(blk, &[]);
    }

    fn finish_call(&mut self) {
        let Some(blk) = self.call_block else { return };
        self.b.switch_to_block(blk);
        self.kind = None;
        self.vlow = [None; 32];
        self.store_state();
        let ptr = self.b.func.dfg.value_type(self.cpu);
        let mut sig = Signature::new(CallConv::SystemV);
        sig.params.push(AbiParam::new(ptr));
        sig.params.push(AbiParam::new(I64));
        sig.params.push(AbiParam::new(I64));
        sig.returns.push(AbiParam::new(I64));
        let sig = self.b.import_signature(sig);
        let tramp = if crate::emit::register_budget() {
            crate::maclator_tier2_call_register as usize
        } else {
            crate::maclator_tier2_call_memory as usize
        };
        let tramp = self.b.ins().iconst(ptr, tramp as i64);
        let target = self.b.use_var(self.call[0]);
        let link = self.b.use_var(self.call[1]);
        let call = self
            .b
            .ins()
            .call_indirect(sig, tramp, &[self.cpu, target, link]);
        let failed = self.b.inst_results(call)[0];
        let stop = self.cold_block();
        let back = self.b.create_block();
        self.b.ins().brif(failed, stop, &[], back, &[]);
        self.b.switch_to_block(stop);
        self.leave(target, EXIT_CONTINUE, 0);
        self.b.switch_to_block(back);
        self.load_state();
        if let Some(counted) = self.counted {
            let called_out = self.b.ins().iconst(I64, i64::MIN);
            self.b.def_var(counted, called_out);
        }
        let lo = *self.call_links.iter().next().unwrap();
        let mut switch = Switch::new();
        let mut arms = Vec::new();
        for &l in &self.call_links.clone() {
            let arm = self.b.create_block();
            switch.set_entry(((l - lo) / 4) as u128, arm);
            arms.push((l, arm));
        }
        let rel = self.b.ins().iadd_imm_s(link, -(lo as i64));
        let index = self.b.ins().rotr_imm_u(rel, 2);
        let unknown = self.cold_block();
        switch.emit(self.b, index, unknown);
        for (l, arm) in arms {
            self.b.switch_to_block(arm);
            self.goto_charging(l, 0);
        }
        self.b.switch_to_block(unknown);
        self.leave(link, EXIT_CONTINUE, 0);
    }

    fn finish_interp(&mut self) {
        let Some(blk) = self.interp_block else { return };
        self.b.switch_to_block(blk);
        self.kind = None;
        self.store_state();
        let ptr = self.b.func.dfg.value_type(self.cpu);
        let mut sig = Signature::new(CallConv::SystemV);
        sig.params.push(AbiParam::new(ptr));
        sig.params.push(AbiParam::new(I32));
        sig.params.push(AbiParam::new(I64));
        sig.returns.push(AbiParam::new(I64));
        let sig = self.b.import_signature(sig);
        let helper = self
            .b
            .ins()
            .load(ptr, mem(), self.cpu, off::helper(HELPER_INTERP) as i32);
        let word = self.b.use_var(self.interp[0]);
        let word = self.b.ins().ireduce(I32, word);
        let pc = self.b.use_var(self.interp[1]);
        let call = self
            .b
            .ins()
            .call_indirect(sig, helper, &[self.cpu, word, pc]);
        let pending = self.b.inst_results(call)[0];
        let stop = self.cold_block();
        let go = self.b.create_block();
        self.b.ins().brif(pending, stop, &[], go, &[]);
        self.b.switch_to_block(stop);
        self.b.ins().return_(&[]);
        self.b.switch_to_block(go);
        self.load_state();
        let next = self.b.ins().iadd_imm_s(pc, 4);
        let mut switch = Switch::new();
        let mut arms = Vec::new();
        for &t in &self.interp_next.clone() {
            let arm = self.b.create_block();
            switch.set_entry(t as u128, arm);
            arms.push((t, arm));
        }
        let unknown = self.b.create_block();
        switch.emit(self.b, next, unknown);
        for (t, arm) in arms {
            self.b.switch_to_block(arm);
            self.kind = Some(Kind::Mat);
            self.pc = t - 4;
            self.goto(t);
        }
        self.b.switch_to_block(unknown);
        self.b
            .ins()
            .trap(cranelift_codegen::ir::TrapCode::unwrap_user(1));
    }

    fn dp_imm(&mut self, insn: u32) {
        let sf = bit(insn, 31) != 0;
        let ty = if sf { I64 } else { I32 };
        let rd = bits(insn, 4, 0);
        let rn = bits(insn, 9, 5);
        match bits(insn, 25, 23) {
            0b000 | 0b001 => {
                let imm = sext(((bits(insn, 23, 5) << 2) | bits(insn, 30, 29)) as u64, 21);
                let v = if bit(insn, 31) != 0 {
                    ((self.pc & !0xFFF) as i64).wrapping_add(imm << 12)
                } else {
                    (self.pc as i64).wrapping_add(imm)
                };
                let v = self.b.ins().iconst(I64, v);
                self.w(rd, v);
            }
            0b010 => {
                let imm = (bits(insn, 21, 10) as i64) << (12 * bit(insn, 22));
                let sub = bit(insn, 30) != 0;
                let set = bit(insn, 29) != 0;
                let a = self.rsp(rn, ty);
                let y = self.k(ty, imm);
                let res = self.add_sub(a, y, sub, set);
                if set {
                    self.w(rd, res)
                } else {
                    self.wsp(rd, res)
                }
            }
            0b100 => {
                let datasize = if sf { 64 } else { 32 };
                let Some((wmask, _)) = maclator_core::interp::decode_bit_masks(
                    bit(insn, 22),
                    bits(insn, 15, 10),
                    bits(insn, 21, 16),
                    true,
                    datasize,
                ) else {
                    return self.interpret(insn);
                };
                let a = self.r(rn, ty);
                let m = self.k(ty, wmask as i64);
                let opc = bits(insn, 30, 29);
                let res = match opc {
                    0 | 3 => self.b.ins().band(a, m),
                    1 => self.b.ins().bor(a, m),
                    _ => self.b.ins().bxor(a, m),
                };
                if opc == 3 {
                    self.set_nz(res);
                    self.w(rd, res);
                } else {
                    self.wsp(rd, res);
                }
            }
            0b101 => {
                let hw = bits(insn, 22, 21);
                if !sf && hw > 1 {
                    return self.interpret(insn);
                }
                let imm = (bits(insn, 20, 5) as u64) << (hw * 16);
                let res = match bits(insn, 30, 29) {
                    0 => self.k(ty, !imm as i64),
                    2 => self.k(ty, imm as i64),
                    3 => {
                        let old = self.r(rd, ty);
                        let kept = self
                            .b
                            .ins()
                            .band_imm_u(old, !((0xFFFFu64) << (hw * 16)) as i64);
                        self.b.ins().bor_imm_u(kept, imm as i64)
                    }
                    _ => return self.interpret(insn),
                };
                self.w(rd, res);
            }
            0b110 => return self.bitfield(insn, sf, ty, rd, rn),
            0b111 => {
                if bit(insn, 21) != 0 || bits(insn, 30, 29) != 0 || bit(insn, 22) != bit(insn, 31) {
                    return self.interpret(insn);
                }
                let lsb = bits(insn, 15, 10);
                if !sf && lsb >= 32 {
                    return self.interpret(insn);
                }
                let hi = self.r(rn, ty);
                let lo = self.r(bits(insn, 20, 16), ty);
                let res = if lsb == 0 {
                    lo
                } else {
                    let size = if sf { 64 } else { 32 };
                    let a = self.b.ins().ushr_imm_u(lo, lsb as i64);
                    let c = self.b.ins().ishl_imm_u(hi, (size - lsb) as i64);
                    self.b.ins().bor(a, c)
                };
                self.w(rd, res);
            }
            _ => return self.interpret(insn),
        }
        self.fallthrough();
    }

    fn bitfield(&mut self, insn: u32, sf: bool, ty: Type, rd: u32, rn: u32) {
        let size = if sf { 64 } else { 32 };
        let opc = bits(insn, 30, 29);
        let immr = bits(insn, 21, 16);
        let imms = bits(insn, 15, 10);
        if opc == 3 || bit(insn, 22) != bit(insn, 31) || immr >= size || imms >= size {
            return self.interpret(insn);
        }
        let Some((wmask, tmask)) =
            maclator_core::interp::decode_bit_masks(bit(insn, 22), imms, immr, false, size)
        else {
            return self.interpret(insn);
        };
        let src = self.r(rn, ty);
        if opc != 1 {
            let res = self.extract(src, opc == 0, size, immr, imms, ty);
            self.w(rd, res);
            return self.fallthrough();
        }
        let rot = if immr == 0 {
            src
        } else {
            self.b.ins().rotr_imm_u(src, immr as i64)
        };
        let bot = self.b.ins().band_imm_u(rot, wmask as i64);
        let res = match opc {
            0 => {
                let up = self.b.ins().ishl_imm_u(src, (size - 1 - imms) as i64);
                let top = self.b.ins().sshr_imm_u(up, (size - 1) as i64);
                let t = self.b.ins().band_imm_u(top, !tmask as i64);
                let bt = self.b.ins().band_imm_u(bot, tmask as i64);
                self.b.ins().bor(t, bt)
            }
            1 => {
                let dst = self.r(rd, ty);
                let keep = self.b.ins().band_imm_u(dst, !wmask as i64);
                let merged = self.b.ins().bor(keep, bot);
                let t = self.b.ins().band_imm_u(dst, !tmask as i64);
                let bt = self.b.ins().band_imm_u(merged, tmask as i64);
                self.b.ins().bor(t, bt)
            }
            _ => self.b.ins().band_imm_u(bot, tmask as i64),
        };
        self.w(rd, res);
        self.fallthrough();
    }

    /// SBFM/UBFM as their aliases do it: an extend, a shift, or a field
    /// extract or insert-in-zero as a mask and two shifts.
    fn extract(
        &mut self,
        src: Value,
        signed: bool,
        size: u32,
        immr: u32,
        imms: u32,
        ty: Type,
    ) -> Value {
        let mask = |len: u32| {
            if len >= 64 {
                -1i64
            } else {
                ((1u64 << len) - 1) as i64
            }
        };
        if immr == 0 && matches!(imms, 7 | 15 | 31) && imms + 1 < size {
            let narrow = [I8, I16, I32][(imms / 8).min(2) as usize];
            let narrow = if imms == 31 { I32 } else { narrow };
            let v = self.b.ins().ireduce(narrow, src);
            return if signed {
                self.b.ins().sextend(ty, v)
            } else {
                self.b.ins().uextend(ty, v)
            };
        }
        if imms >= immr {
            // xBFX, LSR, ASR: bits imms..immr to the bottom.
            let len = imms - immr + 1;
            if signed {
                let up = size - 1 - imms;
                let v = if up == 0 {
                    src
                } else {
                    self.b.ins().ishl_imm_u(src, up as i64)
                };
                return self.b.ins().sshr_imm_u(v, (size - len) as i64);
            }
            let v = if immr == 0 {
                src
            } else {
                self.b.ins().ushr_imm_u(src, immr as i64)
            };
            return if len == size {
                v
            } else {
                self.b.ins().band_imm_u(v, mask(len))
            };
        }
        // xBFIZ, LSL: the low imms+1 bits moved up to size-immr.
        let len = imms + 1;
        let v = if signed {
            let v = self.b.ins().ishl_imm_u(src, (size - len) as i64);
            self.b.ins().sshr_imm_u(v, (size - len) as i64)
        } else {
            self.b.ins().band_imm_u(src, mask(len))
        };
        self.b.ins().ishl_imm_u(v, (size - immr) as i64)
    }

    fn branch_sys(&mut self, insn: u32) {
        match flow(self.pc, insn) {
            Flow::Jump(t) => return self.goto(t),
            Flow::Branch(t) => {
                let cond = if insn & 0xFF00_0010 == 0x5400_0000 {
                    self.cond(bits(insn, 3, 0))
                } else if insn & 0x7E00_0000 == 0x3400_0000 {
                    let ty = if bit(insn, 31) != 0 { I64 } else { I32 };
                    let v = self.r(bits(insn, 4, 0), ty);
                    let cc = if bit(insn, 24) != 0 {
                        IntCC::NotEqual
                    } else {
                        IntCC::Equal
                    };
                    self.b.ins().icmp_imm_s(cc, v, 0)
                } else {
                    let b = (bit(insn, 31) << 5) | bits(insn, 23, 19);
                    let v = self.r(bits(insn, 4, 0), I64);
                    let t = self.b.ins().band_imm_u(v, 1i64 << b);
                    let cc = if bit(insn, 24) != 0 {
                        IntCC::NotEqual
                    } else {
                        IntCC::Equal
                    };
                    self.b.ins().icmp_imm_s(cc, t, 0)
                };
                return self.branch(cond, t);
            }
            Flow::Indirect if !self.region.indirect.is_empty() => {
                let target = self.r(bits(insn, 9, 5), I64);
                return self.dispatch(target);
            }
            _ => {}
        }
        // BL: link and leave for the callee.
        if insn & 0xFC00_0000 == 0x9400_0000 {
            let target = self
                .pc
                .wrapping_add((sext((insn & 0x03FF_FFFF) as u64, 26) << 2) as u64);
            let link = self.b.ins().iconst(I64, (self.pc + 4) as i64);
            self.w(30, link);
            if self.blocks.contains_key(&target) {
                return self.goto_call(target);
            }
            return self.call_out(target);
        }
        // An inlined callee's RET continues at the call site's link.
        if let Some(links) = self.region.returns.get(&self.pc).cloned() {
            let target = self.r(bits(insn, 9, 5), I64);
            for link in links {
                let hit = self.b.ins().icmp_imm_u(IntCC::Equal, target, link as i64);
                let back = self.b.create_block();
                let next = self.b.create_block();
                self.b.ins().brif(hit, back, &[], next, &[]);
                self.b.switch_to_block(back);
                self.goto_call(link);
                self.b.switch_to_block(next);
            }
            return self.leave(target, EXIT_CONTINUE, 0);
        }
        // BR, BLR, RET (no pointer authentication).
        // BLR: the target it was seen calling runs inlined, any other is called.
        if insn & 0xFFFF_FC1F == 0xD63F_0000 {
            let target = self.r(bits(insn, 9, 5), I64);
            let link = self.b.ins().iconst(I64, (self.pc + 4) as i64);
            self.w(30, link);
            if let Some(&t) = self.region.guesses.get(&self.pc) {
                let hit = self.b.ins().icmp_imm_u(IntCC::Equal, target, t as i64);
                let inline = self.b.create_block();
                let other = self.b.create_block();
                self.b.ins().brif(hit, inline, &[], other, &[]);
                self.b.switch_to_block(inline);
                self.goto_call(t);
                self.b.switch_to_block(other);
            }
            return self.call_out_to(target);
        }
        if insn & 0xFF9F_FC1F == 0xD61F_0000 || insn & 0xFFFF_FC1F == 0xD65F_0000 {
            let target = self.r(bits(insn, 9, 5), I64);
            if bits(insn, 24, 21) == 1 {
                let link = self.b.ins().iconst(I64, (self.pc + 4) as i64);
                self.w(30, link);
            }
            return self.leave(target, EXIT_CONTINUE, 0);
        }
        // SVC
        if insn & 0xFFE0_001F == 0xD400_0001 {
            let next = self.b.ins().iconst(I64, (self.pc + 4) as i64);
            return self.leave(next, EXIT_SVC, bits(insn, 20, 5) as u64);
        }
        // Hints (NOP, YIELD, ...) and barriers.
        if insn & 0xFFFF_F01F == 0xD503_201F {
            return self.fallthrough();
        }
        if insn & 0xFFFF_F01F == 0xD503_301F {
            let crm = bits(insn, 11, 8);
            if matches!(bits(insn, 7, 5), 4 | 5) && (crm & 3 == 3 || crm & 3 == 0) {
                self.b.ins().fence();
            }
            return self.fallthrough();
        }
        // MRS TPIDR_EL0 / TPIDRRO_EL0
        let tls = match insn & 0xFFFF_FFE0 {
            0xD53B_D040 => Some(off::TPIDR),
            0xD53B_D060 => Some(off::TPIDRRO),
            _ => None,
        };
        if let Some(at) = tls {
            let v = self.b.ins().load(I64, mem(), self.cpu, at as i32);
            self.w(insn & 31, v);
            return self.fallthrough();
        }
        self.interpret(insn)
    }

    fn dp_reg(&mut self, insn: u32) {
        let sf = bit(insn, 31) != 0;
        let ty = if sf { I64 } else { I32 };
        let rd = bits(insn, 4, 0);
        let rn = bits(insn, 9, 5);
        let rm = bits(insn, 20, 16);
        let op1 = bit(insn, 28);
        let op2 = bits(insn, 24, 21);
        if op1 == 0 && op2 & 0b1000 == 0 {
            // Logical (shifted register).
            let imm6 = bits(insn, 15, 10);
            if !sf && imm6 >= 32 {
                return self.interpret(insn);
            }
            let a = self.r(rn, ty);
            let m = self.r(rm, ty);
            let mut m = self.shift(m, bits(insn, 23, 22), imm6);
            if bit(insn, 21) != 0 {
                m = self.b.ins().bnot(m);
            }
            let opc = bits(insn, 30, 29);
            let res = match opc {
                0 | 3 => self.b.ins().band(a, m),
                1 => self.b.ins().bor(a, m),
                _ => self.b.ins().bxor(a, m),
            };
            if opc == 3 {
                self.set_nz(res);
            }
            self.w(rd, res);
            return self.fallthrough();
        }
        if op1 == 0 && op2 & 0b1001 == 0b1000 {
            // Add/subtract (shifted register).
            let imm6 = bits(insn, 15, 10);
            let shift = bits(insn, 23, 22);
            if shift == 3 || (!sf && imm6 >= 32) {
                return self.interpret(insn);
            }
            let a = self.r(rn, ty);
            let m = self.r(rm, ty);
            let m = self.shift(m, shift, imm6);
            let res = self.add_sub(a, m, bit(insn, 30) != 0, bit(insn, 29) != 0);
            self.w(rd, res);
            return self.fallthrough();
        }
        if op1 == 0 && op2 & 0b1001 == 0b1001 {
            // Add/subtract (extended register).
            let shift = bits(insn, 12, 10);
            if bits(insn, 23, 22) != 0 || shift > 4 {
                return self.interpret(insn);
            }
            let set = bit(insn, 29) != 0;
            let a = self.rsp(rn, ty);
            let m = self.extend(rm, bits(insn, 15, 13), shift, ty);
            let res = self.add_sub(a, m, bit(insn, 30) != 0, set);
            if set {
                self.w(rd, res)
            } else {
                self.wsp(rd, res)
            }
            return self.fallthrough();
        }
        if op1 == 0 {
            return self.interpret(insn);
        }
        match op2 {
            0b0000 if bits(insn, 15, 10) == 0 => {
                // ADC/ADCS/SBC/SBCS
                let a = self.r(rn, ty);
                let mut m = self.r(rm, ty);
                if bit(insn, 30) != 0 {
                    m = self.b.ins().bnot(m);
                }
                let c = self.materialized()[C];
                let res = self.add_with_carry(a, m, c, bit(insn, 29) != 0);
                self.w(rd, res);
            }
            0b0010 if bit(insn, 29) == 1 && bit(insn, 10) == 0 && bit(insn, 4) == 0 => {
                // CCMN/CCMP (register or immediate)
                let a = self.r(rn, ty);
                let m = if bit(insn, 11) != 0 {
                    self.k(ty, rm as i64)
                } else {
                    self.r(rm, ty)
                };
                let holds = self.cond(bits(insn, 15, 12));
                let wide = ty == I64;
                let kind = if bit(insn, 30) != 0 {
                    Kind::Sub(wide)
                } else {
                    Kind::Add(wide)
                };
                let computed = self.compute(kind, a, m);
                let nzcv = bits(insn, 3, 0);
                let picked: [Value; 4] = std::array::from_fn(|f| {
                    let imm = self.b.ins().iconst(I8, ((nzcv >> (3 - f)) & 1) as i64);
                    self.b.ins().select(holds, computed[f], imm)
                });
                self.set_flags(picked[N], picked[Z], picked[C], picked[V]);
            }
            0b0100 if bits(insn, 11, 11) == 0 && bit(insn, 29) == 0 => {
                // CSEL/CSINC/CSINV/CSNEG
                let holds = self.cond(bits(insn, 15, 12));
                let a = self.r(rn, ty);
                let m = self.r(rm, ty);
                let other = match (bit(insn, 30), bit(insn, 10)) {
                    (0, 0) => m,
                    (0, _) => self.b.ins().iadd_imm_s(m, 1),
                    (_, 0) => self.b.ins().bnot(m),
                    _ => self.b.ins().ineg(m),
                };
                let res = self.b.ins().select(holds, a, other);
                self.w(rd, res);
            }
            0b0110 if bit(insn, 30) == 0 && bit(insn, 29) == 0 => {
                // Two-source: UDIV/SDIV/LSLV/LSRV/ASRV/RORV
                let a = self.r(rn, ty);
                let m = self.r(rm, ty);
                let res = match bits(insn, 15, 10) {
                    0b000010 => {
                        let zero = self.b.ins().icmp_imm_s(IntCC::Equal, m, 0);
                        let one = self.k(ty, 1);
                        let safe = self.b.ins().select(zero, one, m);
                        let q = self.b.ins().udiv(a, safe);
                        let z = self.k(ty, 0);
                        self.b.ins().select(zero, z, q)
                    }
                    0b000011 => {
                        let zero = self.b.ins().icmp_imm_s(IntCC::Equal, m, 0);
                        let minus = self.b.ins().icmp_imm_s(IntCC::Equal, m, -1);
                        let odd = self.b.ins().bor(zero, minus);
                        let one = self.k(ty, 1);
                        let safe = self.b.ins().select(odd, one, m);
                        let q = self.b.ins().sdiv(a, safe);
                        let neg = self.b.ins().ineg(a);
                        let q = self.b.ins().select(minus, neg, q);
                        let z = self.k(ty, 0);
                        self.b.ins().select(zero, z, q)
                    }
                    0b001000 => self.b.ins().ishl(a, m),
                    0b001001 => self.b.ins().ushr(a, m),
                    0b001010 => self.b.ins().sshr(a, m),
                    0b001011 => self.b.ins().rotr(a, m),
                    _ => return self.interpret(insn),
                };
                self.w(rd, res);
            }
            0b0110 if bit(insn, 30) == 1 && bit(insn, 29) == 0 && rm == 0 => {
                // One-source: RBIT/REV16/REV32/REV/CLZ/CLS
                let a = self.r(rn, ty);
                let res = match (bits(insn, 15, 10), sf) {
                    (0, _) => self.b.ins().bitrev(a),
                    (1, _) => {
                        let m = if sf {
                            0x00FF_00FF_00FF_00FFu64 as i64
                        } else {
                            0x00FF_00FF
                        };
                        let hi = self.b.ins().ushr_imm_u(a, 8);
                        let hi = self.b.ins().band_imm_u(hi, m);
                        let lo = self.b.ins().band_imm_u(a, m);
                        let lo = self.b.ins().ishl_imm_u(lo, 8);
                        self.b.ins().bor(hi, lo)
                    }
                    (2, false) | (3, true) => self.b.ins().bswap(a),
                    (2, true) => {
                        let s = self.b.ins().bswap(a);
                        self.b.ins().rotr_imm_u(s, 32)
                    }
                    (4, _) => self.b.ins().clz(a),
                    (5, _) => self.b.ins().cls(a),
                    _ => return self.interpret(insn),
                };
                self.w(rd, res);
            }
            0b1000..=0b1111 => {
                // Three-source: MADD/MSUB/SMADDL/SMSUBL/UMADDL/UMSUBL/SMULH/UMULH
                let ra = bits(insn, 14, 10);
                let o0 = bit(insn, 15);
                let op31 = bits(insn, 23, 21);
                if bits(insn, 30, 29) != 0 {
                    return self.interpret(insn);
                }
                let res = match (op31, sf) {
                    (0, _) => {
                        let a = self.r(rn, ty);
                        let m = self.r(rm, ty);
                        let p = self.b.ins().imul(a, m);
                        let acc = self.r(ra, ty);
                        if o0 == 0 {
                            self.b.ins().iadd(acc, p)
                        } else {
                            self.b.ins().isub(acc, p)
                        }
                    }
                    (1 | 5, true) => {
                        let a = self.r(rn, I32);
                        let m = self.r(rm, I32);
                        let (a, m) = if op31 == 1 {
                            (self.b.ins().sextend(I64, a), self.b.ins().sextend(I64, m))
                        } else {
                            (self.b.ins().uextend(I64, a), self.b.ins().uextend(I64, m))
                        };
                        let p = self.b.ins().imul(a, m);
                        let acc = self.r(ra, I64);
                        if o0 == 0 {
                            self.b.ins().iadd(acc, p)
                        } else {
                            self.b.ins().isub(acc, p)
                        }
                    }
                    (2, true) if o0 == 0 => {
                        let a = self.r(rn, I64);
                        let m = self.r(rm, I64);
                        self.b.ins().smulhi(a, m)
                    }
                    (6, true) if o0 == 0 => {
                        let a = self.r(rn, I64);
                        let m = self.r(rm, I64);
                        self.b.ins().umulhi(a, m)
                    }
                    _ => return self.interpret(insn),
                };
                self.w(rd, res);
            }
            _ => return self.interpret(insn),
        }
        self.fallthrough();
    }

    fn load(&mut self, size: u32, signed_to: Option<Type>, addr: Value) -> Value {
        let ty = [I8, I16, I32, I64][size as usize];
        let v = self.b.ins().load(ty, MemFlagsData::new(), addr, 0);
        match signed_to {
            Some(to) if ty != to => self.b.ins().sextend(to, v),
            _ => v,
        }
    }

    fn store(&mut self, size: u32, rt: u32, addr: Value) {
        let ty = [I8, I16, I32, I64][size as usize];
        let v = self.r(rt, ty);
        self.b.ins().store(MemFlagsData::new(), v, addr, 0);
    }

    /// One general-register load or store of `size` with `opc`'s meaning.
    /// `addr` is already masked by `address`.
    fn access(&mut self, size: u32, opc: u32, rt: u32, addr: Value) -> bool {
        match (size, opc) {
            (_, 0) => self.store(size, rt, addr),
            (_, 1) => {
                let v = self.load(size, None, addr);
                self.w(rt, v);
            }
            (0..=2, 2) => {
                let v = self.load(size, Some(I64), addr);
                self.w(rt, v);
            }
            (0..=1, 3) => {
                let v = self.load(size, Some(I32), addr);
                self.w(rt, v);
            }
            _ => return false,
        }
        true
    }

    /// One load or store of a general or vector register; `size` and `opc`
    /// as the single-register encodings give them.
    /// `addr` is already masked by `address`.
    fn transfer(&mut self, vector: bool, size: u32, opc: u32, rt: u32, addr: Value) -> bool {
        if !vector {
            return self.access(size, opc, rt, addr);
        }
        let bytes = match (opc & 2, size) {
            (0, _) => 1u32 << size,
            (_, 0) => 16,
            _ => return false,
        };
        if opc & 1 != 0 {
            let v = if bytes == 16 {
                self.b.ins().load(I8X16, guest(), addr, 0)
            } else {
                let ty = [I8, I16, I32, I64][bytes.trailing_zeros() as usize];
                let v = self.b.ins().load(ty, guest(), addr, 0);
                let v = self.widen(v);
                self.lane0(I64X2, v)
            };
            self.wv(rt, v);
        } else if bytes == 16 {
            let v = self.vr(rt);
            self.b.ins().store(guest(), v, addr, 0);
        } else {
            let v = self.vr(rt);
            let v = self.cast(I64X2, v);
            let v = self.b.ins().extractlane(v, 0);
            let ty = [I8, I16, I32, I64][bytes.trailing_zeros() as usize];
            let v = if ty == I64 {
                v
            } else {
                self.b.ins().ireduce(ty, v)
            };
            self.b.ins().store(guest(), v, addr, 0);
        }
        true
    }

    /// log2 of the bytes one single-register access moves.
    fn scale(vector: bool, size: u32, opc: u32) -> u32 {
        if vector && opc & 2 != 0 { 4 } else { size }
    }

    fn ldst(&mut self, insn: u32) {
        let rt = bits(insn, 4, 0);
        let rn = bits(insn, 9, 5);
        let vector = bit(insn, 26) != 0;
        // Pairs: STP/LDP/LDPSW and the no-allocate forms.
        if insn & 0x3A00_0000 == 0x2800_0000 {
            let opc = bits(insn, 31, 30);
            let mode = bits(insn, 24, 23);
            let load = bit(insn, 22) != 0;
            let rt2 = bits(insn, 14, 10);
            if opc == 3 || (!vector && opc == 1 && (!load || mode == 0)) || (load && rt == rt2) {
                return self.interpret(insn);
            }
            let wb = mode == 1 || mode == 3;
            if !vector && wb && rn != 31 && (rn == rt || rn == rt2) {
                return self.interpret(insn);
            }
            let (scale, size, op) = match (vector, opc) {
                (true, 2) => (4, 0, 2 | load as u32),
                (true, _) => (2 + opc, 2 + opc, load as u32),
                (false, 2) => (3, 3, load as u32),
                (false, 1) => (2, 2, 2),
                _ => (2, 2, load as u32),
            };
            let imm = sext(bits(insn, 21, 15) as u64, 7) << scale;
            let base = self.rsp(rn, I64);
            let at = if mode == 1 {
                base
            } else {
                self.b.ins().iadd_imm_s(base, imm)
            };
            // The second element follows the masked first, so the pair reads as
            // one contiguous access; a carry into the top byte needs an
            // address no mapping has.
            let at = self.address(at);
            let at2 = self.b.ins().iadd_imm_s(at, 1i64 << scale);
            self.transfer(vector, size, op, rt, at);
            self.transfer(vector, size, op, rt2, at2);
            if wb {
                let nb = self.b.ins().iadd_imm_s(base, imm);
                self.wsp(rn, nb);
            }
            return self.fallthrough();
        }
        // LSE atomics: LDADD/LDCLR/LDEOR/LDSET/SWP.
        if insn & 0x3F20_0C00 == 0x3820_0000 {
            return self.atomic(insn);
        }
        let size = bits(insn, 31, 30);
        let opc = bits(insn, 23, 22);
        let offset_form = insn & 0x3B00_0000 == 0x3900_0000
            || insn & 0x3B20_0C00 == 0x3800_0000
            || insn & 0x3B20_0C00 == 0x3820_0800;
        if !vector && size == 3 && opc == 2 && offset_form {
            // PRFM/PRFUM: a hint.
            return self.fallthrough();
        }
        if (!vector && size == 3 && opc == 3) || (vector && opc & 2 != 0 && size != 0) {
            return self.interpret(insn);
        }
        let scale = Self::scale(vector, size, opc);
        // Unsigned offset.
        if insn & 0x3B00_0000 == 0x3900_0000 {
            let imm = (bits(insn, 21, 10) as i64) << scale;
            let base = self.rsp(rn, I64);
            let at = self.b.ins().iadd_imm_s(base, imm);
            let at = self.address(at);
            if !self.transfer(vector, size, opc, rt, at) {
                return self.interpret(insn);
            }
            return self.fallthrough();
        }
        // Unscaled, pre and post index, unprivileged.
        if insn & 0x3B20_0000 == 0x3800_0000 {
            let imm = sext(bits(insn, 20, 12) as u64, 9);
            let mode = bits(insn, 11, 10);
            let wb = mode == 1 || mode == 3;
            if !vector && wb && rn != 31 && rn == rt && opc != 0 {
                return self.interpret(insn);
            }
            let base = self.rsp(rn, I64);
            let at = if mode == 1 {
                base
            } else {
                self.b.ins().iadd_imm_s(base, imm)
            };
            let at = self.address(at);
            if !self.transfer(vector, size, opc, rt, at) {
                return self.interpret(insn);
            }
            if wb {
                let nb = self.b.ins().iadd_imm_s(base, imm);
                self.wsp(rn, nb);
            }
            return self.fallthrough();
        }
        // Register offset.
        if insn & 0x3B20_0C00 == 0x3820_0800 {
            let option = bits(insn, 15, 13);
            if option & 2 == 0 {
                return self.interpret(insn);
            }
            let shift = if bit(insn, 12) != 0 { scale } else { 0 };
            let base = self.rsp(rn, I64);
            let index = self.extend(bits(insn, 20, 16), option, shift, I64);
            let at = self.b.ins().iadd(base, index);
            let at = self.address(at);
            if !self.transfer(vector, size, opc, rt, at) {
                return self.interpret(insn);
            }
            return self.fallthrough();
        }
        // Literal.
        if insn & 0x3B00_0000 == 0x1800_0000 && !vector {
            let at = self
                .pc
                .wrapping_add((sext(bits(insn, 23, 5) as u64, 19) << 2) as u64);
            let at = self.b.ins().iconst(I64, at as i64);
            let (size, opc) = match bits(insn, 31, 30) {
                0 => (2, 1),
                1 => (3, 1),
                2 => (2, 2),
                _ => return self.fallthrough(),
            };
            let at = self.address(at);
            self.access(size, opc, rt, at);
            return self.fallthrough();
        }
        self.interpret(insn)
    }

    fn atomic(&mut self, insn: u32) {
        let size = bits(insn, 31, 30);
        let rs = bits(insn, 20, 16);
        let rt = bits(insn, 4, 0);
        let op = match (bit(insn, 15), bits(insn, 14, 12)) {
            (0, 0) => AtomicRmwOp::Add,
            (0, 1) => AtomicRmwOp::And,
            (0, 2) => AtomicRmwOp::Xor,
            (0, 3) => AtomicRmwOp::Or,
            (1, 0) => AtomicRmwOp::Xchg,
            _ => return self.interpret(insn),
        };
        let ty = [I8, I16, I32, I64][size as usize];
        let mut x = self.r(rs, ty);
        if bits(insn, 14, 12) == 1 && bit(insn, 15) == 0 {
            // LDCLR clears the bits set in Rs.
            x = self.b.ins().bnot(x);
        }
        let base = self.rsp(bits(insn, 9, 5), I64);
        let addr = self.address(base);
        // x86 locked operations are full barriers, as strong as any ordering.
        let old = self.b.ins().atomic_rmw(ty, guest(), op, addr, x);
        self.w(rt, old);
        self.fallthrough();
    }

    // ---- SIMD and floating point ----

    /// Gives shadowed registers their full vector on this path only, so
    /// the hot path need not build it.
    fn widen_shadows(&mut self) {
        for n in 0..32 {
            if let Some(x) = self.vlow[n] {
                let ty = if self.b.func.dfg.value_type(x) == F64 {
                    F64X2
                } else {
                    F32X4
                };
                let v = self.b.ins().scalar_to_vector(ty, x);
                let v = self.cast(I8X16, v);
                self.b.def_var(self.v[n], v);
            }
        }
    }

    fn vr(&mut self, n: u32) -> Value {
        self.b.use_var(self.v[n as usize])
    }

    fn wv(&mut self, n: u32, v: Value) {
        self.vlow[n as usize] = None;
        let v = self.cast(I8X16, v);
        self.b.def_var(self.v[n as usize], v);
    }

    fn cast(&mut self, ty: Type, v: Value) -> Value {
        if self.b.func.dfg.value_type(v) == ty {
            return v;
        }
        self.b.ins().bitcast(
            ty,
            MemFlagsData::new().with_endianness(Endianness::Little),
            v,
        )
    }

    /// `v` in lane 0 of a `ty` vector, the other lanes zero.
    fn lane0(&mut self, ty: Type, v: Value) -> Value {
        self.last_scalar = Some(v);
        let v = self.b.ins().scalar_to_vector(ty, v);
        self.cast(I8X16, v)
    }

    fn vconst(&mut self, bytes: [u8; 16]) -> Value {
        let c = self
            .b
            .func
            .dfg
            .constants
            .insert(ConstantData::from(&bytes[..]));
        self.b.ins().vconst(I8X16, c)
    }

    /// Clears the upper half, as 64-bit vector forms do.
    fn half(&mut self, q: bool, v: Value) -> Value {
        if q {
            return v;
        }
        let v = self.cast(I8X16, v);
        let mut m = [0u8; 16];
        m[..8].fill(0xFF);
        let m = self.vconst(m);
        self.b.ins().band(v, m)
    }

    fn fscalar(&mut self, n: u32, double: bool) -> Value {
        let want = if double { F64 } else { F32 };
        let x = match self.vlow[n as usize] {
            Some(x) if self.b.func.dfg.value_type(x) == want => x,
            _ => {
                let v = self.vr(n);
                let v = self.cast(if double { F64X2 } else { F32X4 }, v);
                self.b.ins().extractlane(v, 0)
            }
        };
        self.fp_operands.push(x);
        x
    }

    /// Lanes (or the scalar) whose magnitude is nonzero and below the smallest
    /// normal, or up to it when `result` (a result FZ would have flushed).
    fn denormal(&mut self, x: Value, result: bool) -> Value {
        let ty = self.b.func.dfg.value_type(x);
        let lane = ty.lane_type();
        let min = if lane == F64 {
            self.b.ins().f64const(f64::MIN_POSITIVE)
        } else {
            self.b.ins().f32const(f32::MIN_POSITIVE)
        };
        let zero = if lane == F64 { self.b.ins().f64const(0.0) } else { self.b.ins().f32const(0.0) };
        let (min, zero) = if ty.is_vector() {
            (self.b.ins().splat(ty, min), self.b.ins().splat(ty, zero))
        } else {
            (min, zero)
        };
        let abs = self.b.ins().fabs(x);
        let cc = if result { FloatCC::LessThanOrEqual } else { FloatCC::LessThan };
        let small = self.b.ins().fcmp(cc, abs, min);
        let nonzero = self.b.ins().fcmp(FloatCC::NotEqual, abs, zero);
        self.b.ins().band(small, nonzero)
    }

    fn nan_scalar(&mut self, r: Value) -> Value {
        self.b.ins().fcmp(FloatCC::Unordered, r, r)
    }

    fn nan_vector(&mut self, r: Value, double: bool) -> Value {
        let r = self.cast(if double { F64X2 } else { F32X4 }, r);
        let m = self.b.ins().fcmp(FloatCC::Unordered, r, r);
        self.cast(I8X16, m)
    }

    fn fp_run(&mut self, op: impl FnOnce(&mut Self) -> (u32, Value, Value, Value)) {
        if self.run.is_none() {
            let default = self.b.use_var(self.fp_default);
            let other_mode = self.b.ins().icmp_imm_u(IntCC::Equal, default, 0);
            let v = std::array::from_fn(|n| self.b.use_var(self.v[n]));
            self.run = Some(FpRun {
                pc: self.pc,
                v,
                vlow: self.vlow,
                other_mode,
                nan: None,
                flushed: None,
            });
        }
        let (rd, res, nan, flushed) = op(self);
        let run = self.run.as_mut().unwrap();
        run.nan = Some(match run.nan {
            Some(acc) => self.b.ins().bor(acc, nan),
            None => nan,
        });
        run.flushed = Some(match run.flushed {
            Some(acc) => self.b.ins().bor(acc, flushed),
            None => flushed,
        });
        self.wv(rd, res);
        let next = self.pc + 4;
        let more = !self.joins.contains(&next)
            && !self.interp_next.contains(&next)
            && self.region.insns.get(&next).is_some_and(|&i| vector_fp(i));
        if !more {
            self.end_run();
        }
        self.fallthrough();
    }

    fn end_run(&mut self) {
        let Some(run) = self.run.take() else { return };
        let Some(nan) = run.nan else { return };
        let nan = self.b.ins().vany_true(nan);
        let mut any = self.b.ins().bor(nan, run.other_mode);
        if let Some(flushed) = run.flushed {
            let flushed = self.b.ins().vany_true(flushed);
            let fz = self.b.use_var(self.fp_fz);
            let flushed = self.b.ins().band(flushed, fz);
            any = self.b.ins().bor(any, flushed);
        }
        let ok = self.b.create_block();
        let slow = self.cold_block();
        self.b.ins().brif(any, slow, &[], ok, &[]);
        self.b.switch_to_block(slow);
        for (n, v) in run.v.into_iter().enumerate() {
            self.b.def_var(self.v[n], v);
        }
        let after = std::mem::replace(&mut self.vlow, run.vlow);
        self.leave_to(run.pc);
        self.vlow = after;
        self.b.switch_to_block(ok);
    }

    /// Host FP is used when FPCR is the default and the result is not a NaN,
    /// where x86 and arm64 agree bit for bit; otherwise the interpreter does
    /// the instruction, as tier 1 does.
    /// FIXME (ACCURACY): FPSR's cumulative exception bits are not set on the
    /// host path, as in tier 1.
    fn fp(&mut self, insn: u32, op: impl FnOnce(&mut Self) -> Option<(u32, Value, Value)>) {
        let before = self.vlow;
        let default = self.b.use_var(self.fp_default);
        let fast = self.b.create_block();
        let slow = self.cold_block();
        self.b.ins().brif(default, fast, &[], slow, &[]);
        self.b.switch_to_block(fast);
        self.last_scalar = None;
        self.fp_operands.clear();
        let done = op(self);
        let scalar = self.last_scalar.filter(|&x| {
            let ty = self.b.func.dfg.value_type(x);
            ty == F32 || ty == F64
        });
        // FZ only changes the outcome when an operand or the result is denormal.
        let mut flushed = None;
        for x in std::mem::take(&mut self.fp_operands).into_iter().map(|x| (x, false)).chain(scalar.map(|x| (x, true))) {
            let d = self.denormal(x.0, x.1);
            flushed = Some(match flushed {
                Some(acc) => self.b.ins().bor(acc, d),
                None => d,
            });
        }
        let guard = match flushed {
            Some(f) => {
                let fz = self.b.use_var(self.fp_fz);
                Some(self.b.ins().band(f, fz))
            }
            None => None,
        };
        if let Some((rd, res, nan)) = done {
            let nan = match guard {
                Some(g) => self.b.ins().bor(nan, g),
                None => nan,
            };
            let ok = self.b.create_block();
            self.b.ins().brif(nan, slow, &[], ok, &[]);
            self.b.switch_to_block(ok);
            self.wv(rd, res);
            self.vlow[rd as usize] = scalar;
        } else if let Some(g) = guard {
            let ok = self.b.create_block();
            self.b.ins().brif(g, slow, &[], ok, &[]);
            self.b.switch_to_block(ok);
        }
        self.fallthrough();
        let after = self.vlow;
        // Tier 1 redoes the instruction with FPCR and NaN rules; not
        // rejoining keeps the next instruction free of a merge.
        self.b.switch_to_block(slow);
        self.vlow = before;
        let _ = insn;
        self.leave_to(self.pc);
        self.vlow = after;
    }

    fn fp_simd(&mut self, insn: u32) {
        let rd = bits(insn, 4, 0);
        let rn = bits(insn, 9, 5);
        let rm = bits(insn, 20, 16);
        let ftype = bits(insn, 23, 22);
        let double = ftype == 1;
        let q = bit(insn, 30) != 0;
        // FADD/FSUB/FMUL/FDIV/FNMUL (scalar).
        if insn & 0xFF20_0C00 == 0x1E20_0800
            && ftype <= 1
            && matches!(bits(insn, 15, 12), 0..=3 | 8)
        {
            return self.fp(insn, |l| {
                let n = l.fscalar(rn, double);
                let m = l.fscalar(rm, double);
                let r = match bits(insn, 15, 12) {
                    0 => l.b.ins().fmul(n, m),
                    1 => l.b.ins().fdiv(n, m),
                    2 => l.b.ins().fadd(n, m),
                    3 => l.b.ins().fsub(n, m),
                    _ => {
                        let p = l.b.ins().fmul(n, m);
                        l.b.ins().fneg(p)
                    }
                };
                let nan = l.nan_scalar(r);
                let v = l.lane0(if double { F64X2 } else { F32X4 }, r);
                Some((rd, v, nan))
            });
        }
        // FMADD/FMSUB/FNMADD/FNMSUB.
        if insn & 0xFF00_0000 == 0x1F00_0000 && ftype <= 1 && native_fma() {
            let ra = bits(insn, 14, 10);
            return self.fp(insn, |l| {
                let mut n = l.fscalar(rn, double);
                let m = l.fscalar(rm, double);
                let mut a = l.fscalar(ra, double);
                let (o1, o0) = (bit(insn, 21), bit(insn, 15));
                if o0 != o1 {
                    n = l.b.ins().fneg(n);
                }
                if o1 != 0 {
                    a = l.b.ins().fneg(a);
                }
                let r = l.b.ins().fma(n, m, a);
                let nan = l.nan_scalar(r);
                let v = l.lane0(if double { F64X2 } else { F32X4 }, r);
                Some((rd, v, nan))
            });
        }
        // FCMP/FCMPE.
        if insn & 0xFF20_FC07 == 0x1E20_2000 && ftype <= 1 && (bit(insn, 3) == 0 || rm == 0) {
            return self.fp(insn, |l| {
                let n = l.fscalar(rn, double);
                let m = match (bit(insn, 3), double) {
                    (0, _) => l.fscalar(rm, double),
                    (_, true) => l.b.ins().f64const(0.0),
                    _ => l.b.ins().f32const(0.0),
                };
                let nf = l.b.ins().fcmp(FloatCC::LessThan, n, m);
                let zf = l.b.ins().fcmp(FloatCC::Equal, n, m);
                let cf = l.b.ins().fcmp(FloatCC::UnorderedOrGreaterThanOrEqual, n, m);
                let vf = l.b.ins().fcmp(FloatCC::Unordered, n, m);
                l.set_flags(nf, zf, cf, vf);
                None
            });
        }
        // SCVTF/UCVTF from a general register.
        if insn & 0x7F3E_FC00 == 0x1E22_0000 && ftype <= 1 {
            let sf = bit(insn, 31) != 0;
            return self.fp(insn, |l| {
                let x = l.r(rn, if sf { I64 } else { I32 });
                let to = if double { F64 } else { F32 };
                let r = if bit(insn, 16) != 0 {
                    l.b.ins().fcvt_from_uint(to, x)
                } else {
                    l.b.ins().fcvt_from_sint(to, x)
                };
                let v = l.lane0(if double { F64X2 } else { F32X4 }, r);
                l.wv(rd, v);
                None
            });
        }
        // FMOV between general and FP registers.
        if insn & 0x7F3E_FC00 == 0x1E26_0000 {
            let sf = bit(insn, 31) != 0;
            if sf != double || ftype > 1 {
                return self.interpret(insn);
            }
            if bit(insn, 16) != 0 {
                let x = self.r(rn, if sf { I64 } else { I32 });
                let x = self.widen(x);
                let v = self.lane0(I64X2, x);
                self.wv(rd, v);
            } else {
                let v = self.vr(rn);
                let v = self.cast(I64X2, v);
                let x = self.b.ins().extractlane(v, 0);
                let x = if sf { x } else { self.b.ins().ireduce(I32, x) };
                self.w(rd, x);
            }
            return self.fallthrough();
        }
        // FMOV (register).
        if insn & 0xFF3F_FC00 == 0x1E20_4000 && ftype <= 1 {
            let ty = if double { I64X2 } else { I32X4 };
            let v = self.vr(rn);
            let v = self.cast(ty, v);
            let x = self.b.ins().extractlane(v, 0);
            let v = self.lane0(ty, x);
            self.wv(rd, v);
            return self.fallthrough();
        }
        // MOVI with a replicated byte or a 64-bit byte mask.
        if insn & 0x9FF8_FC00 == 0x0F00_E400 {
            let imm8 = ((bits(insn, 18, 16) << 5) | bits(insn, 9, 5)) as u8;
            let mut bytes = [0u8; 16];
            for (i, b) in bytes.iter_mut().enumerate() {
                *b = if bit(insn, 29) == 0 {
                    imm8
                } else if imm8 >> (i % 8) & 1 != 0 {
                    0xFF
                } else {
                    0
                };
            }
            if !q {
                bytes[8..].fill(0);
            }
            let v = self.vconst(bytes);
            self.wv(rd, v);
            return self.fallthrough();
        }
        // AND/BIC/ORR/ORN/EOR (vector).
        if insn & 0x9F20_FC00 == 0x0E20_1C00 && (bit(insn, 29) == 0 || bits(insn, 23, 22) == 0) {
            let n = self.vr(rn);
            let m = self.vr(rm);
            let r = match (bit(insn, 29), bits(insn, 23, 22)) {
                (1, _) => self.b.ins().bxor(n, m),
                (_, 0) => self.b.ins().band(n, m),
                (_, 1) => self.b.ins().band_not(n, m),
                (_, 2) => self.b.ins().bor(n, m),
                _ => self.b.ins().bor_not(n, m),
            };
            let r = self.half(q, r);
            self.wv(rd, r);
            return self.fallthrough();
        }
        // DUP (element), scalar and vector.
        if insn & 0xFFE0_FC00 == 0x5E00_0400 || insn & 0xBFE0_FC00 == 0x0E00_0400 {
            let imm5 = bits(insn, 20, 16);
            let size = imm5.trailing_zeros();
            if size > 3 || (size == 3 && !q && bit(insn, 28) == 0) {
                return self.interpret(insn);
            }
            // 32- and 64-bit lanes move as floats, staying in vector registers.
            let ty = [I8X16, I16X8, F32X4, F64X2][size as usize];
            let v = self.vr(rn);
            let v = self.cast(ty, v);
            let x = self.b.ins().extractlane(v, (imm5 >> (size + 1)) as u8);
            let scalar = bit(insn, 28) != 0;
            let r = if scalar {
                self.lane0(ty, x)
            } else {
                let s = self.b.ins().splat(ty, x);
                self.half(q, s)
            };
            self.wv(rd, r);
            if scalar && size >= 2 {
                self.vlow[rd as usize] = Some(x);
            }
            return self.fallthrough();
        }
        // EXT: bytes from the pair Vm:Vn starting at imm4.
        if insn & 0xBFE0_8400 == 0x2E00_0000 {
            let imm = bits(insn, 14, 11);
            if !q && imm >= 8 {
                return self.interpret(insn);
            }
            let width = if q { 16 } else { 8 };
            let mut mask = [0u8; 16];
            for (i, m) in mask.iter_mut().enumerate().take(width as usize) {
                let at = imm + i as u32;
                // Shuffle indexes Vn as 0..16 and Vm as 16..32.
                *m = if at < width { at } else { 16 + at - width } as u8;
            }
            let mask = self
                .b
                .func
                .dfg
                .immediates
                .push(ConstantData::from(&mask[..]));
            let n = self.vr(rn);
            let m = self.vr(rm);
            let r = self.b.ins().shuffle(n, m, mask);
            let r = self.half(q, r);
            self.wv(rd, r);
            return self.fallthrough();
        }
        // FADD/FSUB/FMUL/FDIV/FMLA/FMLS (vector).
        if insn & 0x9F20_C400 == 0x0E20_C400 {
            if !vector_fp(insn) {
                return self.interpret(insn);
            }
            let sz = bit(insn, 22) != 0;
            let kind = (bit(insn, 29), bit(insn, 23), bits(insn, 15, 11));
            return self.fp_run(|l| {
                let ty = if sz { F64X2 } else { F32X4 };
                let n = l.vr(rn);
                let n = l.cast(ty, n);
                let m = l.vr(rm);
                let m = l.cast(ty, m);
                let mut operands = vec![n, m];
                let r = match kind {
                    (0, 0, 0b11010) => l.b.ins().fadd(n, m),
                    (0, _, 0b11010) => l.b.ins().fsub(n, m),
                    (1, _, 0b11011) => l.b.ins().fmul(n, m),
                    (1, _, _) => l.b.ins().fdiv(n, m),
                    (_, a, _) => {
                        let d = l.vr(rd);
                        let d = l.cast(ty, d);
                        operands.push(d);
                        let n = if a != 0 { l.b.ins().fneg(n) } else { n };
                        l.b.ins().fma(n, m, d)
                    }
                };
                let mut flushed = l.denormal(r, true);
                for x in operands {
                    let d = l.denormal(x, false);
                    flushed = l.b.ins().bor(flushed, d);
                }
                let flushed = l.cast(I8X16, flushed);
                let flushed = l.half(q, flushed);
                let r = l.half(q, r);
                let nan = l.nan_vector(r, sz);
                (rd, r, nan, flushed)
            });
        }
        self.interpret(insn)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use maclator_core::interp;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn val(&mut self) -> u64 {
            match self.next() % 6 {
                0 => 0,
                1 => u64::MAX,
                2 => self.next() % 64,
                3 => 1u64 << (self.next() % 64),
                4 => self.next() as u32 as u64,
                _ => self.next(),
            }
        }
    }

    const COUNTER: u32 = 28;
    const ITERATIONS: u64 = 3;
    const SUBS_COUNTER: u32 = 0xF100_0400 | (COUNTER << 5) | COUNTER;
    const BNE_BACK_TWO: u32 = 0x5400_0001 | (0x7FFFE << 5);
    const SVC_OUT: u32 = 0xD400_0001;

    fn uses_counter(insn: u32) -> bool {
        [
            bits(insn, 4, 0),
            bits(insn, 9, 5),
            bits(insn, 14, 10),
            bits(insn, 20, 16),
        ]
        .contains(&COUNTER)
    }

    fn state(c: &Cpu) -> Vec<u64> {
        let mut v = c.x.to_vec();
        v.extend([c.nf as u64, c.zf as u64, c.cf as u64, c.vf as u64, c.pc]);
        v.extend(c.v.iter().flatten());
        v
    }

    /// Random `mask:val` instructions in a three-iteration loop, run by the
    /// interpreter and by tier 2 from the same state, must agree.
    fn differential(mask: u32, val: u32, count: usize, memory: bool) -> usize {
        // SAFETY: private anonymous mappings for guest code and data.
        let region = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                2 << PAGE_SHIFT,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_ANON | libc::MAP_PRIVATE,
                -1,
                0,
            ) as u64
        };
        let start = (region + (1 << PAGE_SHIFT) - 1) & !((1 << PAGE_SHIFT) - 1);
        let mut buf = vec![0u8; 1 << 20];
        let bufp = buf.as_mut_ptr() as u64;
        let mut rng = Rng(0x2545_F491_4F6C_DD1D);
        let (mut lifted, mut bad) = (0, 0);
        for _ in 0..count {
            let mut insn = (rng.next() as u32 & !mask) | val;
            if crate::emit::is_terminator(insn) || uses_counter(insn) {
                continue;
            }
            if memory {
                if bits(insn, 9, 5) == 31 {
                    insn &= !(31 << 5);
                }
                // Only the pair, single-register and atomic families are lifted;
                // a general load into its own base would address loaded data
                // next iteration.
                let pair = insn & 0x3A00_0000 == 0x2800_0000;
                let atomic = insn & 0x3F20_0C00 == 0x3820_0000;
                let single = insn & 0x3B00_0000 == 0x3900_0000
                    || insn & 0x3B20_0000 == 0x3800_0000
                    || insn & 0x3B20_0C00 == 0x3820_0800;
                if !pair && !single && !atomic {
                    continue;
                }
                let load = atomic
                    || if pair {
                        bit(insn, 22) != 0
                    } else {
                        bits(insn, 23, 22) != 0
                    };
                let rn = bits(insn, 9, 5);
                let into_base = bits(insn, 4, 0) == rn || (pair && bits(insn, 14, 10) == rn);
                if load && bit(insn, 26) == 0 && into_base {
                    continue;
                }
            }
            for (i, w) in [insn, SUBS_COUNTER, BNE_BACK_TWO, SVC_OUT]
                .iter()
                .enumerate()
            {
                // SAFETY: inside the mapping above.
                unsafe { ((start + i as u64 * 4) as *mut u32).write(*w) };
            }
            let mut init = Cpu::new();
            for i in 0..31 {
                init.x[i] = if memory {
                    bufp + 0x40000 + (rng.next() % 0x60000 & !15)
                } else {
                    rng.val()
                };
            }
            init.x[31] = bufp + 0x80000;
            if memory && insn & 0x3B20_0C00 == 0x3820_0800 {
                let rm = bits(insn, 20, 16) as usize;
                if rm == bits(insn, 9, 5) as usize || rm == 31 {
                    continue;
                }
                init.x[rm] = rng.next() % 512;
            }
            init.x[COUNTER as usize] = ITERATIONS;
            for i in 0..32 {
                init.v[i] = [rng.val(), rng.val()];
            }
            // Mostly the default FPCR, sometimes another rounding mode or FZ.
            init.fpcr = match rng.next() % 4 {
                0 => 0x0040_0000,
                1 => FPCR_FZ,
                _ => 0,
            };
            init.set_nzcv((rng.next() % 16) as u32);
            init.pc = start;
            init.budget = crate::JIT_BUDGET;

            let before = buf.clone();
            let mut r = crate::cpu_clone(&init);
            r.budget = init.budget;
            let mut steps = 0;
            while r.pc != start + 12 && steps < 64 {
                if interp::step(&mut r).is_err() {
                    break;
                }
                steps += 1;
            }
            if r.pc != start + 12 {
                buf.copy_from_slice(&before);
                continue;
            }
            let after_ref = buf.clone();
            buf.copy_from_slice(&before);

            let read = |a: u64| Some(unsafe { (a as *const u32).read() });
            let Some(code) = discover(start, &read, &[]).and_then(|r| compile_for_test(&r)) else {
                continue;
            };
            lifted += 1;
            let host = {
                let _g = crate::TRANSLATE.lock().unwrap();
                place(&code.bytes, code.align)
            };
            let mut t = crate::cpu_clone(&init);
            t.budget = init.budget;
            t.helpers[HELPER_INTERP] = crate::helper_interp as usize as u64;
            // SAFETY: `compile` built this function for `extern "sysv64" fn(*mut Cpu)`.
            let f: extern "sysv64" fn(*mut Cpu) = unsafe { std::mem::transmute(host as usize) };
            f(&mut *t);
            // Tier 2 hands slow cases to tier 1; the interpreter stands in.
            while t.exit_reason == EXIT_CONTINUE && t.pc != start + 12 {
                interp::step(&mut t).unwrap();
            }
            if state(&r) != state(&t) || buf != after_ref {
                bad += 1;
                if bad <= 8 {
                    eprintln!(
                        "tier2 mismatch {:08x} {}",
                        insn,
                        maclator_core::disasm::disasm(insn)
                    );
                    for (i, (a, b)) in state(&r).iter().zip(state(&t)).enumerate() {
                        if *a != b {
                            eprintln!("  [{i}] interp {a:#x} tier2 {b:#x}");
                        }
                    }
                    if buf != after_ref {
                        eprintln!("  memory differs");
                    }
                }
            }
            buf.copy_from_slice(&before);
        }
        unsafe { libc::munmap(region as *mut libc::c_void, 2 << PAGE_SHIFT) };
        assert_eq!(bad, 0, "tier 2 disagreed with the interpreter");
        lifted
    }

    /// A loop closed by BR through a profiled target.
    #[test]
    fn indirect_branch_loop() {
        const SUBS: u32 = 0xF100_079C; // subs x28, x28, #1
        const BEQ_EXIT: u32 = 0x5400_0060; // b.eq .+12
        const ADR_START: u32 = 0x10FF_FFC1; // adr x1, .-8
        const BR_X1: u32 = 0xD61F_0020; // br x1
        let code = [SUBS, BEQ_EXIT, ADR_START, BR_X1, SVC_OUT];
        let page = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                2 << PAGE_SHIFT,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_ANON | libc::MAP_PRIVATE,
                -1,
                0,
            ) as u64
        };
        let start = (page + (1 << PAGE_SHIFT) - 1) & !((1 << PAGE_SHIFT) - 1);
        for (i, w) in code.iter().enumerate() {
            unsafe { ((start + i as u64 * 4) as *mut u32).write(*w) };
        }
        let read = |a: u64| Some(unsafe { (a as *const u32).read() });
        let region = discover(start, &read, &[start]).expect("BR closes the loop");
        assert_eq!(region.indirect, vec![start]);
        let code = compile_for_test(&region).expect("lifted");
        let host = {
            let _g = crate::TRANSLATE.lock().unwrap();
            place(&code.bytes, code.align)
        };
        let mut init = Cpu::new();
        init.x[COUNTER as usize] = 5;
        init.pc = start;
        init.budget = crate::JIT_BUDGET;
        let mut r = crate::cpu_clone(&init);
        while r.pc != start + 16 {
            interp::step(&mut r).unwrap();
        }
        let mut t = crate::cpu_clone(&init);
        t.budget = init.budget;
        // SAFETY: `compile` built this function for `extern "sysv64" fn(*mut Cpu)`.
        let f: extern "sysv64" fn(*mut Cpu) = unsafe { std::mem::transmute(host as usize) };
        f(&mut *t);
        assert_eq!(state(&r), state(&t));
        unsafe { libc::munmap(page as *mut libc::c_void, 2 << PAGE_SHIFT) };
    }

    #[test]
    fn loop_calling_leaf_stays_in_region() {
        const BL_LEAF: u32 = 0x9400_0004; // bl .+16
        const SUBS: u32 = 0xF100_079C; // subs x28, x28, #1
        const BNE_START: u32 = 0x54FF_FFC1; // b.ne .-8
        const ADD_X0: u32 = 0x9100_0400; // add x0, x0, #1
        let code = [BL_LEAF, SUBS, BNE_START, SVC_OUT, ADD_X0, RET_X30];
        let page = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                2 << PAGE_SHIFT,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_ANON | libc::MAP_PRIVATE,
                -1,
                0,
            ) as u64
        };
        let start = (page + (1 << PAGE_SHIFT) - 1) & !((1 << PAGE_SHIFT) - 1);
        for (i, w) in code.iter().enumerate() {
            unsafe { ((start + i as u64 * 4) as *mut u32).write(*w) };
        }
        let read = |a: u64| Some(unsafe { (a as *const u32).read() });
        let region = discover(start, &read, &[]).expect("leaf call inlined");
        assert_eq!(region.links, vec![start + 4]);
        let code = compile_for_test(&region).expect("lifted");
        let host = {
            let _g = crate::TRANSLATE.lock().unwrap();
            place(&code.bytes, code.align)
        };
        let mut init = Cpu::new();
        init.x[COUNTER as usize] = 5;
        init.pc = start;
        init.budget = crate::JIT_BUDGET;
        let mut r = crate::cpu_clone(&init);
        while r.pc != start + 12 {
            interp::step(&mut r).unwrap();
        }
        let mut t = crate::cpu_clone(&init);
        t.budget = init.budget;
        // SAFETY: `compile` built this function for `extern "sysv64" fn(*mut Cpu)`.
        let f: extern "sysv64" fn(*mut Cpu) = unsafe { std::mem::transmute(host as usize) };
        f(&mut *t);
        assert_eq!(state(&r), state(&t));
        assert_eq!(t.x[0], 5);
        unsafe { libc::munmap(page as *mut libc::c_void, 2 << PAGE_SHIFT) };
    }

    /// A loop calling a function that saves x30 on the stack and calls a
    /// leaf twice keeps the whole call tree in the region.
    #[test]
    fn loop_calling_nested_functions_stays_in_region() {
        const BL_MID: u32 = 0x9400_0004; // bl .+16
        const SUBS: u32 = 0xF100_079C; // subs x28, x28, #1
        const BNE_START: u32 = 0x54FF_FFC1; // b.ne .-8
        #[rustfmt::skip]
        let code = [
            BL_MID, SUBS, BNE_START, SVC_OUT,
            // mid: stp x20, x19, [sp, #-32]!; stp x29, x30, [sp, #16]; add x29, sp, #16;
            // mov x19, x0; bl leaf; mov x20, x0; lsr x0, x19, #3; bl leaf;
            // eor x0, x0, x20; ldp x29, x30, [sp, #16]; ldp x20, x19, [sp], #32; ret
            0xA9BE_4FF4, 0xA901_7BFD, 0x9100_43FD, 0xAA00_03F3, 0x9400_0008, 0xAA00_03F4,
            0xD343_FE60, 0x9400_0005, 0xCA14_0000, 0xA941_7BFD, 0xA8C2_4FF4, RET_X30,
            // leaf: add x8, x0, x0, lsl #1; add x0, x8, #1; ret
            0x8B00_0408, 0x9100_0500, RET_X30,
        ];
        let page = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                2 << PAGE_SHIFT,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_ANON | libc::MAP_PRIVATE,
                -1,
                0,
            ) as u64
        };
        let start = (page + (1 << PAGE_SHIFT) - 1) & !((1 << PAGE_SHIFT) - 1);
        for (i, w) in code.iter().enumerate() {
            unsafe { ((start + i as u64 * 4) as *mut u32).write(*w) };
        }
        let read = |a: u64| Some(unsafe { (a as *const u32).read() });
        let region = discover(start, &read, &[]).expect("call tree inlined");
        assert_eq!(region.links, vec![start + 4, start + 36, start + 48]);
        let code = compile_for_test(&region).expect("lifted");
        let host = {
            let _g = crate::TRANSLATE.lock().unwrap();
            place(&code.bytes, code.align)
        };
        let stack = vec![0u64; 64];
        let mut init = Cpu::new();
        init.x[COUNTER as usize] = 5;
        init.x[0] = 7;
        init.x[31] = (stack.as_ptr() as u64 + 64 * 8) & !15;
        init.pc = start;
        init.budget = crate::JIT_BUDGET;
        let mut r = crate::cpu_clone(&init);
        while r.pc != start + 12 {
            interp::step(&mut r).unwrap();
        }
        let mut t = crate::cpu_clone(&init);
        t.budget = init.budget;
        // SAFETY: `compile` built this function for `extern "sysv64" fn(*mut Cpu)`.
        let f: extern "sysv64" fn(*mut Cpu) = unsafe { std::mem::transmute(host as usize) };
        f(&mut *t);
        assert_eq!(state(&r), state(&t));
        assert_eq!(t.pc, start + 12);
        unsafe { libc::munmap(page as *mut libc::c_void, 2 << PAGE_SHIFT) };
    }

    /// Scalar results feed later scalar ops directly; a full-vector read
    /// after them still sees the upper lanes zeroed.
    #[test]
    fn blr_runs_the_target_it_was_seen_calling_inline() {
        const BLR_X20: u32 = 0xD63F_0280;
        const SUBS: u32 = 0xF100_079C;
        const BNE_START: u32 = 0x54FF_FFC1;
        const ADD_X0_1: u32 = 0x9100_0400;
        let code = [BLR_X20, SUBS, BNE_START, SVC_OUT, ADD_X0_1, RET_X30];
        let page = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                2 << PAGE_SHIFT,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_ANON | libc::MAP_PRIVATE,
                -1,
                0,
            ) as u64
        };
        let start = (page + (1 << PAGE_SHIFT) - 1) & !((1 << PAGE_SHIFT) - 1);
        for (i, w) in code.iter().enumerate() {
            unsafe { ((start + i as u64 * 4) as *mut u32).write(*w) };
        }
        let read = |a: u64| Some(unsafe { (a as *const u32).read() });
        let guess = |pc: u64, _: u32| (pc == start).then_some(start + 16);
        let region = discover_calling(start, &read, &[], &guess).expect("loop with a BLR");
        assert_eq!(region.guesses, BTreeMap::from([(start, start + 16)]));
        let code = compile_for_test(&region).expect("lifted");
        let host = {
            let _g = crate::TRANSLATE.lock().unwrap();
            place(&code.bytes, code.align)
        };
        let mut init = Cpu::new();
        init.x[COUNTER as usize] = 5;
        init.x[20] = start + 16;
        init.pc = start;
        init.budget = crate::JIT_BUDGET;
        let mut r = crate::cpu_clone(&init);
        while r.pc != start + 12 {
            interp::step(&mut r).unwrap();
        }
        let mut t = crate::cpu_clone(&init);
        t.budget = init.budget;
        let f: extern "sysv64" fn(*mut Cpu) = unsafe { std::mem::transmute(host as usize) };
        f(&mut *t);
        assert_eq!(state(&r), state(&t));
        assert_eq!((t.pc, t.x[0]), (start + 12, 5));
        unsafe { libc::munmap(page as *mut libc::c_void, 2 << PAGE_SHIFT) };
    }

    #[test]
    fn loop_calling_a_function_on_another_page_stays_in_region() {
        const BL_NEXT_PAGE: u32 = 0x9400_0000 | (1 << (PAGE_SHIFT - 2));
        const ADD_X0_1: u32 = 0x9100_0400;
        const SUBS: u32 = 0xF100_079C;
        const BNE_START: u32 = 0x54FF_FFC1;
        let page = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                3 << PAGE_SHIFT,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_ANON | libc::MAP_PRIVATE,
                -1,
                0,
            ) as u64
        };
        let start = (page + (1 << PAGE_SHIFT) - 1) & !((1 << PAGE_SHIFT) - 1);
        let far = start + (1 << PAGE_SHIFT);
        for (at, w) in [
            (start, BL_NEXT_PAGE),
            (start + 4, SUBS),
            (start + 8, BNE_START),
            (start + 12, SVC_OUT),
            (far, ADD_X0_1),
            (far + 4, RET_X30),
        ] {
            unsafe { (at as *mut u32).write(w) };
        }
        let read = |a: u64| Some(unsafe { (a as *const u32).read() });
        let region = discover(start, &read, &[]).expect("callee on the next page inlined");
        assert!(region.insns.contains_key(&far));
        let code = compile_for_test(&region).expect("lifted");
        let host = {
            let _g = crate::TRANSLATE.lock().unwrap();
            place(&code.bytes, code.align)
        };
        let mut init = Cpu::new();
        init.x[COUNTER as usize] = 5;
        init.x[0] = 7;
        init.pc = start;
        init.budget = crate::JIT_BUDGET;
        let mut r = crate::cpu_clone(&init);
        while r.pc != start + 12 {
            interp::step(&mut r).unwrap();
        }
        let mut t = crate::cpu_clone(&init);
        t.budget = init.budget;
        let f: extern "sysv64" fn(*mut Cpu) = unsafe { std::mem::transmute(host as usize) };
        f(&mut *t);
        assert_eq!(state(&r), state(&t));
        assert_eq!(t.pc, start + 12);
        assert_eq!(t.x[0], 12);
        unsafe { libc::munmap(page as *mut libc::c_void, 3 << PAGE_SHIFT) };
    }

    #[test]
    fn scalar_fp_chain_zeroes_upper_lanes() {
        const FADD_S0_S1: u32 = 0x1E21_2800; // fadd s0, s0, s1
        const FMUL_S2_S0_S3: u32 = 0x1E23_0802; // fmul s2, s0, s3
        const DUP_S4_V5_3: u32 = 0x5E1C_04A4; // mov s4, v5.s[3]
        const FADD_S0_S4: u32 = 0x1E24_2800; // fadd s0, s0, s4
        const MOV_V6_V0: u32 = 0x4EA0_1C06; // mov v6.16b, v0.16b
        const SUBS: u32 = 0xF100_079C; // subs x28, x28, #1
        const BNE_START: u32 = 0x54FF_FF41; // b.ne .-24
        let code = [
            FADD_S0_S1,
            FMUL_S2_S0_S3,
            DUP_S4_V5_3,
            FADD_S0_S4,
            MOV_V6_V0,
            SUBS,
            BNE_START,
            SVC_OUT,
        ];
        let page = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                2 << PAGE_SHIFT,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_ANON | libc::MAP_PRIVATE,
                -1,
                0,
            ) as u64
        };
        let start = (page + (1 << PAGE_SHIFT) - 1) & !((1 << PAGE_SHIFT) - 1);
        for (i, w) in code.iter().enumerate() {
            unsafe { ((start + i as u64 * 4) as *mut u32).write(*w) };
        }
        let read = |a: u64| Some(unsafe { (a as *const u32).read() });
        let region = discover(start, &read, &[]).expect("loop");
        let code = compile_for_test(&region).expect("lifted");
        let host = {
            let _g = crate::TRANSLATE.lock().unwrap();
            place(&code.bytes, code.align)
        };
        let mut init = Cpu::new();
        init.x[COUNTER as usize] = 5;
        let lanes = |a: f32, b: f32, c: f32, d: f32| {
            let w = |x: f32, y: f32| x.to_bits() as u64 | (y.to_bits() as u64) << 32;
            [w(a, b), w(c, d)]
        };
        for n in 0..8 {
            let f = n as f32;
            init.v[n] = lanes(0.5 + f, 2.0 + f, 3.0 + f, 0.25 + f);
        }
        init.pc = start;
        init.budget = crate::JIT_BUDGET;
        let mut r = crate::cpu_clone(&init);
        while r.pc != start + 28 {
            interp::step(&mut r).unwrap();
        }
        let mut t = crate::cpu_clone(&init);
        t.budget = init.budget;
        // SAFETY: `compile` built this function for `extern "sysv64" fn(*mut Cpu)`.
        let f: extern "sysv64" fn(*mut Cpu) = unsafe { std::mem::transmute(host as usize) };
        f(&mut *t);
        assert_eq!(state(&r), state(&t));
        assert_eq!(t.v[6][1], 0);
        unsafe { libc::munmap(page as *mut libc::c_void, 2 << PAGE_SHIFT) };
    }

    #[test]
    fn data_processing_immediate() {
        assert!(differential(0x1C00_0000, 0x1000_0000, 20000, false) > 0);
    }

    #[test]
    fn bitfield_moves() {
        assert!(differential(0x1F80_0000, 0x1300_0000, 20000, false) > 0);
    }

    #[test]
    fn data_processing_register() {
        assert!(differential(0x0E00_0000, 0x0A00_0000, 20000, false) > 0);
    }

    #[test]
    fn loads_and_stores() {
        assert!(differential(0x0A00_0000, 0x0800_0000, 20000, true) > 0);
    }

    #[test]
    fn vector_loads_and_stores() {
        assert!(differential(0x0E00_0000, 0x0C00_0000, 20000, true) > 0);
    }

    #[test]
    fn atomics() {
        assert!(differential(0x3F20_0C00, 0x3820_0000, 20000, true) > 0);
    }

    #[test]
    fn fp_scalar_arithmetic() {
        assert!(differential(0xFF20_0C00, 0x1E20_0800, 20000, false) > 0);
    }

    #[test]
    fn fp_fused() {
        assert!(differential(0xFF00_0000, 0x1F00_0000, 20000, false) > 0);
    }

    #[test]
    fn fp_compare() {
        assert!(differential(0xFF20_FC07, 0x1E20_2000, 20000, false) > 0);
    }

    #[test]
    fn fp_conversions_and_moves() {
        assert!(differential(0x7F30_FC00, 0x1E20_0000, 20000, false) > 0);
        assert!(differential(0xFF3F_FC00, 0x1E20_4000, 2000, false) > 0);
    }

    #[test]
    fn vector_fp() {
        assert!(differential(0x9F20_C400, 0x0E20_C400, 20000, false) > 0);
    }

    #[test]
    fn vector_moves_and_logic() {
        assert!(differential(0x9F00_0400, 0x0E00_0400, 20000, false) > 0);
        assert!(differential(0x9FF8_FC00, 0x0F00_E400, 2000, false) > 0);
        assert!(differential(0xBFE0_8400, 0x2E00_0000, 2000, false) > 0);
    }
}
