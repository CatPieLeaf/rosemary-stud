//! Tier 2 through LLVM: the lifted Cranelift function is translated to LLVM IR
//! and built for this CPU, so loops of 128-bit arm64 vector code can become
//! 256-bit AVX2. Anything the translation does not cover returns None and the
//! region is built by Cranelift instead.

use std::collections::HashMap;
use std::ffi::CStr;

use crate::tier2::Code;
use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::{
    AtomicRmwOp, BlockArg, BlockCall, Function, InstructionData, Opcode, Type, Value, types,
};
use llvm_sys::core::*;
use llvm_sys::error::*;
use llvm_sys::prelude::*;
use llvm_sys::support::LLVMParseCommandLineOptions;
use llvm_sys::target::*;
use llvm_sys::target_machine::*;
use llvm_sys::transforms::pass_builder::*;
use llvm_sys::{
    LLVMAtomicOrdering, LLVMAtomicRMWBinOp, LLVMAttributeFunctionIndex, LLVMIntPredicate,
    LLVMRealPredicate,
};

const NO_NAME: *const libc::c_char = c"".as_ptr();

fn init() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| unsafe {
        LLVMInitializeX86TargetInfo();
        LLVMInitializeX86Target();
        LLVMInitializeX86TargetMC();
        LLVMInitializeX86AsmPrinter();
        // Pairs of 128-bit vector operations become one 256-bit operation.
        let args = [c"maclator".as_ptr(), c"-slp-revec".as_ptr()];
        LLVMParseCommandLineOptions(args.len() as i32, args.as_ptr(), NO_NAME);
    });
}

/// One per thread: a target machine is not safe to share between threads.
fn target() -> Option<LLVMTargetMachineRef> {
    thread_local! {
        static TM: Option<LLVMTargetMachineRef> = unsafe { create_target() };
    }
    TM.with(|t| *t)
}

unsafe fn create_target() -> Option<LLVMTargetMachineRef> {
    init();
    unsafe {
        let triple = LLVMGetDefaultTargetTriple();
        let mut t = std::ptr::null_mut();
        let mut err = std::ptr::null_mut();
        if LLVMGetTargetFromTriple(triple, &mut t, &mut err) != 0 {
            LLVMDisposeMessage(err);
            LLVMDisposeMessage(triple);
            return None;
        }
        let cpu = LLVMGetHostCPUName();
        let features = LLVMGetHostCPUFeatures();
        let tm = LLVMCreateTargetMachine(
            t,
            triple,
            cpu,
            features,
            LLVMCodeGenOptLevel::LLVMCodeGenLevelAggressive,
            LLVMRelocMode::LLVMRelocPIC,
            LLVMCodeModel::LLVMCodeModelSmall,
        );
        LLVMDisposeMessage(cpu);
        LLVMDisposeMessage(features);
        LLVMDisposeMessage(triple);
        (!tm.is_null()).then_some(tm)
    }
}

pub fn compile(func: &Function) -> Option<Code> {
    let tm = target()?;
    unsafe {
        let ctx = LLVMContextCreate();
        let module = LLVMModuleCreateWithNameInContext(c"tier2".as_ptr(), ctx);
        let code = Translate::new(ctx, module, func)
            .and_then(|mut t| {
                let ok = t.run();
                LLVMDisposeBuilder(t.b);
                ok
            })
            .and_then(|_| emit(tm, module));
        LLVMDisposeModule(module);
        LLVMContextDispose(ctx);
        code
    }
}

unsafe fn emit(tm: LLVMTargetMachineRef, module: LLVMModuleRef) -> Option<Code> {
    unsafe {
        let triple = LLVMGetTargetMachineTriple(tm);
        LLVMSetTarget(module, triple);
        LLVMDisposeMessage(triple);
        let layout = LLVMCreateTargetDataLayout(tm);
        LLVMSetModuleDataLayout(module, layout);
        LLVMDisposeTargetData(layout);
        let mut msg = std::ptr::null_mut();
        let bad = llvm_sys::analysis::LLVMVerifyModule(
            module,
            llvm_sys::analysis::LLVMVerifierFailureAction::LLVMReturnStatusAction,
            &mut msg,
        ) != 0;
        if bad {
            stat(&CStr::from_ptr(msg).to_string_lossy());
        }
        LLVMDisposeMessage(msg);
        if bad {
            return None;
        }
        let opts = LLVMCreatePassBuilderOptions();
        let err = LLVMRunPasses(module, c"default<O3>".as_ptr(), tm, opts);
        LLVMDisposePassBuilderOptions(opts);
        if !err.is_null() {
            let msg = LLVMGetErrorMessage(err);
            stat(&CStr::from_ptr(msg).to_string_lossy());
            LLVMDisposeErrorMessage(msg);
            return None;
        }
        if std::env::var_os("MACLATOR_LLVM_IR").is_some() {
            LLVMDumpModule(module);
        }
        let mut buf = std::ptr::null_mut();
        let mut msg = std::ptr::null_mut();
        if LLVMTargetMachineEmitToMemoryBuffer(
            tm,
            module,
            LLVMCodeGenFileType::LLVMObjectFile,
            &mut msg,
            &mut buf,
        ) != 0
        {
            LLVMDisposeMessage(msg);
            return None;
        }
        let obj = std::slice::from_raw_parts(
            LLVMGetBufferStart(buf) as *const u8,
            LLVMGetBufferSize(buf),
        )
        .to_vec();
        LLVMDisposeMemoryBuffer(buf);
        link(&obj)
    }
}

