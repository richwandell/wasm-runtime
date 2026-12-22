//! A baseline compiler from `Op`s to x86-64. Each op becomes a few instructions
//! that work directly on the frame slots in memory; there is no register
//! allocation or optimisation.
//!
//! Integer arithmetic, control flow, direct calls, globals, loads and stores are
//! handled so far. A function is compiled if all of its ops are supported and every function it
//! calls is compiled too; everything else stays in the interpreter.
//!
//! Register use in generated code: `rbx` points at the current frame, `r14`
//! counts the calls still allowed, `r15` is the end of the value stack, `r12` and
//! `r13` are the address and length of linear memory, `rbp` points to a table of
//! global addresses, and `eax` returns a status (0, or a trap).
//!
//! Memory cannot move while native code runs: `memory.grow` is not compiled, and
//! compiled functions only call compiled functions.

mod asm;

use std::rc::Rc;

use memmap2::{Mmap, MmapMut};

use crate::compile::{Branch, CompiledFunc, Op};
use crate::error::Trap;
use asm::{Asm, Cond, Reg};

const UNREACHABLE: u32 = 1;
const EXHAUSTED: u32 = 2;
const OUT_OF_BOUNDS: u32 = 3;

/// Value stack for native code, in slots.
const VALUE_SLOTS: usize = 4 << 20;
/// Native stack. A call takes 16 bytes and the depth limit is 50 000.
const NATIVE_STACK: usize = 2 << 20;
/// Keeps frames and displacements small; larger functions are interpreted.
const MAX_FRAME: usize = 1 << 16;
const MAX_LOCALS: usize = 256;

/// What the running instance's memory and globals look like to native code.
#[repr(C)]
struct Env {
    memory: *mut u8,
    memory_len: u64,
    globals: *const *mut u64,
}

/// `(frame, value_stack_end, calls_left, function, native_stack_top, env) -> status`
type Entry =
    unsafe extern "sysv64" fn(*mut u64, *const u64, u64, *const u8, *mut u8, *const Env) -> u32;

/// Sets up the registers, switches to the private stack and calls the function.
const ENTRY: &[u8] = &[
    0x55, // push rbp
    0x41, 0x54, // push r12
    0x41, 0x55, // push r13
    0x41, 0x56, // push r14
    0x41, 0x57, // push r15
    0x4D, 0x8B, 0x21, // mov r12, [r9]
    0x4D, 0x8B, 0x69, 0x08, // mov r13, [r9 + 8]
    0x49, 0x8B, 0x69, 0x10, // mov rbp, [r9 + 16]
    0x49, 0x89, 0xF7, // mov r15, rsi
    0x49, 0x89, 0xD6, // mov r14, rdx
    0x48, 0x89, 0xE0, // mov rax, rsp
    0x4C, 0x89, 0xC4, // mov rsp, r8
    0x50, // push rax
    0x48, 0x83, 0xEC, 0x08, // sub rsp, 8
    0xFF, 0xD1, // call rcx
    0x48, 0x83, 0xC4, 0x08, // add rsp, 8
    0x5C, // pop rsp
    0x41, 0x5F, // pop r15
    0x41, 0x5E, // pop r14
    0x41, 0x5D, // pop r13
    0x41, 0x5C, // pop r12
    0x5D, // pop rbp
    0xC3, // ret
];

/// The machine code for one module.
pub(crate) struct Code {
    memory: Mmap,
}

/// One compiled function.
#[derive(Clone)]
pub(crate) struct NativeFunc {
    code: Rc<Code>,
    offset: usize,
}

/// The stacks native code runs on.
pub(crate) struct Context {
    values: Vec<u64>,
    native: MmapMut,
    /// Addresses of the current instance's globals, rebuilt on every entry.
    globals: Vec<*mut u64>,
}

impl Context {
    pub(crate) fn new() -> Result<Context, Trap> {
        let native = MmapMut::map_anon(NATIVE_STACK)
            .map_err(|e| Trap::Host(format!("cannot allocate the native stack: {}", e)))?;
        Ok(Context { values: vec![0; VALUE_SLOTS], native, globals: vec![] })
    }

