//! Runs the `Op`s produced by validation. Each call has a window of the value
//! stack as its registers. Calls use an explicit
//! frame stack, so deeply recursive programs cannot overflow the host stack.

use std::rc::Rc;

use super::{Caller, FuncKind, MemoryInst, Store, Value};
use crate::error::Trap;
use crate::jit;
use crate::numeric::{exec, for_each_op};
use crate::compile::{Branch, CompiledFunc, Op};

const MAX_CALL_DEPTH: usize = 50_000;
const MAX_STACK_SLOTS: usize = 4 << 20;

struct Frame {
    code: Rc<CompiledFunc>,
    instance: usize,
    pc: usize,
    /// Stack index of the first parameter.
    base: usize,
}

/// Expands to the interpreter's `match`: the arms written out in `run`, plus
/// one for every instruction in the tables.
macro_rules! dispatch {
    (
        ($op:expr, $regs:ident, $memory:expr) { $($pattern:pat => $arm:expr,)* }
        numeric { $($code:literal $name:ident ($($arg:ident : $at:ty),+) -> $rt:ty $body:block)* }
        load { $($lcode:literal $load:ident $lty:ident : $lmem:ty => $value:ty)* }
        store { $($scode:literal $store:ident $sty:ident : $smem:ty)* }
    ) => {
        match $op {
            $($pattern => $arm,)*
            $(Op::$name { dst, $($arg),+ } => exec::$name($regs, *dst, $(*$arg),+)?,)*
            $(Op::$load { dst, address, offset } => exec::$load($regs, $memory, *dst, *address, *offset)?,)*
            $(Op::$store { address, value, offset } => exec::$store($regs, $memory, *address, *value, *offset)?,)*
        }
    };
}

/// Start of a bulk operation range, if `at..at + len` fits in `size`.
fn range(at: u32, len: u32, size: usize, trap: Trap) -> Result<std::ops::Range<usize>, Trap> {
    let end = at as u64 + len as u64;
    if end > size as u64 {
        Err(trap)
    } else {
        Ok(at as usize..end as usize)
    }
}

fn branch(regs: &mut [u64], frame: &mut Frame, b: Branch) {
    let from = b.src as usize;
    regs.copy_within(from..from + b.keep as usize, b.dst as usize);
    frame.pc = b.target as usize;
}

/// The three operands of a bulk instruction.
fn operands(regs: &[u64], at: u32) -> (u32, u64, u32) {
    let at = at as usize;
    (regs[at] as u32, regs[at + 1], regs[at + 2] as u32)
}

impl Store {
    /// Enters `func`, whose arguments start at stack index `base`. Wasm
    /// functions push a frame; host functions run to completion, leaving their
    /// results at `base`.
    fn call(
        &mut self,
        func: usize,
        base: usize,
        caller: Option<usize>,
        depth: usize,
        stack: &mut Vec<u64>,
    ) -> Result<Option<Frame>, Trap> {
        let f = &self.funcs[func];
        match &f.kind {
            FuncKind::Wasm { instance, code, native: Some(native) } => {
                if depth >= MAX_CALL_DEPTH {
                    return Err(Trap::CallStackExhausted);
                }
                let context = match &mut self.jit {
                    Some(c) => c,
                    none => none.insert(jit::Context::new()?),
                };
                let args = &stack[base..base + code.params];
                let calls_left = (MAX_CALL_DEPTH - depth) as u64;
                let data = &self.instances[*instance];
                let memory: &mut [u8] = match data.memories.first() {
                    Some(&a) => &mut self.memories[a].data,
                    None => &mut [],
                };
                let all = self.globals.as_mut_ptr();
                // SAFETY: instance addresses are indexes into `self.globals`,
                // which does not change while the native code runs.
                let globals = data.globals.iter().map(|&a| unsafe {
                    std::ptr::addr_of_mut!((*all.add(a)).value)
                });
                let results =
                    context.call(native, args, code.results, calls_left, memory, globals)?;
                if stack.len() < base + results.len() {
                    stack.resize(base + results.len(), 0);
                }
                stack[base..base + results.len()].copy_from_slice(results);
                Ok(None)
            }
            FuncKind::Wasm { instance, code, native: None } => {
                let end = base + code.frame_size;
                if depth >= MAX_CALL_DEPTH || end > MAX_STACK_SLOTS {
                    return Err(Trap::CallStackExhausted);
                }
                if stack.len() < end {
                    stack.resize(end, 0);
                }
                let locals = base + code.params;
                stack[locals..locals + code.locals].fill(0);
                Ok(Some(Frame { code: code.clone(), instance: *instance, pc: 0, base }))
            }
            FuncKind::Host(host) => {
                let ty = f.ty.clone();
                let args: Vec<Value> = stack[base..base + ty.params.len()]
                    .iter()
                    .zip(&ty.params)
                    .map(|(s, t)| Value::from_slot(*s, *t))
                    .collect();
                let memory: &mut [u8] = match caller.and_then(|i| self.instances[i].memories.first()) {
                    Some(&a) => &mut self.memories[a].data,
                    None => &mut [],
                };
                let results = (self.hosts[*host])(Caller { memory }, &args)?;
                if results.len() != ty.results.len()
                    || results.iter().zip(&ty.results).any(|(r, t)| r.value_type() != *t)
                {
                    return Err(Trap::Host("host function returned the wrong types".into()));
                }
                if stack.len() < base + results.len() {
                    stack.resize(base + results.len(), 0);
                }
                for (slot, value) in stack[base..].iter_mut().zip(results) {
                    *slot = value.to_slot();
                }
                Ok(None)
            }
        }
    }