/// Lays out the function's section and every section it refers to (constant
/// pools, jump tables) one after another and resolves the PC-relative references.
fn link(obj: &[u8]) -> Option<Code> {
    use object::{Object, ObjectSection, ObjectSymbol, RelocationFlags, RelocationTarget};
    let file = object::File::parse(obj).ok()?;
    let section_of = |t: RelocationTarget| -> Option<(object::SectionIndex, u64)> {
        match t {
            RelocationTarget::Symbol(s) => {
                let s = file.symbol_by_index(s).ok()?;
                Some((s.section_index()?, s.address()))
            }
            RelocationTarget::Section(s) => Some((s, 0)),
            _ => None,
        }
    };
    let text = file.section_by_name(".text")?;
    let mut place: Vec<(object::SectionIndex, u64)> = vec![(text.index(), 0)];
    let mut end = text.size();
    let mut align = text.align().max(1);
    let mut i = 0;
    while i < place.len() {
        for (_, r) in file.section_by_index(place[i].0).ok()?.relocations() {
            let (s, _) = section_of(r.target())?;
            if place.iter().any(|&(p, _)| p == s) {
                continue;
            }
            let sec = file.section_by_index(s).ok()?;
            let a = sec.align().max(1);
            let at = end.next_multiple_of(a);
            place.push((s, at));
            end = at + sec.size();
            align = align.max(a);
        }
        i += 1;
    }
    let mut bytes = vec![0u8; end as usize];
    for &(s, at) in &place {
        let data = file.section_by_index(s).ok()?.data().ok()?;
        bytes[at as usize..at as usize + data.len()].copy_from_slice(data);
    }
    for &(s, at) in &place {
        for (offset, r) in file.section_by_index(s).ok()?.relocations() {
            // R_X86_64_PC32, R_X86_64_PLT32
            let RelocationFlags::Elf { r_type: 2 | 4 } = r.flags() else {
                stat("relocation");
                return None;
            };
            let (t, addr) = section_of(r.target())?;
            let base = place.iter().find(|&&(p, _)| p == t)?.1;
            let here = at + offset;
            let value = (base + addr) as i64 + r.addend() - here as i64;
            let value = i32::try_from(value).ok()?;
            bytes[here as usize..here as usize + 4].copy_from_slice(&value.to_le_bytes());
        }
    }
    Some(Code { bytes, align })
}

fn stat(why: &str) {
    if std::env::var_os("MACLATOR_STATS").is_some() {
        eprintln!("[maclator] tier2 llvm: falls back to cranelift: {why}");
    }
}

struct Translate<'a> {
    ctx: LLVMContextRef,
    module: LLVMModuleRef,
    b: LLVMBuilderRef,
    f: &'a Function,
    func: LLVMValueRef,
    values: HashMap<Value, LLVMValueRef>,
    blocks: HashMap<cranelift_codegen::ir::Block, LLVMBasicBlockRef>,
    phis: HashMap<cranelift_codegen::ir::Block, Vec<LLVMValueRef>>,
    /// (phi, value, from) filled in once every value exists.
    incoming: Vec<(LLVMValueRef, Value, LLVMBasicBlockRef)>,
    /// Vector loads read as the lane type they are used as: the vectorizer
    /// does not pair operations across a reshaping bitcast.
    load_as: HashMap<Value, Type>,
}

