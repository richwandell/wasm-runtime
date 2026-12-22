//! A baseline compiler from `Op`s to x86-64. Each op becomes a few instructions
//! that work directly on the frame slots in memory; there is no register
//! allocation or optimisation.
//!
//! Integer arithmetic, control flow, calls, globals, loads and stores are
//! handled so far (of the bit counting ops, only `clz`). A function is compiled if all of its ops are supported;
//! everything else stays in the interpreter.
//!
//! Compiled functions call each other directly. For any other call (to an
//! interpreted, imported or host function, or through a table) compiled code
//! *suspends*: it saves its stack pointer and returns to the run loop, which
//! makes the call and then resumes it. No Rust code ever runs on the native
//! stack, and calls between the two engines do not recurse.
//!
//! Register use in generated code: `rbx` points at the current frame, `r14`
//! counts the calls still allowed, `r15` points to the `Env`, `r12` and
//! `r13` are the address and length of linear memory, `rbp` points to a table of
//! global addresses, and `eax` returns a status (0, or a trap).
//!
//! Memory cannot move while native code runs: `memory.grow` is not compiled, and
//! memory is looked up again on every resume.

mod asm;

use std::collections::HashMap;
use std::rc::Rc;

use memmap2::{Mmap, MmapMut};

use crate::compile::{Branch, CompiledFunc, Op};
use crate::error::Trap;
use asm::{Asm, Cond, Reg};

const UNREACHABLE: u32 = 1;
const EXHAUSTED: u32 = 2;
const OUT_OF_BOUNDS: u32 = 3;
/// Not a trap: compiled code has suspended to have a call made.
const CALL_OUT: u32 = 4;
const DIVIDE_BY_ZERO: u32 = 5;
const INTEGER_OVERFLOW: u32 = 6;

const DIRECT: u32 = 0;
const INDIRECT: u32 = 1;

/// Native stack. Each level of calls takes at most 64 bytes and the depth limit
/// is 50 000.
const NATIVE_STACK: usize = 4 << 20;
/// Keeps frames and displacements small; larger functions are interpreted.
const MAX_FRAME: usize = 1 << 16;
const MAX_LOCALS: usize = 256;

/// What native code and the run loop tell each other. The offsets below are
/// used by the generated code.
#[repr(C)]
struct Env {
    memory: *mut u8,
    memory_len: u64,
    globals: *const *mut u64,
    values_end: *const u64,
    calls_left: u64,
    /// The Rust stack, while native code runs.
    host_sp: usize,
    /// The native stack, while native code is suspended.
    resume_sp: usize,
    // The call being asked for.
    args: *mut u64,
    kind: u32,
    /// Function index if `DIRECT`, type index if `INDIRECT`.
    index: u32,
    table: u32,
    element: u32,
}

const ENV_VALUES_END: u8 = 24;
const ENV_ARGS: u8 = 56;
const ENV_KIND: u8 = 64;
const ENV_INDEX: u8 = 68;
const ENV_TABLE: u8 = 72;
const ENV_ELEMENT: u8 = 76;

/// `(frame, env, function, native_stack_top) -> status`
type Enter = unsafe extern "sysv64" fn(*mut u64, *mut Env, *const u8, usize) -> u32;
/// `(env) -> status`
type Resume = unsafe extern "sysv64" fn(*mut Env) -> u32;

/// Sets up the registers, switches to the native stack and calls the function.
const ENTER: &[u8] = &[
    0x53, // push rbx
    0x55, // push rbp
    0x41, 0x54, // push r12
    0x41, 0x55, // push r13
    0x41, 0x56, // push r14
    0x41, 0x57, // push r15
    0x49, 0x89, 0xF7, // mov r15, rsi
    0x49, 0x89, 0x67, 0x28, // mov [r15 + host_sp], rsp
    0x48, 0x89, 0xCC, // mov rsp, rcx
    0x4D, 0x8B, 0x27, // mov r12, [r15]
    0x4D, 0x8B, 0x6F, 0x08, // mov r13, [r15 + 8]
    0x49, 0x8B, 0x6F, 0x10, // mov rbp, [r15 + 16]
    0x4D, 0x8B, 0x77, 0x20, // mov r14, [r15 + calls_left]
    0xFF, 0xD2, // call rdx
];

/// Follows `ENTER`: goes back to the Rust stack and returns `eax`.
const LEAVE: &[u8] = &[
    0x49, 0x8B, 0x67, 0x28, // mov rsp, [r15 + host_sp]
    0x41, 0x5F, // pop r15
    0x41, 0x5E, // pop r14
    0x41, 0x5D, // pop r13
    0x41, 0x5C, // pop r12
    0x5D, // pop rbp
    0x5B, // pop rbx
    0xC3, // ret
];

