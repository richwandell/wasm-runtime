//! Runs the `Op`s produced by validation. Each call has a window of the value
//! stack as its registers. Calls use an explicit
//! frame stack, so deeply recursive programs cannot overflow the host stack.
//! Compiled functions that have suspended to make a call sit on that stack too.

use std::rc::Rc;

use super::{Caller, FuncKind, InstanceData, MemoryInst, Store, TableInst, Value};
use crate::error::Trap;
use crate::jit;
use crate::numeric::{exec, for_each_op};
use crate::compile::{Branch, CompiledFunc, Op};

const MAX_CALL_DEPTH: usize = 50_000;
const STACK_SLOTS: usize = 4 << 20;

struct Frame {
    code: Rc<CompiledFunc>,
    instance: usize,
    pc: usize,
    /// Stack index of the first parameter.
    base: usize,
    /// How many calls are below this one.
    depth: usize,
    /// Stack pointer of the innermost suspended native code below this frame.
    native_top: Option<usize>,
}

/// Compiled code that has suspended.
struct Native {
    instance: usize,
    state: State,
}

enum State {
    /// It wants a call made.
    Calling(Call),
    /// The call has been made.
    Waiting(jit::Suspended),
}

struct Call {
    target: jit::Target,
    args: usize,
    depth: usize,
    suspended: jit::Suspended,
}