impl<'a> Translate<'a> {
    unsafe fn new(ctx: LLVMContextRef, module: LLVMModuleRef, f: &'a Function) -> Option<Self> {
        unsafe {
            let sig = &f.signature;
            if !sig.returns.is_empty() {
                stat("signature");
                return None;
            }
            let mut params = Vec::new();
            for p in &sig.params {
                params.push(ty(ctx, p.value_type)?);
            }
            let fnty = LLVMFunctionType(
                LLVMVoidTypeInContext(ctx),
                params.as_mut_ptr(),
                params.len() as u32,
                0,
            );
            let func = LLVMAddFunction(module, c"region".as_ptr(), fnty);
            for (k, v) in [("no-builtins", ""), ("frame-pointer", "none")] {
                let a = LLVMCreateStringAttribute(
                    ctx,
                    k.as_ptr().cast(),
                    k.len() as u32,
                    v.as_ptr().cast(),
                    v.len() as u32,
                );
                LLVMAddAttributeAtIndex(func, LLVMAttributeFunctionIndex, a);
            }
            let kind = LLVMGetEnumAttributeKindForName(c"nounwind".as_ptr(), 8);
            LLVMAddAttributeAtIndex(
                func,
                LLVMAttributeFunctionIndex,
                LLVMCreateEnumAttribute(ctx, kind, 0),
            );
            Some(Self {
                ctx,
                module,
                b: LLVMCreateBuilderInContext(ctx),
                f,
                func,
                values: HashMap::new(),
                blocks: HashMap::new(),
                phis: HashMap::new(),
                incoming: Vec::new(),
                load_as: load_types(f),
            })
        }
    }

    unsafe fn run(&mut self) -> Option<()> {
        unsafe {
            let f = self.f;
            let cfg = ControlFlowGraph::with_function(f);
            let dt = DominatorTree::with_function(f, &cfg);
            let order: Vec<_> = dt.cfg_postorder().iter().rev().copied().collect();
            let start = LLVMAppendBasicBlockInContext(self.ctx, self.func, c"start".as_ptr());
            for &block in &order {
                let bb = LLVMAppendBasicBlockInContext(self.ctx, self.func, NO_NAME);
                self.blocks.insert(block, bb);
                LLVMPositionBuilderAtEnd(self.b, bb);
                let mut phis = Vec::new();
                for &p in f.dfg.block_params(block) {
                    let phi = LLVMBuildPhi(self.b, ty(self.ctx, f.dfg.value_type(p))?, NO_NAME);
                    self.values.insert(p, phi);
                    phis.push(phi);
                }
                self.phis.insert(block, phis);
            }
            let entry = f.layout.entry_block()?;
            LLVMPositionBuilderAtEnd(self.b, start);
            for (i, &phi) in self.phis[&entry].clone().iter().enumerate() {
                let mut arg = LLVMGetParam(self.func, i as u32);
                let mut from = start;
                LLVMAddIncoming(phi, &mut arg, &mut from, 1);
            }
            LLVMBuildBr(self.b, self.blocks[&entry]);
            for &block in &order {
                LLVMPositionBuilderAtEnd(self.b, self.blocks[&block]);
                for inst in f.layout.block_insts(block) {
                    self.inst(inst)?;
                }
            }
            for (phi, v, from) in std::mem::take(&mut self.incoming) {
                let mut v = self.v(v)?;
                let mut from = from;
                LLVMAddIncoming(phi, &mut v, &mut from, 1);
            }
            Some(())
        }
    }

    fn v(&self, v: Value) -> Option<LLVMValueRef> {
        self.values.get(&self.f.dfg.resolve_aliases(v)).copied()
    }

    unsafe fn intrinsic(
        &self,
        name: &str,
        tys: &[LLVMTypeRef],
        args: &[LLVMValueRef],
    ) -> LLVMValueRef {
        unsafe {
            let id = LLVMLookupIntrinsicID(name.as_ptr().cast(), name.len());
            let mut tys = tys.to_vec();
            let decl = LLVMGetIntrinsicDeclaration(self.module, id, tys.as_mut_ptr(), tys.len());
            let fnty = LLVMIntrinsicGetType(self.ctx, id, tys.as_mut_ptr(), tys.len());
            let mut args = args.to_vec();
            LLVMBuildCall2(
                self.b,
                fnty,
                decl,
                args.as_mut_ptr(),
                args.len() as u32,
                NO_NAME,
            )
        }
    }

    unsafe fn jump(&mut self, call: BlockCall) -> Option<LLVMBasicBlockRef> {
        let target = call.block(&self.f.dfg.value_lists);
        let bb = *self.blocks.get(&target)?;
        let phis = self.phis[&target].clone();
        if phis.is_empty() {
            return Some(bb);
        }
        // Each edge gets its own block: two edges from one block to the same
        // target may carry different arguments, which one phi cannot tell apart.
        let edge = unsafe {
            let here = LLVMGetInsertBlock(self.b);
            let edge = LLVMAppendBasicBlockInContext(self.ctx, self.func, NO_NAME);
            LLVMPositionBuilderAtEnd(self.b, edge);
            LLVMBuildBr(self.b, bb);
            LLVMPositionBuilderAtEnd(self.b, here);
            edge
        };
        for (arg, phi) in call.args(&self.f.dfg.value_lists).zip(phis) {
            let BlockArg::Value(v) = arg else { return None };
            self.incoming.push((phi, v, edge));
        }
        Some(edge)
    }