    /// Runs `func` with `args` and returns its first `results` slots. `memory`
    /// and `globals` are those of the function's instance.
    pub(crate) fn call(
        &mut self,
        func: &NativeFunc,
        args: &[u64],
        results: usize,
        calls_left: u64,
        memory: &mut [u8],
        globals: impl Iterator<Item = *mut u64>,
    ) -> Result<&[u64], Trap> {
        self.values[..args.len()].copy_from_slice(args);
        let stack = self.native.as_mut_ptr();
        let frame = self.values.as_mut_ptr();
        self.globals.clear();
        self.globals.extend(globals);
        let env = Env {
            memory: memory.as_mut_ptr(),
            memory_len: memory.len() as u64,
            globals: self.globals.as_ptr(),
        };
        // SAFETY: the code was generated from validated ops. It only touches
        // frame slots, after checking the whole frame fits below `values_end`;
        // memory, after checking each access against its length; and the
        // globals the instance has. Native stack use is bounded by `calls_left`.
        let status = unsafe {
            let base = func.code.memory.as_ptr();
            let entry: Entry = std::mem::transmute(base);
            entry(
                frame,
                frame.add(VALUE_SLOTS),
                calls_left,
                base.add(func.offset),
                stack.add(NATIVE_STACK),
                &env,
            )
        };
        match status {
            0 => Ok(&self.values[..results]),
            UNREACHABLE => Err(Trap::Unreachable),
            OUT_OF_BOUNDS => Err(Trap::MemoryOutOfBounds),
            _ => Err(Trap::CallStackExhausted),
        }
    }
}

/// Compiles what it can. `funcs` are the module's own functions; calls number
/// them after the `imported` ones.
pub(crate) fn compile(funcs: &[Rc<CompiledFunc>], imported: usize) -> Vec<Option<NativeFunc>> {
    let none = || funcs.iter().map(|_| None).collect();
    if !cfg!(target_arch = "x86_64") {
        return none();
    }

    let mut bodies: Vec<Option<Body>> = funcs.iter().map(|f| translate(f)).collect();
    // Drop functions that call something not compiled, until nothing changes.
    loop {
        let drop: Vec<usize> = (0..bodies.len())
            .filter(|&i| {
                bodies[i].as_ref().map_or(false, |b| {
                    b.calls.iter().any(|&(_, callee)| {
                        (callee as usize)
                            .checked_sub(imported)
                            .map_or(true, |c| bodies[c].is_none())
                    })
                })
            })
            .collect();
        if drop.is_empty() {
            break;
        }
        for i in drop {
            bodies[i] = None;
        }
    }

    // Lay the functions out after the entry stub, then resolve the calls.
    let mut asm = Asm::default();
    asm.bytes(ENTRY);
    let offsets: Vec<Option<usize>> = bodies
        .iter()
        .map(|body| {
            body.as_ref().map(|b| {
                let at = asm.here();
                asm.bytes(&b.code);
                at
            })
        })
        .collect();
    for (body, offset) in bodies.iter().zip(&offsets) {
        if let (Some(body), Some(offset)) = (body, offset) {
            for &(hole, callee) in &body.calls {
                if let Some(target) = offsets[callee as usize - imported] {
                    asm.patch(offset + hole, target);
                }
            }
        }
    }

    // Written first and made executable afterwards, so never both at once.
    let memory = MmapMut::map_anon(asm.code.len()).and_then(|mut m| {
        m.copy_from_slice(&asm.code);
        m.make_exec()
    });
    let code = match memory {
        Ok(memory) => Rc::new(Code { memory }),
        Err(_) => return none(),
    };
    offsets
        .into_iter()
        .map(|o| o.map(|offset| NativeFunc { code: code.clone(), offset }))
        .collect()
}

/// One function's machine code, with its calls still unresolved.
struct Body {
    code: Vec<u8>,
    /// (position of the displacement, function index)
    calls: Vec<(usize, u32)>,
}

struct Translator {
    asm: Asm,
    calls: Vec<(usize, u32)>,
    /// Jumps to another op, by op index.
    jumps: Vec<(usize, u32)>,
    returns: Vec<usize>,
    exhausted: Vec<usize>,
    out_of_bounds: Vec<usize>,
    /// Jumps that leave the function with `eax` already holding a status.
    exits: Vec<usize>,
}