enum Activation {
    Interpreted(Frame),
    Native(Native),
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

fn branch(regs: &mut [u64], pc: &mut usize, b: Branch) {
    let from = b.src as usize;
    regs.copy_within(from..from + b.keep as usize, b.dst as usize);
    *pc = b.target as usize;
}

/// The three operands of a bulk instruction.
fn operands(regs: &[u64], at: u32) -> (u32, u64, u32) {
    let at = at as usize;
    (regs[at] as u32, regs[at + 1], regs[at + 2] as u32)
}

/// The ops that work on the runtime's own data, for both engines.
#[inline(never)]
fn runtime_op(
    op: &Op,
    regs: &mut [u64],
    memory: &mut MemoryInst,
    data: &mut InstanceData,
    tables: &mut [TableInst],
) -> Result<(), Trap> {
    match *op {
        Op::MemoryGrow { dst, delta } => {
            let old = memory.grow(regs[delta as usize] as u32).unwrap_or(u32::MAX);
            regs[dst as usize] = old as u64;
        }
        Op::MemoryInit { data: segment, at } => {
            let segment = &data.datas[segment as usize];
            let memory = &mut memory.data;
            let (d, s, n) = operands(regs, at);
            let from = range(s as u32, n, segment.len(), Trap::MemoryOutOfBounds)?;
            let to = range(d, n, memory.len(), Trap::MemoryOutOfBounds)?;
            memory[to].copy_from_slice(&segment[from]);
        }
        Op::DataDrop(x) => data.datas[x as usize] = Vec::new().into(),
        Op::TableGet { dst, index, table } => {
            let a = data.tables[table as usize];
            let i = regs[index as usize] as u32 as usize;
            regs[dst as usize] = *tables[a].elements.get(i).ok_or(Trap::TableOutOfBounds)?;
        }
        Op::TableSet { index, value, table } => {
            let a = data.tables[table as usize];
            let i = regs[index as usize] as u32 as usize;
            *tables[a].elements.get_mut(i).ok_or(Trap::TableOutOfBounds)? = regs[value as usize];
        }
        Op::TableSize { dst, table } => {
            let a = data.tables[table as usize];
            regs[dst as usize] = tables[a].elements.len() as u64;
        }
        Op::TableGrow { table, at } => {
            let a = data.tables[table as usize];
            let at = at as usize;
            let (init, delta) = (regs[at], regs[at + 1] as u32);
            let old = tables[a].grow(delta, init).unwrap_or(u32::MAX);
            regs[at] = old as u64;
        }
        Op::TableFill { table, at } => {
            let a = data.tables[table as usize];
            let elements = &mut tables[a].elements;
            let (d, value, n) = operands(regs, at);
            let to = range(d, n, elements.len(), Trap::TableOutOfBounds)?;
            elements[to].fill(value);
        }
        Op::TableCopy { dst, src, at } => {
            let (dst, src) = (data.tables[dst as usize], data.tables[src as usize]);
            let (d, s, n) = operands(regs, at);
            let from = range(s as u32, n, tables[src].elements.len(), Trap::TableOutOfBounds)?;
            let to = range(d, n, tables[dst].elements.len(), Trap::TableOutOfBounds)?;
            if src == dst {
                tables[dst].elements.copy_within(from, to.start);
            } else {
                let items = tables[src].elements[from].to_vec();
                tables[dst].elements[to].copy_from_slice(&items);
            }
        }
        Op::TableInit { elem, table, at } => {
            let target = &mut tables[data.tables[table as usize]].elements;
            let segment = &data.elements[elem as usize];
            let (d, s, n) = operands(regs, at);
            let from = range(s as u32, n, segment.len(), Trap::TableOutOfBounds)?;
            let to = range(d, n, target.len(), Trap::TableOutOfBounds)?;
            target[to].copy_from_slice(&segment[from]);
        }
        Op::ElemDrop(x) => data.elements[x as usize] = vec![],
        Op::RefFunc { dst, func } => regs[dst as usize] = data.funcs[func as usize] as u64 + 1,
        _ => unreachable!("not a runtime op"),
    }
    Ok(())
}

impl Store {
    /// Enters `func`, whose arguments start at stack index `base`. Returns what
    /// has to run next: a new frame, or compiled code wanting a call. `None`
    /// means the function has finished, leaving its results at `base`.
    fn call(
        &mut self,
        func: usize,
        base: usize,
        caller: Option<usize>,
        depth: usize,
        native_top: Option<usize>,
        stack: &mut [u64],
    ) -> Result<Option<Activation>, Trap> {
        let f = &self.funcs[func];
        match &f.kind {
            FuncKind::Wasm { instance, native: Some(native), .. } => {
                if depth >= MAX_CALL_DEPTH {
                    return Err(Trap::CallStackExhausted);
                }
                let instance = *instance;
                let native = native.clone();
                let calls_left = (MAX_CALL_DEPTH - depth) as u64;
                self.native(instance, |context, view| {
                    context.enter(&native, stack, base, calls_left, native_top, view)
                })
            }
            FuncKind::Wasm { instance, code, native: None } => {
                let end = base + code.frame_size;
                if depth >= MAX_CALL_DEPTH || end > stack.len() {
                    return Err(Trap::CallStackExhausted);
                }
                let locals = base + code.params;
                stack[locals..locals + code.locals].fill(0);
                Ok(Some(Activation::Interpreted(Frame {
                    code: code.clone(),
                    instance: *instance,
                    pc: 0,
                    base,
                    depth,
                    native_top,
                })))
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
                for (slot, value) in stack[base..].iter_mut().zip(results) {
                    *slot = value.to_slot();
                }
                Ok(None)
            }
        }
    }

    /// Enters or resumes compiled code of `instance`.
    fn native(
        &mut self,
        instance: usize,
        run: impl FnOnce(&mut jit::Context, jit::View) -> Result<jit::Exit, Trap>,
    ) -> Result<Option<Activation>, Trap> {
        let context = match &mut self.jit {
            Some(c) => c,
            none => none.insert(jit::Context::new()?),
        };
        let data = &self.instances[instance];
        let memory: &mut [u8] = match data.memories.first() {
            Some(&a) => &mut self.memories[a].data,
            None => &mut [],
        };
        let all = self.globals.as_mut_ptr();
        let tables = &self.tables;
        let mut tables = data.tables.iter().map(|&a| {
            let elements = &tables[a].elements;
            jit::TableView { elements: elements.as_ptr(), len: elements.len() as u64 }
        });
        // SAFETY: instance addresses are indexes into `self.globals`, which
        // does not change while the native code runs.
        let mut globals = data
            .globals
            .iter()
            .map(|&a| unsafe { std::ptr::addr_of_mut!((*all.add(a)).value) });
        let view = jit::View {
            memory,
            globals: &mut globals,
            tables: &mut tables,
            funcs: &self.entries,
            type_ids: &data.type_ids,
            instance: instance as u32,
        };
        Ok(match run(context, view)? {
            jit::Exit::Returned => None,
            jit::Exit::Call { target, args, calls_left, suspended } => {
                let depth = MAX_CALL_DEPTH - calls_left as usize;
                let state = State::Calling(Call { target, args, depth, suspended });
                Some(Activation::Native(Native { instance, state }))
            }
        })
    }