    /// A pointer to `base + offset` as a byte offset from the base the
    /// constant additions start at: the vectorizer measures distances between
    /// accesses only through pointer arithmetic.
    unsafe fn address(&self, base: Value, offset: i32) -> Option<LLVMValueRef> {
        let dfg = &self.f.dfg;
        let mut base = dfg.resolve_aliases(base);
        let mut offset = offset as i64;
        while let Some(inst) = dfg.value_def(base).inst() {
            if dfg.insts[inst].opcode() != Opcode::Iadd {
                break;
            }
            let [x, y] = [0, 1].map(|i| dfg.resolve_aliases(dfg.inst_args(inst)[i]));
            let constant = |v: Value| match dfg.value_def(v).inst().map(|i| dfg.insts[i]) {
                Some(InstructionData::UnaryImm {
                    opcode: Opcode::Iconst,
                    imm,
                }) => Some(imm.bits()),
                _ => None,
            };
            match (constant(x), constant(y)) {
                (_, Some(c)) => (base, offset) = (x, offset.wrapping_add(c)),
                (Some(c), _) => (base, offset) = (y, offset.wrapping_add(c)),
                _ => break,
            }
        }
        unsafe {
            let ptr = LLVMPointerTypeInContext(self.ctx, 0);
            let p = LLVMBuildIntToPtr(self.b, self.v(base)?, ptr, NO_NAME);
            if offset == 0 {
                return Some(p);
            }
            let i8t = LLVMInt8TypeInContext(self.ctx);
            let mut idx = [LLVMConstInt(
                LLVMInt64TypeInContext(self.ctx),
                offset as u64,
                1,
            )];
            Some(LLVMBuildGEP2(self.b, i8t, p, idx.as_mut_ptr(), 1, NO_NAME))
        }
    }

    /// A shift amount reduced modulo the width of `x`, as Cranelift does.
    unsafe fn amount(&self, x: LLVMValueRef, xt: Type, n: LLVMValueRef) -> LLVMValueRef {
        unsafe {
            let lane = ty(self.ctx, xt.lane_type()).unwrap();
            let n = LLVMBuildZExtOrBitCast(self.b, n, lane, NO_NAME);
            let n = LLVMBuildTrunc(self.b, n, lane, NO_NAME);
            let n = LLVMBuildAnd(
                self.b,
                n,
                LLVMConstInt(lane, xt.lane_bits() as u64 - 1, 0),
                NO_NAME,
            );
            if xt.is_vector() {
                self.splat(n, LLVMTypeOf(x))
            } else {
                n
            }
        }
    }

    unsafe fn splat(&self, x: LLVMValueRef, vt: LLVMTypeRef) -> LLVMValueRef {
        unsafe {
            let i32t = LLVMInt32TypeInContext(self.ctx);
            let v = LLVMBuildInsertElement(
                self.b,
                LLVMGetPoison(vt),
                x,
                LLVMConstInt(i32t, 0, 0),
                NO_NAME,
            );
            let n = LLVMGetVectorSize(vt);
            let mask = LLVMConstNull(LLVMVectorType(i32t, n));
            LLVMBuildShuffleVector(self.b, v, LLVMGetPoison(vt), mask, NO_NAME)
        }
    }