/// `None` if the function uses something unsupported.
fn translate(f: &CompiledFunc) -> Option<Body> {
    if f.frame_size > MAX_FRAME || f.locals > MAX_LOCALS {
        return None;
    }
    let mut t = Translator {
        asm: Asm::default(),
        calls: vec![],
        jumps: vec![],
        returns: vec![],
        exhausted: vec![],
        out_of_bounds: vec![],
        exits: vec![],
    };

    // push rbx; mov rbx, rdi
    t.asm.bytes(&[0x53, 0x48, 0x89, 0xFB]);
    // sub r14, 1; js exhausted
    t.asm.bytes(&[0x49, 0x83, 0xEE, 0x01]);
    t.exhausted.push(t.asm.jump_if(Cond::Sign));
    // lea rax, [rbx + frame]; cmp rax, r15; ja exhausted
    t.asm.slot_op(true, &[0x8D], Reg::Rax, f.frame_size as u32);
    t.asm.bytes(&[0x4C, 0x39, 0xF8]);
    t.exhausted.push(t.asm.jump_if(Cond::Above));
    if f.locals > 0 {
        t.asm.bytes(&[0x31, 0xC0]); // xor eax, eax
        for local in f.params..f.params + f.locals {
            t.asm.store(local as u32, Reg::Rax);
        }
    }

    let mut starts = Vec::with_capacity(f.ops.len());
    for op in &f.ops {
        starts.push(t.asm.here());
        t.op(op, f.results)?;
    }

    // Normal exit: add r14, 1; xor eax, eax
    let ok = t.asm.here();
    t.asm.bytes(&[0x49, 0x83, 0xC6, 0x01, 0x31, 0xC0]);
    let exit = t.asm.here();
    t.asm.bytes(&[0x5B, 0xC3]); // pop rbx; ret
    let exhausted = t.asm.here();
    t.asm.bytes(&[0xB8]); // mov eax, imm32
    t.asm.bytes(&EXHAUSTED.to_le_bytes());
    t.exits.push(t.asm.jump());
    let out_of_bounds = t.asm.here();
    t.asm.bytes(&[0xB8]); // mov eax, imm32
    t.asm.bytes(&OUT_OF_BOUNDS.to_le_bytes());
    t.exits.push(t.asm.jump());

    for hole in t.out_of_bounds {
        t.asm.patch(hole, out_of_bounds);
    }
    for hole in t.returns {
        t.asm.patch(hole, ok);
    }
    for hole in t.exhausted {
        t.asm.patch(hole, exhausted);
    }
    for hole in t.exits {
        t.asm.patch(hole, exit);
    }
    for (hole, op) in t.jumps {
        t.asm.patch(hole, *starts.get(op as usize)?);
    }
    Some(Body { code: t.asm.code, calls: t.calls })
}

impl Translator {
    /// `dst = a <op> b`, for x86 instructions of the form `op reg, mem`.
    fn binary(&mut self, wide: bool, opcode: &[u8], dst: u32, a: u32, b: u32) {
        self.asm.load(wide, Reg::Rax, a);
        self.asm.slot_op(wide, opcode, Reg::Rax, b);
        self.asm.store(dst, Reg::Rax);
    }

    /// Shifts and rotates take their count in `cl`. x86 masks it just as wasm does.
    fn shift(&mut self, wide: bool, modrm: u8, dst: u32, a: u32, b: u32) {
        self.asm.load(wide, Reg::Rax, a);
        self.asm.load(wide, Reg::Rcx, b);
        if wide {
            self.asm.bytes(&[0x48]);
        }
        self.asm.bytes(&[0xD3, modrm]);
        self.asm.store(dst, Reg::Rax);
    }

    fn compare(&mut self, wide: bool, cond: Cond, dst: u32, a: u32, b: u32) {
        self.asm.load(wide, Reg::Rax, a);
        self.asm.slot_op(wide, &[0x3B], Reg::Rax, b); // cmp
        self.asm.set(cond);
        self.asm.store(dst, Reg::Rax);
    }

    fn equals_zero(&mut self, wide: bool, dst: u32, a: u32) {
        self.asm.load(wide, Reg::Rax, a);
        if wide {
            self.asm.bytes(&[0x48]);
        }
        self.asm.bytes(&[0x85, 0xC0]); // test
        self.asm.set(Cond::Equal);
        self.asm.store(dst, Reg::Rax);
    }