    /// An op run on behalf of compiled code. Out of line to leave the code
    /// around the interpreter loop as small as it can be.
    #[inline(never)]
    fn run_suspended_op(&mut self, op: &Op, instance: usize, regs: &mut [u64]) -> Result<(), Trap> {
        let data = &mut self.instances[instance];
        // Stands in for modules without a memory, which table ops do not need.
        let mut no_memory = MemoryInst { data: vec![], max: Some(0) };
        let memory = match data.memories.first() {
            Some(&a) => &mut self.memories[a],
            None => &mut no_memory,
        };
        runtime_op(op, regs, memory, data, &mut self.tables)
    }

    /// The function a `call_indirect` in `instance` refers to.
    fn indirect(&self, instance: usize, type_index: u32, table: u32, element: u32) -> Result<usize, Trap> {
        let data = &self.instances[instance];
        let slot = *self.tables[data.tables[table as usize]]
            .elements
            .get(element as usize)
            .ok_or(Trap::UndefinedElement)?;
        let target = slot.checked_sub(1).ok_or(Trap::UninitializedElement)? as usize;
        if self.funcs[target].ty != data.types[type_index as usize] {
            return Err(Trap::IndirectCallTypeMismatch);
        }
        Ok(target)
    }

    /// Runs `func` to completion and returns its results.
    pub(super) fn run(&mut self, func: usize, args: &[u64]) -> Result<Vec<u64>, Trap> {
        // One value stack for both engines, which must not move while in use.
        // The pages are only committed as they are touched.
        let mut stack = std::mem::take(&mut self.stack);
        if stack.is_empty() {
            stack = vec![0; STACK_SLOTS];
        }
        stack[..args.len()].copy_from_slice(args);
        let results = self.funcs[func].ty.results.len();
        let outcome = self.execute(func, &mut stack).map(|()| stack[..results].to_vec());
        self.stack = stack;
        outcome
    }

    fn execute(&mut self, func: usize, stack: &mut [u64]) -> Result<(), Trap> {
        let mut callers: Vec<Activation> = vec![];
        let mut current = match self.call(func, 0, None, 0, None, stack)? {
            Some(a) => a,
            None => return Ok(()),
        };

        loop {
            match current {
                Activation::Interpreted(frame) => {
                    current = match self.interpret(frame, &mut callers, stack)? {
                        Some(next) => next,
                        None => return Ok(()),
                    };
                }
                Activation::Native(Native { instance, state: State::Calling(call) }) => {
                    let Call { target, args, depth, suspended } = call;
                    let func = match target {
                        jit::Target::Direct(f) => self.instances[instance].funcs[f as usize],
                        jit::Target::Indirect { type_index, table, element } => {
                            self.indirect(instance, type_index, table, element)?
                        }
                        jit::Target::Runtime(op) => {
                            self.run_suspended_op(&op, instance, &mut stack[args..])?;
                            let state = State::Waiting(suspended);
                            current = Activation::Native(Native { instance, state });
                            continue;
                        }
                    };
                    let top = Some(suspended.stack_pointer);
                    let waiting =
                        Activation::Native(Native { instance, state: State::Waiting(suspended) });
                    current = match self.call(func, args, Some(instance), depth, top, stack)? {
                        Some(next) => {
                            callers.push(waiting);
                            next
                        }
                        None => waiting,
                    };
                }
                Activation::Native(Native { instance, state: State::Waiting(suspended) }) => {
                    let resumed = self.native(instance, |context, view| {
                        context.resume(suspended, stack, view)
                    })?;
                    current = match resumed.or_else(|| callers.pop()) {
                        Some(next) => next,
                        None => return Ok(()),
                    };
                }
            }
        }
    }