    unsafe fn inst(&mut self, inst: cranelift_codegen::ir::Inst) -> Option<()> {
        unsafe {
            let dfg = &self.f.dfg;
            let data = dfg.insts[inst];
            let op = data.opcode();
            let args: Vec<Value> = dfg.inst_args(inst).to_vec();
            let a = |i: usize| self.v(args[i]);
            let result = dfg.inst_results(inst).first().copied();
            let rt = result.map(|r| dfg.value_type(r));
            let lt = match rt {
                Some(t) => Some(ty(self.ctx, t)?),
                None => None,
            };
            let b = self.b;
            let i8t = LLVMInt8TypeInContext(self.ctx);
            let truthy = |c: LLVMValueRef| -> LLVMValueRef {
                let z = LLVMConstNull(LLVMTypeOf(c));
                LLVMBuildICmp(b, LLVMIntPredicate::LLVMIntNE, c, z, NO_NAME)
            };
            let flag = |c: LLVMValueRef| -> LLVMValueRef {
                if rt.is_some_and(|t| t.is_vector()) {
                    LLVMBuildSExt(b, c, lt.unwrap(), NO_NAME)
                } else {
                    LLVMBuildZExt(b, c, lt.unwrap_or(i8t), NO_NAME)
                }
            };
            let v = match (op, data) {
                (Opcode::Iconst, InstructionData::UnaryImm { imm, .. }) => {
                    if rt? == types::I128 {
                        return self.unsupported(op);
                    }
                    LLVMConstInt(lt?, imm.bits() as u64, 0)
                }
                (Opcode::F32const, InstructionData::UnaryIeee32 { imm, .. }) => {
                    let bits = LLVMConstInt(LLVMInt32TypeInContext(self.ctx), imm.bits() as u64, 0);
                    LLVMBuildBitCast(b, bits, lt?, NO_NAME)
                }
                (Opcode::F64const, InstructionData::UnaryIeee64 { imm, .. }) => {
                    let bits = LLVMConstInt(LLVMInt64TypeInContext(self.ctx), imm.bits(), 0);
                    LLVMBuildBitCast(b, bits, lt?, NO_NAME)
                }
                (
                    Opcode::Vconst,
                    InstructionData::UnaryConst {
                        constant_handle, ..
                    },
                ) => {
                    let bytes = dfg.constants.get(constant_handle).as_slice();
                    let mut lanes: Vec<_> = bytes
                        .iter()
                        .map(|&x| LLVMConstInt(i8t, x as u64, 0))
                        .collect();
                    let c = LLVMConstVector(lanes.as_mut_ptr(), lanes.len() as u32);
                    LLVMBuildBitCast(b, c, lt?, NO_NAME)
                }
                (Opcode::Iadd, _) => LLVMBuildAdd(b, a(0)?, a(1)?, NO_NAME),
                (Opcode::Isub, _) => LLVMBuildSub(b, a(0)?, a(1)?, NO_NAME),
                (Opcode::Imul, _) => LLVMBuildMul(b, a(0)?, a(1)?, NO_NAME),
                (Opcode::Udiv, _) => LLVMBuildUDiv(b, a(0)?, a(1)?, NO_NAME),
                (Opcode::Sdiv, _) => LLVMBuildSDiv(b, a(0)?, a(1)?, NO_NAME),
                (Opcode::Band, _) => LLVMBuildAnd(b, a(0)?, a(1)?, NO_NAME),
                (Opcode::Bor, _) => LLVMBuildOr(b, a(0)?, a(1)?, NO_NAME),
                (Opcode::Bxor, _) => LLVMBuildXor(b, a(0)?, a(1)?, NO_NAME),
                (Opcode::Bnot, _) => LLVMBuildNot(b, a(0)?, NO_NAME),
                (Opcode::Ineg, _) => LLVMBuildNeg(b, a(0)?, NO_NAME),
                (Opcode::Umulhi | Opcode::Smulhi, _) => {
                    let t = rt?;
                    if t.is_vector() {
                        return self.unsupported(op);
                    }
                    let wide = LLVMIntTypeInContext(self.ctx, t.bits() * 2);
                    let ext = |x| {
                        if op == Opcode::Umulhi {
                            LLVMBuildZExt(b, x, wide, NO_NAME)
                        } else {
                            LLVMBuildSExt(b, x, wide, NO_NAME)
                        }
                    };
                    let p = LLVMBuildMul(b, ext(a(0)?), ext(a(1)?), NO_NAME);
                    let p = LLVMBuildLShr(b, p, LLVMConstInt(wide, t.bits() as u64, 0), NO_NAME);
                    LLVMBuildTrunc(b, p, lt?, NO_NAME)
                }
                (Opcode::Ishl | Opcode::Ushr | Opcode::Sshr | Opcode::Rotr | Opcode::Rotl, _) => {
                    let x = a(0)?;
                    let n = self.amount(x, rt?, a(1)?);
                    match op {
                        Opcode::Ishl => LLVMBuildShl(b, x, n, NO_NAME),
                        Opcode::Ushr => LLVMBuildLShr(b, x, n, NO_NAME),
                        Opcode::Sshr => LLVMBuildAShr(b, x, n, NO_NAME),
                        Opcode::Rotr => self.intrinsic("llvm.fshr", &[lt?], &[x, x, n]),
                        _ => self.intrinsic("llvm.fshl", &[lt?], &[x, x, n]),
                    }
                }
                (Opcode::Icmp, InstructionData::IntCompare { cond, .. }) => {
                    flag(LLVMBuildICmp(b, int_cc(cond), a(0)?, a(1)?, NO_NAME))
                }
                (Opcode::Fcmp, InstructionData::FloatCompare { cond, .. }) => {
                    flag(LLVMBuildFCmp(b, float_cc(cond), a(0)?, a(1)?, NO_NAME))
                }
                (Opcode::Select, _) => {
                    if dfg.value_type(args[0]).is_vector() {
                        return self.unsupported(op);
                    }
                    LLVMBuildSelect(b, truthy(a(0)?), a(1)?, a(2)?, NO_NAME)
                }
                (Opcode::Ireduce, _) => LLVMBuildTrunc(b, a(0)?, lt?, NO_NAME),
                (Opcode::Uextend, _) => LLVMBuildZExt(b, a(0)?, lt?, NO_NAME),
                (Opcode::Sextend, _) => LLVMBuildSExt(b, a(0)?, lt?, NO_NAME),
                (Opcode::Bitcast, _) => LLVMBuildBitCast(b, a(0)?, lt?, NO_NAME),
                (Opcode::Bswap, _) => self.intrinsic("llvm.bswap", &[lt?], &[a(0)?]),
                (Opcode::Bitrev, _) => self.intrinsic("llvm.bitreverse", &[lt?], &[a(0)?]),
                (Opcode::Popcnt, _) => self.intrinsic("llvm.ctpop", &[lt?], &[a(0)?]),
                (Opcode::Clz | Opcode::Cls, _) => {
                    let x = a(0)?;
                    let no = LLVMConstInt(LLVMInt1TypeInContext(self.ctx), 0, 0);
                    if op == Opcode::Clz {
                        self.intrinsic("llvm.ctlz", &[lt?], &[x, no])
                    } else {
                        // Leading bits equal to the sign, not counting the sign itself.
                        let one = LLVMConstInt(lt?, 1, 0);
                        let s = LLVMBuildXor(b, x, LLVMBuildAShr(b, x, one, NO_NAME), NO_NAME);
                        let n = self.intrinsic("llvm.ctlz", &[lt?], &[s, no]);
                        LLVMBuildSub(b, n, one, NO_NAME)
                    }
                }
                (Opcode::Load, InstructionData::Load { arg, offset, .. }) => {
                    let p = self.address(arg, offset.into())?;
                    let as_ty = match self.load_as.get(&result?) {
                        Some(&t) => ty(self.ctx, t)?,
                        None => lt?,
                    };
                    let l = LLVMBuildLoad2(b, as_ty, p, NO_NAME);
                    LLVMSetAlignment(l, 1);
                    LLVMBuildBitCast(b, l, lt?, NO_NAME)
                }
                (
                    Opcode::Store,
                    InstructionData::Store {
                        args: [x, addr],
                        offset,
                        ..
                    },
                ) => {
                    let p = self.address(addr, offset.into())?;
                    let s = LLVMBuildStore(b, self.v(x)?, p);
                    LLVMSetAlignment(s, 1);
                    return Some(());
                }
                (Opcode::Fneg, _) => LLVMBuildFNeg(b, a(0)?, NO_NAME),
                (Opcode::Fadd, _) => LLVMBuildFAdd(b, a(0)?, a(1)?, NO_NAME),
                (Opcode::Fsub, _) => LLVMBuildFSub(b, a(0)?, a(1)?, NO_NAME),
                (Opcode::Fmul, _) => LLVMBuildFMul(b, a(0)?, a(1)?, NO_NAME),
                (Opcode::Fdiv, _) => LLVMBuildFDiv(b, a(0)?, a(1)?, NO_NAME),
                (Opcode::Fma, _) => self.intrinsic("llvm.fma", &[lt?], &[a(0)?, a(1)?, a(2)?]),
                (Opcode::FcvtFromUint, _) => LLVMBuildUIToFP(b, a(0)?, lt?, NO_NAME),
                (Opcode::FcvtFromSint, _) => LLVMBuildSIToFP(b, a(0)?, lt?, NO_NAME),
                (Opcode::Splat, _) => self.splat(a(0)?, lt?),
                (Opcode::ScalarToVector, _) => {
                    let i32t = LLVMInt32TypeInContext(self.ctx);
                    LLVMBuildInsertElement(
                        b,
                        LLVMConstNull(lt?),
                        a(0)?,
                        LLVMConstInt(i32t, 0, 0),
                        NO_NAME,
                    )
                }
                (Opcode::Extractlane, InstructionData::BinaryImm8 { imm, .. }) => {
                    let i32t = LLVMInt32TypeInContext(self.ctx);
                    LLVMBuildExtractElement(b, a(0)?, LLVMConstInt(i32t, imm as u64, 0), NO_NAME)
                }
                (Opcode::Shuffle, InstructionData::Shuffle { imm, .. }) => {
                    let i32t = LLVMInt32TypeInContext(self.ctx);
                    let mask = dfg.immediates.get(imm)?.as_slice();
                    let mut lanes: Vec<_> = mask
                        .iter()
                        .map(|&m| LLVMConstInt(i32t, m as u64, 0))
                        .collect();
                    let mask = LLVMConstVector(lanes.as_mut_ptr(), lanes.len() as u32);
                    let bytes = LLVMVectorType(i8t, 16);
                    let x = LLVMBuildBitCast(b, a(0)?, bytes, NO_NAME);
                    let y = LLVMBuildBitCast(b, a(1)?, bytes, NO_NAME);
                    let r = LLVMBuildShuffleVector(b, x, y, mask, NO_NAME);
                    LLVMBuildBitCast(b, r, lt?, NO_NAME)
                }
                (Opcode::VanyTrue, _) => {
                    let x = a(0)?;
                    let any = self.intrinsic(
                        "llvm.vector.reduce.or",
                        &[LLVMTypeOf(truthy(x))],
                        &[truthy(x)],
                    );
                    LLVMBuildZExt(b, any, lt?, NO_NAME)
                }
                (
                    Opcode::AtomicRmw,
                    InstructionData::AtomicRmw {
                        op: rmw,
                        args: [p, x],
                        ..
                    },
                ) => {
                    let p = self.address(p, 0)?;
                    LLVMBuildAtomicRMW(
                        b,
                        rmw_op(rmw)?,
                        p,
                        self.v(x)?,
                        LLVMAtomicOrdering::LLVMAtomicOrderingSequentiallyConsistent,
                        0,
                    )
                }
                (Opcode::Fence, _) => {
                    LLVMBuildFence(
                        b,
                        LLVMAtomicOrdering::LLVMAtomicOrderingSequentiallyConsistent,
                        0,
                        NO_NAME,
                    );
                    return Some(());
                }
                (Opcode::CallIndirect, InstructionData::CallIndirect { sig_ref, .. }) => {
                    let sig = &dfg.signatures[sig_ref];
                    let mut params = Vec::new();
                    for p in &sig.params {
                        params.push(ty(self.ctx, p.value_type)?);
                    }
                    let ret = match sig.returns.as_slice() {
                        [] => LLVMVoidTypeInContext(self.ctx),
                        [r] => ty(self.ctx, r.value_type)?,
                        _ => return self.unsupported(op),
                    };
                    let fnty = LLVMFunctionType(ret, params.as_mut_ptr(), params.len() as u32, 0);
                    let callee =
                        LLVMBuildIntToPtr(b, a(0)?, LLVMPointerTypeInContext(self.ctx, 0), NO_NAME);
                    let mut call_args = Vec::new();
                    for i in 1..args.len() {
                        call_args.push(a(i)?);
                    }
                    let c = LLVMBuildCall2(
                        b,
                        fnty,
                        callee,
                        call_args.as_mut_ptr(),
                        call_args.len() as u32,
                        NO_NAME,
                    );
                    if result.is_none() {
                        return Some(());
                    }
                    c
                }
                (Opcode::Jump, InstructionData::Jump { destination, .. }) => {
                    let bb = self.jump(destination)?;
                    LLVMBuildBr(b, bb);
                    return Some(());
                }
                (
                    Opcode::Brif,
                    InstructionData::Brif {
                        arg,
                        blocks: [yes, no],
                        ..
                    },
                ) => {
                    let c = truthy(self.v(arg)?);
                    let yes = self.jump(yes)?;
                    let no = self.jump(no)?;
                    LLVMBuildCondBr(b, c, yes, no);
                    return Some(());
                }
                (Opcode::BrTable, InstructionData::BranchTable { arg, table, .. }) => {
                    let jt = &dfg.jump_tables[table];
                    let x = self.v(arg)?;
                    let xt = LLVMTypeOf(x);
                    let default = self.jump(jt.default_block())?;
                    let entries = jt.as_slice().to_vec();
                    let sw = LLVMBuildSwitch(b, x, default, entries.len() as u32);
                    for (i, e) in entries.into_iter().enumerate() {
                        let bb = self.jump(e)?;
                        LLVMAddCase(sw, LLVMConstInt(xt, i as u64, 0), bb);
                    }
                    return Some(());
                }
                (Opcode::Trap, _) => {
                    self.intrinsic("llvm.trap", &[], &[]);
                    LLVMBuildUnreachable(b);
                    return Some(());
                }
                (Opcode::Return, _) => {
                    if !args.is_empty() {
                        return self.unsupported(op);
                    }
                    LLVMBuildRetVoid(b);
                    return Some(());
                }
                _ => return self.unsupported(op),
            };
            self.values.insert(result?, v);
            Some(())
        }
    }