    fn jump_to(&mut self, target: u32) {
        let hole = self.asm.jump();
        self.jumps.push((hole, target));
    }

    fn jump_to_if(&mut self, cond: Cond, target: u32) {
        let hole = self.asm.jump_if(cond);
        self.jumps.push((hole, target));
    }

    fn branch(&mut self, b: &Branch) {
        // Values only move down, so copying upwards is safe.
        for i in 0..b.keep {
            self.asm.copy(b.dst + i, b.src + i);
        }
        self.jump_to(b.target);
    }

    /// Leaves the checked address of a `width` byte access in `rax`.
    fn address(&mut self, slot: u32, offset: u32, width: u8) {
        self.asm.load(false, Reg::Rax, slot);
        self.asm.bytes(&[0xB9]); // mov ecx, offset
        self.asm.bytes(&offset.to_le_bytes());
        self.asm.bytes(&[0x48, 0x01, 0xC8]); // add rax, rcx
        self.asm.bytes(&[0x48, 0x8D, 0x48, width]); // lea rcx, [rax + width]
        self.asm.bytes(&[0x4C, 0x39, 0xE9]); // cmp rcx, r13
        let hole = self.asm.jump_if(Cond::Above);
        self.out_of_bounds.push(hole);
    }

    /// `instruction` moves from `[r12 + rax]` into `eax` or `rax`.
    fn memory_load(&mut self, dst: u32, address: u32, offset: u32, width: u8, instruction: &[u8]) {
        self.address(address, offset, width);
        self.asm.bytes(instruction);
        self.asm.bytes(&[0x04, 0x04]); // [r12 + rax]
        self.asm.store(dst, Reg::Rax);
    }

    /// `instruction` moves the low part of `rcx` to `[r12 + rax]`.
    fn memory_store(&mut self, address: u32, value: u32, offset: u32, width: u8, instruction: &[u8]) {
        self.address(address, offset, width);
        self.asm.load(true, Reg::Rcx, value);
        self.asm.bytes(instruction);
        self.asm.bytes(&[0x0C, 0x04]); // [r12 + rax]
    }

    /// Puts the address of a global's value in `rax`.
    fn global_address(&mut self, global: u32) {
        self.asm.bytes(&[0x48, 0x8B, 0x85]); // mov rax, [rbp + global * 8]
        self.asm.bytes(&(global as i32 * 8).to_le_bytes());
    }