    /// Runs `func` to completion. `stack` holds the arguments on entry and the
    /// results on return.
    pub(super) fn run(&mut self, func: usize, mut stack: Vec<u64>) -> Result<Vec<u64>, Trap> {
        let results = self.funcs[func].ty.results.len();
        let mut callers: Vec<Frame> = vec![];
        let mut frame = match self.call(func, 0, None, 0, &mut stack)? {
            Some(f) => f,
            None => {
                stack.truncate(results);
                return Ok(stack);
            }
        };

        // Stands in for modules without a memory; validation keeps them from
        // ever touching it.
        let mut no_memory = MemoryInst { data: vec![], max: Some(0) };

        loop {
            // Cheap handle so `frame` stays mutable while `op` is borrowed.
            let code = frame.code.clone();
            let instance = frame.instance;
            // Looked up once here rather than on every access. Only calls can
            // change which memory is current, and they leave the inner loop.
            let memory = match self.instances[instance].memories.first() {
                Some(&a) => &mut self.memories[a],
                None => &mut no_memory,
            };
            let regs = &mut stack[frame.base..frame.base + code.frame_size];
            // Runs until control moves to another function.
            let callee = loop {
                let op = &code.ops[frame.pc];
                frame.pc += 1;
                for_each_op! { dispatch (op, regs, &mut memory.data) {
                    Op::Unreachable => return Err(Trap::Unreachable),
                    Op::Copy { dst, src } => regs[*dst as usize] = regs[*src as usize],
                    Op::Const { dst, value } => regs[*dst as usize] = *value,
                    Op::Jump(t) => frame.pc = *t as usize,
                    Op::JumpIfZero { cond, target } => {
                        if regs[*cond as usize] as u32 == 0 {
                            frame.pc = *target as usize;
                        }
                    },
                    Op::JumpIfNonZero { cond, target } => {
                        if regs[*cond as usize] as u32 != 0 {
                            frame.pc = *target as usize;
                        }
                    },
                    Op::Br(b) => branch(regs, &mut frame, *b),
                    Op::BrIf { cond, branch: b } => {
                        if regs[*cond as usize] as u32 != 0 {
                            branch(regs, &mut frame, *b);
                        }
                    },
                    Op::BrTable { index, table } => {
                        let i = (regs[*index as usize] as u32 as usize).min(table.len() - 1);
                        branch(regs, &mut frame, table[i]);
                    },
                    Op::Return { src } => {
                        let from = *src as usize;
                        regs.copy_within(from..from + code.results, 0);
                        break None;
                    },
                    Op::Call { func, base } => {
                        break Some((self.instances[instance].funcs[*func as usize], *base));
                    },
                    Op::CallIndirect { type_index, table, index, base } => {
                        let data = &self.instances[instance];
                        let i = regs[*index as usize] as u32 as usize;
                        let slot = *self.tables[data.tables[*table as usize]]
                            .elements
                            .get(i)
                            .ok_or(Trap::UndefinedElement)?;
                        let target = slot.checked_sub(1).ok_or(Trap::UninitializedElement)? as usize;
                        if self.funcs[target].ty != data.types[*type_index as usize] {
                            return Err(Trap::IndirectCallTypeMismatch);
                        }
                        break Some((target, *base));
                    },
                    Op::Select { dst, a, b, cond } => {
                        let from = if regs[*cond as usize] as u32 != 0 { *a } else { *b };
                        regs[*dst as usize] = regs[from as usize];
                    },
                    Op::GlobalGet { dst, global } => {
                        let a = self.instances[instance].globals[*global as usize];
                        regs[*dst as usize] = self.globals[a].value;
                    },
                    Op::GlobalSet { src, global } => {
                        let a = self.instances[instance].globals[*global as usize];
                        self.globals[a].value = regs[*src as usize];
                    },
                    Op::MemorySize { dst } => regs[*dst as usize] = memory.pages() as u64,
                    Op::MemoryGrow { dst, delta } => {
                        let old = memory.grow(regs[*delta as usize] as u32).unwrap_or(u32::MAX);
                        regs[*dst as usize] = old as u64;
                    },
                    Op::MemoryInit { data, at } => {
                        let segment = &self.instances[instance].datas[*data as usize];
                        let memory = &mut memory.data;
                        let (d, s, n) = operands(regs, *at);
                        let from = range(s as u32, n, segment.len(), Trap::MemoryOutOfBounds)?;
                        let to = range(d, n, memory.len(), Trap::MemoryOutOfBounds)?;
                        memory[to].copy_from_slice(&segment[from]);
                    },
                    Op::DataDrop(x) => {
                        self.instances[instance].datas[*x as usize] = Vec::new().into();
                    },
                    Op::MemoryCopy { at } => {
                        let memory = &mut memory.data;
                        let (d, s, n) = operands(regs, *at);
                        let from = range(s as u32, n, memory.len(), Trap::MemoryOutOfBounds)?;
                        let to = range(d, n, memory.len(), Trap::MemoryOutOfBounds)?;
                        memory.copy_within(from, to.start);
                    },
                    Op::MemoryFill { at } => {
                        let memory = &mut memory.data;
                        let (d, value, n) = operands(regs, *at);
                        let to = range(d, n, memory.len(), Trap::MemoryOutOfBounds)?;
                        memory[to].fill(value as u8);
                    },
                    Op::TableGet { dst, index, table } => {
                        let a = self.instances[instance].tables[*table as usize];
                        let i = regs[*index as usize] as u32 as usize;
                        regs[*dst as usize] =
                            *self.tables[a].elements.get(i).ok_or(Trap::TableOutOfBounds)?;
                    },
                    Op::TableSet { index, value, table } => {
                        let a = self.instances[instance].tables[*table as usize];
                        let i = regs[*index as usize] as u32 as usize;
                        *self.tables[a].elements.get_mut(i).ok_or(Trap::TableOutOfBounds)? =
                            regs[*value as usize];
                    },
                    Op::TableSize { dst, table } => {
                        let a = self.instances[instance].tables[*table as usize];
                        regs[*dst as usize] = self.tables[a].elements.len() as u64;
                    },
                    Op::TableGrow { table, at } => {
                        let a = self.instances[instance].tables[*table as usize];
                        let at = *at as usize;
                        let (init, delta) = (regs[at], regs[at + 1] as u32);
                        let old = self.tables[a].grow(delta, init).unwrap_or(u32::MAX);
                        regs[at] = old as u64;
                    },
                    Op::TableFill { table, at } => {
                        let a = self.instances[instance].tables[*table as usize];
                        let elements = &mut self.tables[a].elements;
                        let (d, value, n) = operands(regs, *at);
                        let to = range(d, n, elements.len(), Trap::TableOutOfBounds)?;
                        elements[to].fill(value);
                    },
                    Op::TableCopy { dst, src, at } => {
                        let data = &self.instances[instance];
                        let (dst, src) = (data.tables[*dst as usize], data.tables[*src as usize]);
                        let (d, s, n) = operands(regs, *at);
                        let from = range(s as u32, n, self.tables[src].elements.len(), Trap::TableOutOfBounds)?;
                        let to = range(d, n, self.tables[dst].elements.len(), Trap::TableOutOfBounds)?;
                        if src == dst {
                            self.tables[dst].elements.copy_within(from, to.start);
                        } else {
                            let items = self.tables[src].elements[from].to_vec();
                            self.tables[dst].elements[to].copy_from_slice(&items);
                        }
                    },
                    Op::TableInit { elem, table, at } => {
                        let data = &self.instances[instance];
                        let target = &mut self.tables[data.tables[*table as usize]].elements;
                        let segment = &data.elements[*elem as usize];
                        let (d, s, n) = operands(regs, *at);
                        let from = range(s as u32, n, segment.len(), Trap::TableOutOfBounds)?;
                        let to = range(d, n, target.len(), Trap::TableOutOfBounds)?;
                        target[to].copy_from_slice(&segment[from]);
                    },
                    Op::ElemDrop(x) => self.instances[instance].elements[*x as usize] = vec![],
                    Op::RefIsNull { dst, src } => {
                        regs[*dst as usize] = (regs[*src as usize] == 0) as u64;
                    },
                    Op::RefFunc { dst, func } => {
                        regs[*dst as usize] =
                            self.instances[instance].funcs[*func as usize] as u64 + 1;
                    },
                }}
            };

            match callee {
                Some((func, at)) => {
                    let base = frame.base + at as usize;
                    let depth = callers.len() + 1;
                    if let Some(next) = self.call(func, base, Some(instance), depth, &mut stack)? {
                        callers.push(std::mem::replace(&mut frame, next));
                    }
                }
                None => match callers.pop() {
                    Some(caller) => frame = caller,
                    None => {
                        stack.truncate(results);
                        return Ok(stack);
                    }
                },
            }
        }
    }
}