    fn unsupported(&self, op: Opcode) -> Option<()> {
        stat(&format!("{op}"));
        None
    }
}

/// Vector loads bitcast to exactly one other vector type.
fn load_types(f: &Function) -> HashMap<Value, Type> {
    let mut seen: HashMap<Value, Option<Type>> = HashMap::new();
    for block in f.layout.blocks() {
        for inst in f.layout.block_insts(block) {
            if f.dfg.insts[inst].opcode() != Opcode::Bitcast {
                continue;
            }
            let x = f.dfg.resolve_aliases(f.dfg.inst_args(inst)[0]);
            let to = f.dfg.value_type(f.dfg.first_result(inst));
            let loaded = f
                .dfg
                .value_def(x)
                .inst()
                .is_some_and(|i| f.dfg.insts[i].opcode() == Opcode::Load);
            if loaded && to.is_vector() && f.dfg.value_type(x).is_vector() {
                seen.entry(x)
                    .and_modify(|t| {
                        if *t != Some(to) {
                            *t = None
                        }
                    })
                    .or_insert(Some(to));
            }
        }
    }
    seen.into_iter()
        .filter_map(|(v, t)| Some((v, t?)))
        .collect()
}

fn ty(ctx: LLVMContextRef, t: Type) -> Option<LLVMTypeRef> {
    unsafe {
        let lane = match t.lane_type() {
            types::I8 => LLVMInt8TypeInContext(ctx),
            types::I16 => LLVMInt16TypeInContext(ctx),
            types::I32 => LLVMInt32TypeInContext(ctx),
            types::I64 => LLVMInt64TypeInContext(ctx),
            types::I128 => LLVMInt128TypeInContext(ctx),
            types::F32 => LLVMFloatTypeInContext(ctx),
            types::F64 => LLVMDoubleTypeInContext(ctx),
            _ => return None,
        };
        Some(if t.is_vector() {
            LLVMVectorType(lane, t.lane_count())
        } else {
            lane
        })
    }
}