    fn op(&mut self, op: &Op, results: usize) -> Option<()> {
        use Cond::*;
        const ADD: &[u8] = &[0x03];
        const SUB: &[u8] = &[0x2B];
        const MUL: &[u8] = &[0x0F, 0xAF];
        const AND: &[u8] = &[0x23];
        const OR: &[u8] = &[0x0B];
        const XOR: &[u8] = &[0x33];
        const SHL: u8 = 0xE0;
        const SHR: u8 = 0xE8;
        const SAR: u8 = 0xF8;
        const ROL: u8 = 0xC0;
        const ROR: u8 = 0xC8;

        match *op {
            Op::Copy { dst, src } => self.asm.copy(dst, src),
            Op::Const { dst, value } => self.asm.constant(dst, value),
            Op::Unreachable => {
                self.asm.bytes(&[0xB8]); // mov eax, imm32
                self.asm.bytes(&UNREACHABLE.to_le_bytes());
                let hole = self.asm.jump();
                self.exits.push(hole);
            }
            Op::Jump(target) => self.jump_to(target),
            Op::JumpIfZero { cond, target } => {
                self.asm.test_slot(cond);
                self.jump_to_if(Equal, target);
            }
            Op::JumpIfNonZero { cond, target } => {
                self.asm.test_slot(cond);
                self.jump_to_if(NotEqual, target);
            }
            Op::Br(ref b) => self.branch(b),
            Op::BrIf { cond, branch: ref b } => {
                self.asm.test_slot(cond);
                let skip = self.asm.jump_if(Equal);
                self.branch(b);
                let here = self.asm.here();
                self.asm.patch(skip, here);
            }
            Op::Return { src } => {
                for i in 0..results as u32 {
                    self.asm.copy(i, src + i);
                }
                let hole = self.asm.jump();
                self.returns.push(hole);
            }
            Op::Call { func, base } => {
                self.asm.bytes(&[0x48, 0x8D, 0xBB]); // lea rdi, [rbx + base]
                self.asm.bytes(&(base as i32 * 8).to_le_bytes());
                let hole = self.asm.call();
                self.calls.push((hole, func));
                self.asm.bytes(&[0x85, 0xC0]); // test eax, eax
                let trapped = self.asm.jump_if(NotEqual);
                self.exits.push(trapped);
            }
            Op::Select { dst, a, b, cond } => {
                self.asm.load(true, Reg::Rax, a);
                self.asm.load(true, Reg::Rcx, b);
                self.asm.test_slot(cond);
                self.asm.bytes(&[0x48, 0x0F, 0x44, 0xC1]); // cmovz rax, rcx
                self.asm.store(dst, Reg::Rax);
            }

            Op::GlobalGet { dst, global } => {
                self.global_address(global);
                self.asm.bytes(&[0x48, 0x8B, 0x00]); // mov rax, [rax]
                self.asm.store(dst, Reg::Rax);
            }
            Op::GlobalSet { src, global } => {
                self.global_address(global);
                self.asm.load(true, Reg::Rcx, src);
                self.asm.bytes(&[0x48, 0x89, 0x08]); // mov [rax], rcx
            }

            // Float loads and stores only move bits, so they are included.
            Op::I32Load { dst, address, offset }
            | Op::F32Load { dst, address, offset }
            | Op::I64Load32U { dst, address, offset } => {
                self.memory_load(dst, address, offset, 4, &[0x41, 0x8B])
            }
            Op::I64Load { dst, address, offset } | Op::F64Load { dst, address, offset } => {
                self.memory_load(dst, address, offset, 8, &[0x49, 0x8B])
            }
            Op::I32Load8S { dst, address, offset } => {
                self.memory_load(dst, address, offset, 1, &[0x41, 0x0F, 0xBE])
            }
            Op::I64Load8S { dst, address, offset } => {
                self.memory_load(dst, address, offset, 1, &[0x49, 0x0F, 0xBE])
            }
            Op::I32Load8U { dst, address, offset } | Op::I64Load8U { dst, address, offset } => {
                self.memory_load(dst, address, offset, 1, &[0x41, 0x0F, 0xB6])
            }
            Op::I32Load16S { dst, address, offset } => {
                self.memory_load(dst, address, offset, 2, &[0x41, 0x0F, 0xBF])
            }
            Op::I64Load16S { dst, address, offset } => {
                self.memory_load(dst, address, offset, 2, &[0x49, 0x0F, 0xBF])
            }
            Op::I32Load16U { dst, address, offset } | Op::I64Load16U { dst, address, offset } => {
                self.memory_load(dst, address, offset, 2, &[0x41, 0x0F, 0xB7])
            }
            Op::I64Load32S { dst, address, offset } => {
                self.memory_load(dst, address, offset, 4, &[0x49, 0x63])
            }
            Op::I32Store8 { address, value, offset } | Op::I64Store8 { address, value, offset } => {
                self.memory_store(address, value, offset, 1, &[0x41, 0x88])
            }
            Op::I32Store16 { address, value, offset }
            | Op::I64Store16 { address, value, offset } => {
                self.memory_store(address, value, offset, 2, &[0x66, 0x41, 0x89])
            }
            Op::I32Store { address, value, offset }
            | Op::F32Store { address, value, offset }
            | Op::I64Store32 { address, value, offset } => {
                self.memory_store(address, value, offset, 4, &[0x41, 0x89])
            }
            Op::I64Store { address, value, offset } | Op::F64Store { address, value, offset } => {
                self.memory_store(address, value, offset, 8, &[0x49, 0x89])
            }

            Op::I32Add { dst, a, b } => self.binary(false, ADD, dst, a, b),
            Op::I32Sub { dst, a, b } => self.binary(false, SUB, dst, a, b),
            Op::I32Mul { dst, a, b } => self.binary(false, MUL, dst, a, b),
            Op::I32And { dst, a, b } => self.binary(false, AND, dst, a, b),
            Op::I32Or { dst, a, b } => self.binary(false, OR, dst, a, b),
            Op::I32Xor { dst, a, b } => self.binary(false, XOR, dst, a, b),
            Op::I64Add { dst, a, b } => self.binary(true, ADD, dst, a, b),
            Op::I64Sub { dst, a, b } => self.binary(true, SUB, dst, a, b),
            Op::I64Mul { dst, a, b } => self.binary(true, MUL, dst, a, b),
            Op::I64And { dst, a, b } => self.binary(true, AND, dst, a, b),
            Op::I64Or { dst, a, b } => self.binary(true, OR, dst, a, b),
            Op::I64Xor { dst, a, b } => self.binary(true, XOR, dst, a, b),

            Op::I32Shl { dst, a, b } => self.shift(false, SHL, dst, a, b),
            Op::I32ShrU { dst, a, b } => self.shift(false, SHR, dst, a, b),
            Op::I32ShrS { dst, a, b } => self.shift(false, SAR, dst, a, b),
            Op::I32Rotl { dst, a, b } => self.shift(false, ROL, dst, a, b),
            Op::I32Rotr { dst, a, b } => self.shift(false, ROR, dst, a, b),
            Op::I64Shl { dst, a, b } => self.shift(true, SHL, dst, a, b),
            Op::I64ShrU { dst, a, b } => self.shift(true, SHR, dst, a, b),
            Op::I64ShrS { dst, a, b } => self.shift(true, SAR, dst, a, b),
            Op::I64Rotl { dst, a, b } => self.shift(true, ROL, dst, a, b),
            Op::I64Rotr { dst, a, b } => self.shift(true, ROR, dst, a, b),

            Op::I32Eqz { dst, a } => self.equals_zero(false, dst, a),
            Op::I64Eqz { dst, a } => self.equals_zero(true, dst, a),
            Op::I32Eq { dst, a, b } => self.compare(false, Equal, dst, a, b),
            Op::I32Ne { dst, a, b } => self.compare(false, NotEqual, dst, a, b),
            Op::I32LtS { dst, a, b } => self.compare(false, Less, dst, a, b),
            Op::I32LtU { dst, a, b } => self.compare(false, Below, dst, a, b),
            Op::I32GtS { dst, a, b } => self.compare(false, Greater, dst, a, b),
            Op::I32GtU { dst, a, b } => self.compare(false, Above, dst, a, b),
            Op::I32LeS { dst, a, b } => self.compare(false, LessEqual, dst, a, b),
            Op::I32LeU { dst, a, b } => self.compare(false, BelowEqual, dst, a, b),
            Op::I32GeS { dst, a, b } => self.compare(false, GreaterEqual, dst, a, b),
            Op::I32GeU { dst, a, b } => self.compare(false, AboveEqual, dst, a, b),
            Op::I64Eq { dst, a, b } => self.compare(true, Equal, dst, a, b),
            Op::I64Ne { dst, a, b } => self.compare(true, NotEqual, dst, a, b),
            Op::I64LtS { dst, a, b } => self.compare(true, Less, dst, a, b),
            Op::I64LtU { dst, a, b } => self.compare(true, Below, dst, a, b),
            Op::I64GtS { dst, a, b } => self.compare(true, Greater, dst, a, b),
            Op::I64GtU { dst, a, b } => self.compare(true, Above, dst, a, b),
            Op::I64LeS { dst, a, b } => self.compare(true, LessEqual, dst, a, b),
            Op::I64LeU { dst, a, b } => self.compare(true, BelowEqual, dst, a, b),
            Op::I64GeS { dst, a, b } => self.compare(true, GreaterEqual, dst, a, b),
            Op::I64GeU { dst, a, b } => self.compare(true, AboveEqual, dst, a, b),

            Op::I32WrapI64 { dst, a } | Op::I64ExtendI32U { dst, a } => {
                self.asm.load(false, Reg::Rax, a);
                self.asm.store(dst, Reg::Rax);
            }
            Op::I64ExtendI32S { dst, a } => {
                self.asm.slot_op(true, &[0x63], Reg::Rax, a); // movsxd
                self.asm.store(dst, Reg::Rax);
            }
            _ => return None,
        }
        Some(())
    }
}