/// Returns from the `call` that reached `SUSPEND`, with `eax` zero.
const RESUME: &[u8] = &[
    0x53, // push rbx
    0x55, // push rbp
    0x41, 0x54, // push r12
    0x41, 0x55, // push r13
    0x41, 0x56, // push r14
    0x41, 0x57, // push r15
    0x49, 0x89, 0xFF, // mov r15, rdi
    0x49, 0x89, 0x67, 0x28, // mov [r15 + host_sp], rsp
    0x49, 0x8B, 0x67, 0x30, // mov rsp, [r15 + resume_sp]
    0x4D, 0x8B, 0x27, // mov r12, [r15]
    0x4D, 0x8B, 0x6F, 0x08, // mov r13, [r15 + 8]
    0x49, 0x8B, 0x6F, 0x10, // mov rbp, [r15 + 16]
    0x41, 0x5E, // pop r14
    0x5B, // pop rbx
    0x31, 0xC0, // xor eax, eax
    0xC3, // ret
];

/// Saves what is live, then leaves with `CALL_OUT`. Followed by a jump to `LEAVE`.
const SUSPEND: &[u8] = &[
    0x53, // push rbx
    0x41, 0x56, // push r14
    0x49, 0x89, 0x67, 0x30, // mov [r15 + resume_sp], rsp
    0x4D, 0x89, 0x77, 0x20, // mov [r15 + calls_left], r14
    0xB8, CALL_OUT as u8, 0, 0, 0, // mov eax, CALL_OUT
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

/// The stack native code runs on, and what it shares with the run loop.
pub(crate) struct Context {
    native: MmapMut,
    /// Addresses of the current instance's globals, rebuilt on every entry.
    globals: Vec<*mut u64>,
    env: Env,
}

/// A call compiled code wants made.
pub(crate) enum Target {
    /// A function index in the caller's module.
    Direct(u32),
    Indirect { type_index: u32, table: u32, element: u32 },
}

/// Compiled code waiting for a call to be made.
pub(crate) struct Suspended {
    code: Rc<Code>,
    /// Also the top of the native stack for anything entered meanwhile.
    pub(crate) stack_pointer: usize,
    calls_left: u64,
}

pub(crate) enum Exit {
    Returned,
    /// Make the call, with its arguments at `args` (an index into the value
    /// stack) and leaving its results there, then `resume`.
    Call { target: Target, args: usize, calls_left: u64, suspended: Suspended },
}

impl Context {
    pub(crate) fn new() -> Result<Context, Trap> {
        let native = MmapMut::map_anon(NATIVE_STACK)
            .map_err(|e| Trap::Host(format!("cannot allocate the native stack: {}", e)))?;
        let env = Env {
            memory: std::ptr::null_mut(),
            memory_len: 0,
            globals: std::ptr::null(),
            values_end: std::ptr::null(),
            calls_left: 0,
            host_sp: 0,
            resume_sp: 0,
            args: std::ptr::null_mut(),
            kind: 0,
            index: 0,
            table: 0,
            element: 0,
        };
        Ok(Context { native, globals: vec![], env })
    }

    fn set_instance(
        &mut self,
        values: &mut [u64],
        memory: &mut [u8],
        globals: &mut dyn Iterator<Item = *mut u64>,
    ) {
        self.globals.clear();
        self.globals.extend(globals);
        self.env.memory = memory.as_mut_ptr();
        self.env.memory_len = memory.len() as u64;
        self.env.globals = self.globals.as_ptr();
        self.env.values_end = values.as_mut_ptr_range().end;
    }

    /// Calls `func`, whose frame starts at `values[base]`. `memory` and
    /// `globals` are those of its instance. `below` is the stack pointer of the
    /// innermost suspended code, if any.
    pub(crate) fn enter(
        &mut self,
        func: &NativeFunc,
        values: &mut [u64],
        base: usize,
        calls_left: u64,
        below: Option<usize>,
        memory: &mut [u8],
        globals: &mut dyn Iterator<Item = *mut u64>,
    ) -> Result<Exit, Trap> {
        self.set_instance(values, memory, globals);
        self.env.calls_left = calls_left;
        let top = below.unwrap_or(self.native.as_mut_ptr() as usize + NATIVE_STACK);
        let frame = values[base..].as_mut_ptr();
        // SAFETY: the code was generated from validated ops. It only touches
        // frame slots, after checking the whole frame fits below `values_end`;
        // memory, after checking each access against its length; and the
        // globals the instance has. Native stack use is bounded by `calls_left`.
        let status = unsafe {
            let start = func.code.memory.as_ptr();
            let enter: Enter = std::mem::transmute(start);
            enter(frame, &mut self.env, start.add(func.offset), top)
        };
        self.exit(status, &func.code, values)
    }

    /// Continues suspended code after its call. Code entered since it
    /// suspended must have returned.
    pub(crate) fn resume(
        &mut self,
        suspended: Suspended,
        values: &mut [u64],
        memory: &mut [u8],
        globals: &mut dyn Iterator<Item = *mut u64>,
    ) -> Result<Exit, Trap> {
        self.set_instance(values, memory, globals);
        self.env.resume_sp = suspended.stack_pointer;
        self.env.calls_left = suspended.calls_left;
        // SAFETY: `stack_pointer` is where this code suspended, and nothing has
        // written above it since. The rest is as for `enter`.
        let status = unsafe {
            let start = suspended.code.memory.as_ptr().add(ENTER.len() + LEAVE.len());
            let resume: Resume = std::mem::transmute(start);
            resume(&mut self.env)
        };
        self.exit(status, &suspended.code, values)
    }

    fn exit(&mut self, status: u32, code: &Rc<Code>, values: &[u64]) -> Result<Exit, Trap> {
        match status {
            0 => Ok(Exit::Returned),
            UNREACHABLE => Err(Trap::Unreachable),
            OUT_OF_BOUNDS => Err(Trap::MemoryOutOfBounds),
            DIVIDE_BY_ZERO => Err(Trap::IntegerDivideByZero),
            INTEGER_OVERFLOW => Err(Trap::IntegerOverflow),
            CALL_OUT => {
                let env = &self.env;
                let target = if env.kind == DIRECT {
                    Target::Direct(env.index)
                } else {
                    Target::Indirect { type_index: env.index, table: env.table, element: env.element }
                };
                Ok(Exit::Call {
                    target,
                    args: (env.args as usize - values.as_ptr() as usize) / 8,
                    calls_left: env.calls_left,
                    suspended: Suspended {
                        code: code.clone(),
                        stack_pointer: env.resume_sp,
                        calls_left: env.calls_left,
                    },
                })
            }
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

    let bodies: Vec<Option<Body>> = funcs.iter().map(|f| translate(f)).collect();

    // The stubs `Context` uses, then the functions.
    let mut asm = Asm::default();
    asm.bytes(ENTER);
    let leave = asm.here();
    asm.bytes(LEAVE);
    asm.bytes(RESUME);
    let suspend = asm.here();
    asm.bytes(SUSPEND);
    let hole = asm.jump();
    asm.patch(hole, leave);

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

    // Resolve the calls. A callee with no machine code here gets a stub that
    // asks the run loop to call it.
    let mut stubs = HashMap::new();
    for (body, offset) in bodies.iter().zip(&offsets) {
        let (body, offset) = match (body, offset) {
            (Some(body), Some(offset)) => (body, *offset),
            _ => continue,
        };
        for &(hole, callee) in &body.calls {
            let compiled = (callee as usize).checked_sub(imported).and_then(|c| offsets[c]);
            let target = compiled.unwrap_or_else(|| {
                *stubs.entry(callee).or_insert_with(|| {
                    let at = asm.here();
                    asm.env_store_rdi(ENV_ARGS);
                    asm.env_constant(ENV_KIND, DIRECT);
                    asm.env_constant(ENV_INDEX, callee);
                    let hole = asm.jump();
                    asm.patch(hole, suspend);
                    at
                })
            });
            asm.patch(offset + hole, target);
        }
        for &hole in &body.suspends {
            asm.patch(offset + hole, suspend);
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
    /// Calls to `SUSPEND`.
    suspends: Vec<usize>,
}

struct Translator {
    asm: Asm,
    calls: Vec<(usize, u32)>,
    suspends: Vec<usize>,
    /// Jumps to another op, by op index.
    jumps: Vec<(usize, u32)>,
    returns: Vec<usize>,
    /// Jumps taken to trap, with the status to return.
    traps: Vec<(usize, u32)>,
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
        suspends: vec![],
        jumps: vec![],
        returns: vec![],
        traps: vec![],
        exits: vec![],
    };

    // push rbx; mov rbx, rdi
    t.asm.bytes(&[0x53, 0x48, 0x89, 0xFB]);
    // sub r14, 1; js exhausted
    t.asm.bytes(&[0x49, 0x83, 0xEE, 0x01]);
    t.trap_if(Cond::Sign, EXHAUSTED);
    // lea rax, [rbx + frame]; cmp rax, [r15 + values_end]; ja exhausted
    t.asm.slot_op(true, &[0x8D], Reg::Rax, f.frame_size as u32);
    t.asm.bytes(&[0x49, 0x3B, 0x47, ENV_VALUES_END]);
    t.trap_if(Cond::Above, EXHAUSTED);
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
    // One stub for each kind of trap the function can raise.
    let mut stubs = HashMap::new();
    for (hole, status) in std::mem::take(&mut t.traps) {
        let stub = match stubs.get(&status) {
            Some(&stub) => stub,
            None => {
                let stub = t.asm.here();
                t.asm.bytes(&[0xB8]); // mov eax, imm32
                t.asm.bytes(&status.to_le_bytes());
                t.exits.push(t.asm.jump());
                stubs.insert(status, stub);
                stub
            }
        };
        t.asm.patch(hole, stub);
    }

    for hole in t.returns {
        t.asm.patch(hole, ok);
    }
    for hole in t.exits {
        t.asm.patch(hole, exit);
    }
    for (hole, op) in t.jumps {
        t.asm.patch(hole, *starts.get(op as usize)?);
    }
    Some(Body { code: t.asm.code, calls: t.calls, suspends: t.suspends })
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

    /// `lea rdi, [rbx + base * 8]`: where a callee's frame starts.
    fn argument_address(&mut self, base: u32) {
        self.asm.bytes(&[0x48, 0x8D, 0xBB]);
        self.asm.bytes(&(base as i32 * 8).to_le_bytes());
    }

    /// After a call: passes any trap on up.
    fn check_status(&mut self) {
        self.asm.bytes(&[0x85, 0xC0]); // test eax, eax
        let trapped = self.asm.jump_if(Cond::NotEqual);
        self.exits.push(trapped);
    }

    /// A jump table of 32 bit offsets from its own start, then the branches.
    fn branch_table(&mut self, index: u32, table: &[Branch]) {
        let last = (table.len() - 1) as u32;
        self.asm.load(false, Reg::Rax, index);
        self.asm.bytes(&[0xB9]); // mov ecx, last
        self.asm.bytes(&last.to_le_bytes());
        self.asm.bytes(&[0x39, 0xC8]); // cmp eax, ecx
        self.asm.bytes(&[0x0F, 0x47, 0xC1]); // cmova eax, ecx
        self.asm.bytes(&[0x48, 0x8D, 0x0D]); // lea rcx, [rip + entries]
        let entries_hole = self.asm.here();
        self.asm.bytes(&[0; 4]);
        self.asm.bytes(&[0x48, 0x63, 0x04, 0x81]); // movsxd rax, [rcx + rax * 4]
        self.asm.bytes(&[0x48, 0x01, 0xC8]); // add rax, rcx
        self.asm.bytes(&[0xFF, 0xE0]); // jmp rax
        let entries = self.asm.here();
        self.asm.patch(entries_hole, entries);
        self.asm.bytes(&vec![0; table.len() * 4]);
        for (i, b) in table.iter().enumerate() {
            let offset = (self.asm.here() - entries) as u32;
            self.asm.code[entries + i * 4..][..4].copy_from_slice(&offset.to_le_bytes());
            self.branch(b);
        }
    }

    fn trap_if(&mut self, cond: Cond, status: u32) {
        let hole = self.asm.jump_if(cond);
        self.traps.push((hole, status));
    }

    /// `div` and `rem`. x86 faults both on division by zero and on the one
    /// signed case that overflows, so both are checked for first.
    fn divide(&mut self, wide: bool, signed: bool, remainder: bool, dst: u32, a: u32, b: u32) {
        self.asm.load(wide, Reg::Rax, a);
        self.asm.load(wide, Reg::Rcx, b);
        self.asm.width(wide);
        self.asm.bytes(&[0x85, 0xC9]); // test ecx, ecx
        self.trap_if(Cond::Equal, DIVIDE_BY_ZERO);

        // Dividing by -1 is where the overflow happens: `MIN / -1` traps, and
        // every remainder is 0.
        let mut done = None;
        if signed {
            self.asm.width(wide);
            self.asm.bytes(&[0x83, 0xF9, 0xFF]); // cmp ecx, -1
            let ordinary = self.asm.jump_if(Cond::NotEqual);
            if remainder {
                self.asm.bytes(&[0x31, 0xD2]); // xor edx, edx
                done = Some(self.asm.jump());
            } else {
                self.asm.width(wide);
                self.asm.bytes(&[0x83, 0xF8, 0x01]); // cmp eax, 1: overflows only for MIN
                self.trap_if(Cond::Overflow, INTEGER_OVERFLOW);
            }
            let here = self.asm.here();
            self.asm.patch(ordinary, here);
            self.asm.width(wide);
            self.asm.bytes(&[0x99]); // cdq / cqo
            self.asm.width(wide);
            self.asm.bytes(&[0xF7, 0xF9]); // idiv ecx
        } else {
            self.asm.bytes(&[0x31, 0xD2]); // xor edx, edx
            self.asm.width(wide);
            self.asm.bytes(&[0xF7, 0xF1]); // div ecx
        }
        if let Some(hole) = done {
            let here = self.asm.here();
            self.asm.patch(hole, here);
        }
        self.asm.store(dst, if remainder { Reg::Rdx } else { Reg::Rax });
    }

    /// `bsr` gives the index of the highest set bit, but nothing for zero, which
    /// is given -1 so that the subtraction yields the width.
    fn leading_zeros(&mut self, wide: bool, dst: u32, a: u32) {
        self.asm.slot_op(wide, &[0x0F, 0xBD], Reg::Rax, a); // bsr
        self.asm.width(wide);
        self.asm.bytes(&[0xC7, 0xC1, 0xFF, 0xFF, 0xFF, 0xFF]); // mov ecx, -1
        self.asm.width(wide);
        self.asm.bytes(&[0x0F, 0x44, 0xC1]); // cmovz eax, ecx
        self.asm.bytes(&[0xB9]); // mov ecx, width - 1
        self.asm.bytes(&(if wide { 63u32 } else { 31 }).to_le_bytes());
        self.asm.width(wide);
        self.asm.bytes(&[0x29, 0xC1]); // sub ecx, eax
        self.asm.store(dst, Reg::Rcx);
    }

    /// Leaves the checked address of a `width` byte access in `rax`.
    fn address(&mut self, slot: u32, offset: u32, width: u8) {
        self.asm.load(false, Reg::Rax, slot);
        self.asm.bytes(&[0xB9]); // mov ecx, offset
        self.asm.bytes(&offset.to_le_bytes());
        self.asm.bytes(&[0x48, 0x01, 0xC8]); // add rax, rcx
        self.asm.bytes(&[0x48, 0x8D, 0x48, width]); // lea rcx, [rax + width]
        self.asm.bytes(&[0x4C, 0x39, 0xE9]); // cmp rcx, r13
        self.trap_if(Cond::Above, OUT_OF_BOUNDS);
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
            Op::BrTable { index, ref table } => self.branch_table(index, table),
            Op::Call { func, base } => {
                self.argument_address(base);
                let hole = self.asm.call();
                self.calls.push((hole, func));
                self.check_status();
            }
            Op::CallIndirect { type_index, table, index, base } => {
                self.argument_address(base);
                self.asm.env_store_rdi(ENV_ARGS);
                self.asm.env_constant(ENV_KIND, INDIRECT);
                self.asm.env_constant(ENV_INDEX, type_index);
                self.asm.env_constant(ENV_TABLE, table);
                self.asm.load(false, Reg::Rax, index);
                self.asm.env_store_eax(ENV_ELEMENT);
                let hole = self.asm.call();
                self.suspends.push(hole);
                self.check_status();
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

            Op::I32DivS { dst, a, b } => self.divide(false, true, false, dst, a, b),
            Op::I32DivU { dst, a, b } => self.divide(false, false, false, dst, a, b),
            Op::I32RemS { dst, a, b } => self.divide(false, true, true, dst, a, b),
            Op::I32RemU { dst, a, b } => self.divide(false, false, true, dst, a, b),
            Op::I64DivS { dst, a, b } => self.divide(true, true, false, dst, a, b),
            Op::I64DivU { dst, a, b } => self.divide(true, false, false, dst, a, b),
            Op::I64RemS { dst, a, b } => self.divide(true, true, true, dst, a, b),
            Op::I64RemU { dst, a, b } => self.divide(true, false, true, dst, a, b),
            Op::I32Clz { dst, a } => self.leading_zeros(false, dst, a),
            Op::I64Clz { dst, a } => self.leading_zeros(true, dst, a),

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