fn int_cc(c: IntCC) -> LLVMIntPredicate {
    use LLVMIntPredicate::*;
    match c {
        IntCC::Equal => LLVMIntEQ,
        IntCC::NotEqual => LLVMIntNE,
        IntCC::SignedLessThan => LLVMIntSLT,
        IntCC::SignedGreaterThanOrEqual => LLVMIntSGE,
        IntCC::SignedGreaterThan => LLVMIntSGT,
        IntCC::SignedLessThanOrEqual => LLVMIntSLE,
        IntCC::UnsignedLessThan => LLVMIntULT,
        IntCC::UnsignedGreaterThanOrEqual => LLVMIntUGE,
        IntCC::UnsignedGreaterThan => LLVMIntUGT,
        IntCC::UnsignedLessThanOrEqual => LLVMIntULE,
    }
}

fn float_cc(c: FloatCC) -> LLVMRealPredicate {
    use LLVMRealPredicate::*;
    match c {
        FloatCC::Ordered => LLVMRealORD,
        FloatCC::Unordered => LLVMRealUNO,
        FloatCC::Equal => LLVMRealOEQ,
        FloatCC::NotEqual => LLVMRealUNE,
        FloatCC::OrderedNotEqual => LLVMRealONE,
        FloatCC::UnorderedOrEqual => LLVMRealUEQ,
        FloatCC::LessThan => LLVMRealOLT,
        FloatCC::LessThanOrEqual => LLVMRealOLE,
        FloatCC::GreaterThan => LLVMRealOGT,
        FloatCC::GreaterThanOrEqual => LLVMRealOGE,
        FloatCC::UnorderedOrLessThan => LLVMRealULT,
        FloatCC::UnorderedOrLessThanOrEqual => LLVMRealULE,
        FloatCC::UnorderedOrGreaterThan => LLVMRealUGT,
        FloatCC::UnorderedOrGreaterThanOrEqual => LLVMRealUGE,
    }
}

fn rmw_op(op: AtomicRmwOp) -> Option<LLVMAtomicRMWBinOp> {
    use LLVMAtomicRMWBinOp::*;
    Some(match op {
        AtomicRmwOp::Add => LLVMAtomicRMWBinOpAdd,
        AtomicRmwOp::Sub => LLVMAtomicRMWBinOpSub,
        AtomicRmwOp::And => LLVMAtomicRMWBinOpAnd,
        AtomicRmwOp::Nand => LLVMAtomicRMWBinOpNand,
        AtomicRmwOp::Or => LLVMAtomicRMWBinOpOr,
        AtomicRmwOp::Xor => LLVMAtomicRMWBinOpXor,
        AtomicRmwOp::Xchg => LLVMAtomicRMWBinOpXchg,
        AtomicRmwOp::Umin => LLVMAtomicRMWBinOpUMin,
        AtomicRmwOp::Umax => LLVMAtomicRMWBinOpUMax,
        AtomicRmwOp::Smin => LLVMAtomicRMWBinOpMin,
        AtomicRmwOp::Smax => LLVMAtomicRMWBinOpMax,
    })
}