    /// Runs interpreted code, from `frame` down, until compiled code has to
    /// take over: `Some` with what runs next, `None` if everything has returned.
    ///
    /// Kept out of line so that how well this loop compiles does not depend on
    /// the code around it.
    #[inline(never)]
    fn interpret(
        &mut self,
        mut frame: Frame,
        callers: &mut Vec<Activation>,
        stack: &mut [u64],
    ) -> Result<Option<Activation>, Trap> {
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
            let mut pc = frame.pc;
            // Runs until control moves to another function.
            let callee = loop {
                let op = &code.ops[pc];
                pc += 1;
                for_each_op! { dispatch (op, regs, &mut memory.data) {
                    Op::Unreachable => return Err(Trap::Unreachable),
                    Op::Copy { dst, src } => regs[*dst as usize] = regs[*src as usize],
                    Op::Const { dst, value } => regs[*dst as usize] = *value,
                    Op::Jump(t) => pc = *t as usize,
                    Op::JumpIfZero { cond, target } => {
                        if regs[*cond as usize] as u32 == 0 {
                            pc = *target as usize;
                        }
                    },
                    Op::JumpIfNonZero { cond, target } => {
                        if regs[*cond as usize] as u32 != 0 {
                            pc = *target as usize;
                        }
                    },
                    Op::Br(b) => branch(regs, &mut pc, *b),
                    Op::BrIf { cond, branch: b } => {
                        if regs[*cond as usize] as u32 != 0 {
                            branch(regs, &mut pc, *b);
                        }
                    },
                    Op::BrTable { index, table } => {
                        let i = (regs[*index as usize] as u32 as usize).min(table.len() - 1);
                        branch(regs, &mut pc, table[i]);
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
                        let element = regs[*index as usize] as u32;
                        break Some((self.indirect(instance, *type_index, *table, element)?, *base));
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
                    Op::RefIsNull { dst, src } => {
                        regs[*dst as usize] = (regs[*src as usize] == 0) as u64;
                    },
                    op @ (Op::MemoryGrow { .. }
                    | Op::MemoryInit { .. }
                    | Op::DataDrop(_)
                    | Op::TableGet { .. }
                    | Op::TableSet { .. }
                    | Op::TableSize { .. }
                    | Op::TableGrow { .. }
                    | Op::TableFill { .. }
                    | Op::TableCopy { .. }
                    | Op::TableInit { .. }
                    | Op::ElemDrop(_)
                    | Op::RefFunc { .. }) => {
                        runtime_op(op, regs, memory, &mut self.instances[instance], &mut self.tables)?
                    },
                }}
            };

            match callee {
                Some((func, at)) => {
                    frame.pc = pc;
                    let base = frame.base + at as usize;
                    let (depth, top) = (frame.depth + 1, frame.native_top);
                    match self.call(func, base, Some(instance), depth, top, stack)? {
                        Some(Activation::Interpreted(next)) => {
                            let caller = std::mem::replace(&mut frame, next);
                            callers.push(Activation::Interpreted(caller));
                        }
                        Some(native) => {
                            callers.push(Activation::Interpreted(frame));
                            return Ok(Some(native));
                        }
                        // It has already finished.
                        None => {}
                    }
                }
                None => match callers.pop() {
                    Some(Activation::Interpreted(caller)) => frame = caller,
                    other => return Ok(other),
                },
            }
        }
    }
}
