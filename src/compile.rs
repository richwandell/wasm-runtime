//! Turns a decoded module into the `Op`s the interpreter runs. Type checking
//! (following the algorithm in the spec appendix) happens in the same pass, since
//! both need to follow the operand stack. Structured control flow becomes jumps.

use std::collections::HashSet;

use crate::error::{invalid, Result};
use crate::instructions::{BlockType, Inst};
use crate::module::Contents;
use crate::numeric::{for_each_op, LoadOp, NumOp, StoreOp};
use crate::sections::data_section::Data;
use crate::sections::element_section::ElementMode;
use crate::sections::export_section::ExportDesc;
use crate::sections::import_section::ImportDesc;
use crate::types::{FuncType, ValueType};

use ValueType::{ExternRef, FuncRef, I32, I64, F32, F64};

const MAX_PAGES: u32 = 65536;

/// Operands deeper than this are always written to their own slot, which keeps
/// the scans over lazily held operands short.
const LAZY_DEPTH: usize = 64;

/// A jump that carries `keep` values from slot `src` down to slot `dst`.
/// Slots are relative to the frame base.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Branch {
    pub(crate) target: u32,
    pub(crate) keep: u32,
    pub(crate) src: u32,
    pub(crate) dst: u32,
}

impl Branch {
    fn moves_values(&self) -> bool {
        self.keep > 0 && self.src != self.dst
    }
}

macro_rules! define_op {
    (
        numeric { $($code:literal $name:ident ($($arg:ident : $at:ty),+) -> $rt:ty $body:block)* }
        load { $($lcode:literal $load:ident $lty:ident : $lmem:ty => $value:ty)* }
        store { $($scode:literal $store:ident $sty:ident : $smem:ty)* }
    ) => {
        /// What the interpreter runs. Operands are named by frame slot: locals
        /// come first, followed by one slot per operand stack position. Every
        /// instruction has its own variant, so executing one takes one `match`.
        #[derive(Clone, Debug)]
        pub(crate) enum Op {
            Unreachable,
            Copy { dst: u32, src: u32 },
            Const { dst: u32, value: u64 },
            Jump(u32),
            JumpIfZero { cond: u32, target: u32 },
            JumpIfNonZero { cond: u32, target: u32 },
            Br(Branch),
            BrIf { cond: u32, branch: Branch },
            /// The default branch is last.
            BrTable { index: u32, table: Box<[Branch]> },
            Return { src: u32 },
            /// The arguments start at `base`, where the results are left.
            Call { func: u32, base: u32 },
            CallIndirect { type_index: u32, table: u32, index: u32, base: u32 },
            Select { dst: u32, a: u32, b: u32, cond: u32 },
            GlobalGet { dst: u32, global: u32 },
            GlobalSet { src: u32, global: u32 },
            MemorySize { dst: u32 },
            MemoryGrow { dst: u32, delta: u32 },
            // The bulk operations take their three operands from `at..at + 3`.
            MemoryInit { data: u32, at: u32 },
            DataDrop(u32),
            MemoryCopy { at: u32 },
            MemoryFill { at: u32 },
            TableGet { dst: u32, index: u32, table: u32 },
            TableSet { index: u32, value: u32, table: u32 },
            TableSize { dst: u32, table: u32 },
            /// Takes the initial value and size from `at..at + 2`.
            TableGrow { table: u32, at: u32 },
            TableFill { table: u32, at: u32 },
            TableCopy { dst: u32, src: u32, at: u32 },
            TableInit { elem: u32, table: u32, at: u32 },
            ElemDrop(u32),
            RefIsNull { dst: u32, src: u32 },
            RefFunc { dst: u32, func: u32 },
            // Numeric instructions, then loads and stores.
            $($name { dst: u32, $($arg: u32),+ },)*
            $($load { dst: u32, address: u32, offset: u32 },)*
            $($store { address: u32, value: u32, offset: u32 },)*
        }

        impl Op {
            /// `slots` holds as many operands as the instruction takes.
            fn numeric(op: NumOp, dst: u32, slots: &[u32]) -> Op {
                match op {
                    $(NumOp::$name => {
                        let mut slots = slots.iter().copied();
                        Op::$name { dst, $($arg: slots.next().expect("operand count")),+ }
                    })*
                }
            }

            fn load(op: LoadOp, dst: u32, address: u32, offset: u32) -> Op {
                match op {
                    $(LoadOp::$load => Op::$load { dst, address, offset },)*
                }
            }

            fn store(op: StoreOp, address: u32, value: u32, offset: u32) -> Op {
                match op {
                    $(StoreOp::$store => Op::$store { address, value, offset },)*
                }
            }

            /// The output slot of an op that does nothing but write one value.
            fn destination(&mut self) -> Option<&mut u32> {
                match self {
                    Op::Select { dst, .. }
                    | Op::GlobalGet { dst, .. }
                    | Op::MemorySize { dst }
                    | Op::MemoryGrow { dst, .. }
                    | Op::TableGet { dst, .. }
                    | Op::TableSize { dst, .. }
                    | Op::RefIsNull { dst, .. }
                    | Op::RefFunc { dst, .. } => Some(dst),
                    $(Op::$name { dst, .. } => Some(dst),)*
                    $(Op::$load { dst, .. } => Some(dst),)*
                    _ => None,
                }
            }
        }
    };
}

for_each_op!(define_op);

#[derive(Debug)]
pub(crate) struct CompiledFunc {
    pub(crate) params: usize,
    pub(crate) results: usize,
    /// Number of declared locals, excluding parameters.
    pub(crate) locals: usize,
    /// Slots needed by parameters, locals and operands together.
    pub(crate) frame_size: usize,
    pub(crate) ops: Vec<Op>,
}

/// Everything in a module's index spaces, imports first.
struct Context<'a> {
    types: &'a [FuncType],
    funcs: Vec<usize>,
    tables: Vec<(ValueType, &'a [u32])>,
    memories: Vec<&'a [u32]>,
    globals: Vec<(ValueType, bool)>,
    imported_globals: usize,
    elements: Vec<ValueType>,
    datas: usize,
    /// Functions that `ref.func` may name inside a function body.
    refs: HashSet<u32>,
}

impl<'a> Context<'a> {
    fn func_type(&self, type_index: usize) -> Result<&'a FuncType> {
        match self.types.get(type_index) {
            Some(t) => Ok(t),
            None => invalid("unknown type"),
        }
    }

    fn func(&self, x: u32) -> Result<&'a FuncType> {
        match self.funcs.get(x as usize) {
            Some(t) => self.func_type(*t),
            None => invalid("unknown function"),
        }
    }

    fn table(&self, x: u32) -> Result<ValueType> {
        match self.tables.get(x as usize) {
            Some(t) => Ok(t.0),
            None => invalid("unknown table"),
        }
    }

    fn memory(&self) -> Result<()> {
        if self.memories.is_empty() {
            return invalid("unknown memory");
        }
        Ok(())
    }

    fn element(&self, x: u32) -> Result<ValueType> {
        match self.elements.get(x as usize) {
            Some(t) => Ok(*t),
            None => invalid("unknown elem segment"),
        }
    }

    fn data(&self, x: u32) -> Result<()> {
        if x as usize >= self.datas {
            return invalid("unknown data segment");
        }
        Ok(())
    }

    /// Constant expressions initialise globals, element and data segments.
    fn constant(&self, expression: &[Inst], expected: ValueType) -> Result<()> {
        let mut stack = vec![];
        for inst in &expression[..expression.len() - 1] {
            stack.push(match inst {
                Inst::I32Const { .. } => I32,
                Inst::I64Const { .. } => I64,
                Inst::F32Const { .. } => F32,
                Inst::F64Const { .. } => F64,
                Inst::RefNull { t } => *t,
                Inst::RefFunc { x } => {
                    self.func(*x)?;
                    FuncRef
                }
                Inst::GlobalGet { x } => match self.globals.get(*x) {
                    Some((t, mutable)) if *x < self.imported_globals => {
                        if *mutable {
                            return invalid("constant expression required");
                        }
                        *t
                    }
                    _ => return invalid("unknown global"),
                },
                _ => return invalid("constant expression required"),
            });
        }
        if stack != [expected] {
            return invalid("type mismatch");
        }
        Ok(())
    }
}

fn check_limits(limits: &[u32], max: u32, message: &str) -> Result<()> {
    if limits.iter().any(|l| *l > max) {
        return invalid(message);
    }
    if limits.len() == 2 && limits[0] > limits[1] {
        return invalid("size minimum must not be greater than maximum");
    }
    Ok(())
}

pub(crate) fn compile(m: &Contents) -> Result<Vec<CompiledFunc>> {
    if m.types.iter().any(|t| t.params.iter().chain(&t.results).any(|v| *v == ValueType::V128)) {
        return invalid("the SIMD type v128 is not supported");
    }
    let mut c = Context {
        types: &m.types,
        funcs: vec![],
        tables: vec![],
        memories: vec![],
        globals: vec![],
        imported_globals: 0,
        elements: m.elements.iter().map(|e| e.ref_type).collect(),
        datas: m.data_count.map_or(m.datas.len(), |n| n as usize),
        refs: HashSet::new(),
    };

    for import in &m.imports {
        match &import.desc {
            ImportDesc::Function { type_id } => {
                c.func_type(*type_id as usize)?;
                c.funcs.push(*type_id as usize);
            }
            ImportDesc::Table { ref_type, limits } => c.tables.push((*ref_type, limits)),
            ImportDesc::Memory { limits } => c.memories.push(limits),
            ImportDesc::Global { val_type, mutable } => c.globals.push((*val_type, *mutable)),
        }
    }
    let imported_funcs = c.funcs.len();
    c.imported_globals = c.globals.len();
    for type_index in &m.functions {
        c.func_type(*type_index)?;
        c.funcs.push(*type_index);
    }
    c.tables.extend(m.tables.iter().map(|t| (t.ref_type, t.limits.as_slice())));
    c.memories.extend(m.memories.iter().map(|mem| mem.limits.as_slice()));
    c.globals.extend(m.globals.iter().map(|g| (g.value_type, g.mutable)));

    for (_, limits) in &c.tables {
        check_limits(limits, u32::MAX, "table size")?;
    }
    if c.memories.len() > 1 {
        return invalid("multiple memories");
    }
    for limits in &c.memories {
        check_limits(limits, MAX_PAGES, "memory size must be at most 65536 pages (4GiB)")?;
    }

    for global in &m.globals {
        c.constant(&global.expression, global.value_type)?;
    }

    // Collect the declared function references.
    let const_exprs = m
        .globals
        .iter()
        .map(|g| &g.expression)
        .chain(m.elements.iter().flat_map(|e| &e.init));
    for inst in const_exprs.flatten() {
        if let Inst::RefFunc { x } = inst {
            c.refs.insert(*x);
        }
    }

    let mut names = HashSet::new();
    for export in &m.exports {
        if !names.insert(export.name.as_str()) {
            return invalid("duplicate export name");
        }
        let (index, len, what) = match export.desc {
            ExportDesc::Function { index } => {
                c.refs.insert(index as u32);
                (index, c.funcs.len(), "unknown function")
            }
            ExportDesc::Table { index } => (index, c.tables.len(), "unknown table"),
            ExportDesc::Memory { index } => (index, c.memories.len(), "unknown memory"),
            ExportDesc::Global { index } => (index, c.globals.len(), "unknown global"),
        };
        if index >= len {
            return invalid(what);
        }
    }

    if let Some(start) = m.start {
        let t = c.func(start as u32)?;
        if !t.params.is_empty() || !t.results.is_empty() {
            return invalid("start function");
        }
    }

    for element in &m.elements {
        for expression in &element.init {
            c.constant(expression, element.ref_type)?;
        }
        if let ElementMode::Active { table, offset } = &element.mode {
            if c.table(*table)? != element.ref_type {
                return invalid("type mismatch");
            }
            c.constant(offset, I32)?;
        }
    }

    for data in &m.datas {
        let (memory, expression) = match data {
            Data::Passive { .. } => continue,
            Data::ActiveExpression { expression, .. } => (0, expression),
            Data::ActiveSpecified { memory, expression, .. } => (*memory, expression),
        };
        if memory as usize >= c.memories.len() {
            return invalid("unknown memory");
        }
        c.constant(expression, I32)?;
    }

    let mut compiled = vec![];
    for (i, code) in m.codes.iter().enumerate() {
        let ty = c.func_type(c.funcs[imported_funcs + i])?;
        let mut locals = ty.params.clone();
        for (count, t) in &code.locals {
            if *t == ValueType::V128 {
                return invalid("the SIMD type v128 is not supported");
            }
            locals.extend(std::iter::repeat(*t).take(*count as usize));
        }
        let declared = locals.len() - ty.params.len();
        let mut f = FuncCompiler {
            c: &c,
            locals,
            stack: vec![],
            frames: vec![],
            ops: vec![],
            max_height: 0,
            last_result: None,
        };
        f.body(&ty.results, &code.instructions)?;
        compiled.push(CompiledFunc {
            params: ty.params.len(),
            results: ty.results.len(),
            locals: declared,
            frame_size: f.locals.len() + f.max_height + 1,
            ops: f.ops,
        });
    }
    Ok(compiled)
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Function,
    Block,
    Loop,
    If,
    Else,
}

/// An open block.
struct Frame {
    kind: Kind,
    params: Vec<ValueType>,
    results: Vec<ValueType>,
    /// Operand stack height below the block's parameters.
    height: usize,
    unreachable: bool,
    /// Where a `loop` branches back to.
    start: u32,
    /// Ops whose target is this block's end, with the `br_table` slot if any.
    patches: Vec<(usize, usize)>,
    /// The `JumpIfZero` of an `if` that has no `else` yet.
    else_patch: Option<usize>,
}

impl Frame {
    fn label_types(&self) -> &[ValueType] {
        if self.kind == Kind::Loop {
            &self.params
        } else {
            &self.results
        }
    }
}

/// Where an operand's value currently is.
#[derive(Clone, Copy, PartialEq)]
enum Loc {
    /// In the slot belonging to its stack position.
    Own,
    /// Still in a local: `local.get` has not copied it.
    Local(u32),
    /// Not written anywhere yet.
    Const(u64),
}

#[derive(Clone, Copy)]
struct Operand {
    /// `None` is the unknown type found in unreachable code.
    t: Option<ValueType>,
    loc: Loc,
}

/// An operand taken off the stack, with the position it had.
#[derive(Clone, Copy)]
struct Popped {
    operand: Operand,
    depth: usize,
}

struct FuncCompiler<'a, 'b> {
    c: &'b Context<'a>,
    locals: Vec<ValueType>,
    stack: Vec<Operand>,
    frames: Vec<Frame>,
    ops: Vec<Op>,
    max_height: usize,
    /// The op that just wrote an operand to its own slot, and that slot, if
    /// nothing can jump in after it. `local.set` can retarget such an op.
    last_result: Option<(usize, u32)>,
}

impl<'a, 'b> FuncCompiler<'a, 'b> {
    /// The slot belonging to stack position `depth`.
    fn own_slot(&self, depth: usize) -> u32 {
        (self.locals.len() + depth) as u32
    }

    fn push_operand(&mut self, operand: Operand) {
        self.stack.push(operand);
        self.max_height = self.max_height.max(self.stack.len());
        if self.stack.len() > LAZY_DEPTH {
            self.materialize(self.stack.len() - 1);
        }
    }

    fn push(&mut self, t: ValueType) {
        self.push_operand(Operand { t: Some(t), loc: Loc::Own });
    }

    fn push_all(&mut self, types: &[ValueType]) {
        for t in types {
            self.push(*t);
        }
    }

    /// Pushes a result and emits the op that writes it.
    fn produce(&mut self, t: ValueType, op: impl FnOnce(u32) -> Op) {
        let dst = self.own_slot(self.stack.len());
        self.last_result = Some((self.ops.len(), dst));
        self.ops.push(op(dst));
        self.push(t);
    }

    fn write(&mut self, dst: u32, loc: Loc, depth: usize) {
        match loc {
            Loc::Own => {
                let src = self.own_slot(depth);
                if src != dst {
                    self.ops.push(Op::Copy { dst, src });
                }
            }
            Loc::Local(src) => {
                if src != dst {
                    self.ops.push(Op::Copy { dst, src });
                }
            }
            Loc::Const(value) => self.ops.push(Op::Const { dst, value }),
        }
    }

    /// Makes sure the operand at `depth` is in its own slot.
    fn materialize(&mut self, depth: usize) {
        let loc = self.stack[depth].loc;
        if loc != Loc::Own {
            self.write(self.own_slot(depth), loc, depth);
            self.stack[depth].loc = Loc::Own;
        }
    }

    /// Materializes the top `count` operands and returns the first's slot.
    fn materialize_top(&mut self, count: usize) -> u32 {
        let first = self.stack.len().saturating_sub(count);
        for depth in first..self.stack.len() {
            self.materialize(depth);
        }
        self.own_slot(first)
    }

    /// Done before entering a block, so that every path through it agrees on
    /// where the operands are.
    fn materialize_all(&mut self) {
        for depth in 0..self.stack.len().min(LAZY_DEPTH) {
            self.materialize(depth);
        }
    }

    /// The slot to read a popped operand from.
    fn slot(&mut self, popped: Popped) -> u32 {
        match popped.operand.loc {
            Loc::Own => self.own_slot(popped.depth),
            Loc::Local(x) => x,
            Loc::Const(value) => {
                let dst = self.own_slot(popped.depth);
                self.ops.push(Op::Const { dst, value });
                dst
            }
        }
    }

    fn pop_any(&mut self) -> Result<Popped> {
        let frame = match self.frames.last() {
            Some(f) => f,
            None => return invalid("unexpected instruction after end"),
        };
        if self.stack.len() == frame.height {
            if frame.unreachable {
                let operand = Operand { t: None, loc: Loc::Own };
                return Ok(Popped { operand, depth: self.stack.len() });
            }
            return invalid("type mismatch");
        }
        match self.stack.pop() {
            Some(operand) => Ok(Popped { operand, depth: self.stack.len() }),
            None => invalid("type mismatch"),
        }
    }

    fn pop(&mut self, expected: ValueType) -> Result<Popped> {
        let popped = self.pop_any()?;
        match popped.operand.t {
            Some(t) if t != expected => invalid("type mismatch"),
            _ => Ok(popped),
        }
    }

    fn pop_all(&mut self, types: &[ValueType]) -> Result<Vec<Popped>> {
        let mut popped = vec![];
        for t in types.iter().rev() {
            popped.push(self.pop(*t)?);
        }
        popped.reverse();
        Ok(popped)
    }

    /// Pops an `i32` and returns the slot to read it from.
    fn pop_index(&mut self) -> Result<u32> {
        let popped = self.pop(I32)?;
        Ok(self.slot(popped))
    }

    /// Pops operands that an op reads from consecutive slots.
    fn pop_contiguous(&mut self, types: &[ValueType]) -> Result<u32> {
        let at = self.materialize_top(types.len());
        self.pop_all(types)?;
        Ok(at)
    }

    fn set_local(&mut self, x: u32, value: Popped) {
        // Operands still reading the old value of the local must save it first.
        for depth in 0..self.stack.len().min(LAZY_DEPTH) {
            if self.stack[depth].loc == Loc::Local(x) {
                self.materialize(depth);
            }
        }
        if value.operand.loc == Loc::Own {
            let own = self.own_slot(value.depth);
            if self.last_result == Some((self.ops.len().wrapping_sub(1), own)) {
                if let Some(dst) = self.ops.last_mut().and_then(Op::destination) {
                    *dst = x;
                    self.last_result = None;
                    return;
                }
            }
        }
        self.write(x, value.operand.loc, value.depth);
    }

    fn set_unreachable(&mut self) -> Result<()> {
        match self.frames.last_mut() {
            Some(frame) => {
                self.stack.truncate(frame.height);
                frame.unreachable = true;
                Ok(())
            }
            None => invalid("unexpected instruction after end"),
        }
    }

    fn open(&mut self, kind: Kind, params: Vec<ValueType>, results: Vec<ValueType>) {
        let height = self.stack.len();
        self.push_all(&params);
        // A loop's start is a jump target.
        self.last_result = None;
        self.frames.push(Frame {
            kind,
            params,
            results,
            height,
            unreachable: false,
            start: self.ops.len() as u32,
            patches: vec![],
            else_patch: None,
        });
    }

    /// Pops the innermost frame after checking it left exactly its results.
    fn close(&mut self) -> Result<Frame> {
        let results = match self.frames.last() {
            Some(f) => f.results.clone(),
            None => return invalid("unexpected instruction after end"),
        };
        self.pop_all(&results)?;
        match self.frames.pop() {
            Some(f) if self.stack.len() == f.height => Ok(f),
            _ => invalid("type mismatch"),
        }
    }

    fn block_type(&self, bt: &BlockType) -> Result<(Vec<ValueType>, Vec<ValueType>)> {
        Ok(match bt {
            BlockType::Empty => (vec![], vec![]),
            BlockType::Value { t } => (vec![], vec![*t]),
            BlockType::Index { i } => {
                let t = self.c.func_type(*i)?;
                (t.params.clone(), t.results.clone())
            }
        })
    }

    fn frame_index(&self, label: usize) -> Result<usize> {
        if label >= self.frames.len() {
            return invalid("unknown label");
        }
        Ok(self.frames.len() - 1 - label)
    }

    /// Builds the branch for `label`, whose values are on top of the stack and
    /// already materialized. `slot` identifies the branch within the op about
    /// to be emitted so its target can be filled in at `end`.
    fn branch(&mut self, label: usize, slot: usize) -> Result<Branch> {
        let index = self.frame_index(label)?;
        let keep = self.frames[index].label_types().len();
        let src = self.own_slot(self.stack.len().saturating_sub(keep));
        let dst = self.own_slot(self.frames[index].height);
        let at = self.ops.len();
        let frame = &mut self.frames[index];
        let branch = Branch { target: frame.start, keep: keep as u32, src, dst };
        if frame.kind != Kind::Loop {
            frame.patches.push((at, slot));
        }
        Ok(branch)
    }

    fn label_types(&self, label: usize) -> Result<Vec<ValueType>> {
        Ok(self.frames[self.frame_index(label)?].label_types().to_vec())
    }

    fn patch(&mut self, at: usize, slot: usize) {
        let here = self.ops.len() as u32;
        self.last_result = None;
        match &mut self.ops[at] {
            Op::Jump(t) => *t = here,
            Op::JumpIfZero { target, .. } | Op::JumpIfNonZero { target, .. } => *target = here,
            Op::Br(b) | Op::BrIf { branch: b, .. } => b.target = here,
            Op::BrTable { table, .. } => table[slot].target = here,
            _ => unreachable!("patched a non branching op"),
        }
    }

    fn local(&self, x: usize) -> Result<ValueType> {
        match self.locals.get(x) {
            Some(t) => Ok(*t),
            None => invalid("unknown local"),
        }
    }

    fn global(&self, x: usize) -> Result<(ValueType, bool)> {
        match self.c.globals.get(x) {
            Some(g) => Ok(*g),
            None => invalid("unknown global"),
        }
    }

    fn body(&mut self, results: &[ValueType], instructions: &[Inst]) -> Result<()> {
        self.open(Kind::Function, vec![], results.to_vec());
        for inst in instructions {
            if self.frames.is_empty() {
                return invalid("unexpected instruction after end");
            }
            self.step(inst)?;
        }
        if !self.frames.is_empty() {
            return invalid("unclosed block");
        }
        Ok(())
    }

    fn step(&mut self, inst: &Inst) -> Result<()> {
        let c = self.c;
        match inst {
            Inst::Unreachable => {
                self.ops.push(Op::Unreachable);
                self.set_unreachable()?;
            }
            Inst::Nop => {}
            Inst::Block { block_type } | Inst::Loop { block_type } => {
                let (params, results) = self.block_type(block_type)?;
                self.materialize_all();
                self.pop_all(&params)?;
                let kind = match inst {
                    Inst::Loop { .. } => Kind::Loop,
                    _ => Kind::Block,
                };
                self.open(kind, params, results);
            }
            Inst::If { block_type } => {
                let (params, results) = self.block_type(block_type)?;
                let cond = self.pop_index()?;
                self.materialize_all();
                self.pop_all(&params)?;
                let at = self.ops.len();
                self.ops.push(Op::JumpIfZero { cond, target: 0 });
                self.open(Kind::If, params, results);
                if let Some(frame) = self.frames.last_mut() {
                    frame.else_patch = Some(at);
                }
            }
            Inst::Else => {
                self.materialize_results();
                let mut frame = self.close()?;
                if frame.kind != Kind::If {
                    return invalid("else without matching if");
                }
                // The `then` arm skips over the `else` arm.
                frame.patches.push((self.ops.len(), 0));
                self.ops.push(Op::Jump(0));
                if let Some(at) = frame.else_patch.take() {
                    self.patch(at, 0);
                }
                frame.kind = Kind::Else;
                frame.unreachable = false;
                self.push_all(&frame.params);
                self.frames.push(frame);
            }
            Inst::End => {
                // Before patching: branches arrive with values already in place.
                self.materialize_results();
                let frame = self.close()?;
                if let Some(at) = frame.else_patch {
                    // A missing `else` passes the parameters straight through.
                    if frame.params != frame.results {
                        return invalid("type mismatch");
                    }
                    self.patch(at, 0);
                }
                for (at, slot) in &frame.patches {
                    self.patch(*at, *slot);
                }
                self.last_result = None;
                if frame.kind == Kind::Function {
                    let src = self.own_slot(0);
                    self.ops.push(Op::Return { src });
                }
                self.push_all(&frame.results);
            }
            Inst::Br { l } => {
                let types = self.label_types(*l)?;
                self.materialize_top(types.len());
                let branch = self.branch(*l, 0)?;
                self.pop_all(&types)?;
                self.ops.push(if branch.moves_values() {
                    Op::Br(branch)
                } else {
                    Op::Jump(branch.target)
                });
                self.set_unreachable()?;
            }
            Inst::BrIf { l } => {
                let cond = self.pop_index()?;
                let types = self.label_types(*l)?;
                self.materialize_top(types.len());
                let branch = self.branch(*l, 0)?;
                self.pop_all(&types)?;
                self.push_all(&types);
                self.ops.push(if branch.moves_values() {
                    Op::BrIf { cond, branch }
                } else {
                    Op::JumpIfNonZero { cond, target: branch.target }
                });
            }
            Inst::BrTable { labels, label_id } => {
                let index = self.pop_index()?;
                let arity = self.label_types(*label_id)?.len();
                self.materialize_top(arity);
                let mut table = vec![];
                for (slot, l) in labels.iter().chain(Some(label_id)).enumerate() {
                    let types = self.label_types(*l)?;
                    if types.len() != arity {
                        return invalid("type mismatch");
                    }
                    table.push(self.branch(*l, slot)?);
                    let popped = self.pop_all(&types)?;
                    for p in popped {
                        self.push_operand(p.operand);
                    }
                }
                self.ops.push(Op::BrTable { index, table: table.into_boxed_slice() });
                self.set_unreachable()?;
            }
            Inst::Return => {
                let results = match self.frames.first() {
                    Some(f) => f.results.clone(),
                    None => return invalid("unexpected return"),
                };
                let src = self.pop_contiguous(&results)?;
                self.ops.push(Op::Return { src });
                self.set_unreachable()?;
            }
            Inst::Call { x } => {
                let t = c.func(*x)?;
                let base = self.pop_contiguous(&t.params)?;
                self.ops.push(Op::Call { func: *x, base });
                self.push_all(&t.results);
            }
            Inst::CallIndirect { type_index, table } => {
                if c.table(*table)? != FuncRef {
                    return invalid("type mismatch");
                }
                let t = c.func_type(*type_index as usize)?;
                let index = self.pop_index()?;
                let base = self.pop_contiguous(&t.params)?;
                let (type_index, table) = (*type_index, *table);
                self.ops.push(Op::CallIndirect { type_index, table, index, base });
                self.push_all(&t.results);
            }
            Inst::Drop => {
                self.pop_any()?;
            }
            Inst::Select => {
                let cond = self.pop_index()?;
                let second = self.pop_any()?;
                let first = self.pop_any()?;
                let (a, b) = (first.operand.t, second.operand.t);
                let numeric = |t: Option<ValueType>| !matches!(t, Some(FuncRef) | Some(ExternRef));
                if !numeric(a) || !numeric(b) || (a.is_some() && b.is_some() && a != b) {
                    return invalid("type mismatch");
                }
                self.select(a.or(b), first, second, cond);
            }
            Inst::SelectT { types } => {
                if types.len() != 1 {
                    return invalid("invalid result arity");
                }
                let cond = self.pop_index()?;
                let second = self.pop(types[0])?;
                let first = self.pop(types[0])?;
                self.select(Some(types[0]), first, second, cond);
            }
            Inst::LocalGet { x } => {
                let t = self.local(*x)?;
                self.push_operand(Operand { t: Some(t), loc: Loc::Local(*x as u32) });
            }
            Inst::LocalSet { x } => {
                let t = self.local(*x)?;
                let value = self.pop(t)?;
                self.set_local(*x as u32, value);
            }
            Inst::LocalTee { x } => {
                let t = self.local(*x)?;
                let value = self.pop(t)?;
                self.set_local(*x as u32, value);
                self.push_operand(Operand { t: Some(t), loc: Loc::Local(*x as u32) });
            }
            Inst::GlobalGet { x } => {
                let (t, _) = self.global(*x)?;
                let global = *x as u32;
                self.produce(t, |dst| Op::GlobalGet { dst, global });
            }
            Inst::GlobalSet { x } => {
                let (t, mutable) = self.global(*x)?;
                if !mutable {
                    return invalid("global is immutable");
                }
                let value = self.pop(t)?;
                let src = self.slot(value);
                self.ops.push(Op::GlobalSet { src, global: *x as u32 });
            }
            Inst::TableGet { x } => {
                let t = c.table(*x)?;
                let index = self.pop_index()?;
                self.produce(t, |dst| Op::TableGet { dst, index, table: *x });
            }
            Inst::TableSet { x } => {
                let t = c.table(*x)?;
                let value = self.pop(t)?;
                let value = self.slot(value);
                let index = self.pop_index()?;
                self.ops.push(Op::TableSet { index, value, table: *x });
            }
            Inst::Load { op, align, offset } => {
                c.memory()?;
                let (t, width) = op.info();
                check_alignment(*align, width)?;
                let address = self.pop_index()?;
                self.produce(t, |dst| Op::load(*op, dst, address, *offset));
            }
            Inst::Store { op, align, offset } => {
                c.memory()?;
                let (t, width) = op.info();
                check_alignment(*align, width)?;
                let value = self.pop(t)?;
                let value = self.slot(value);
                let address = self.pop_index()?;
                self.ops.push(Op::store(*op, address, value, *offset));
            }
            Inst::MemorySize => {
                c.memory()?;
                self.produce(I32, |dst| Op::MemorySize { dst });
            }
            Inst::MemoryGrow => {
                c.memory()?;
                let delta = self.pop_index()?;
                self.produce(I32, |dst| Op::MemoryGrow { dst, delta });
            }
            Inst::I32Const { n } => self.constant(I32, *n as u32 as u64),
            Inst::I64Const { n } => self.constant(I64, *n as u64),
            Inst::F32Const { bits } => self.constant(F32, *bits as u64),
            Inst::F64Const { bits } => self.constant(F64, *bits),
            Inst::Num(op) => {
                let (params, result) = op.signature();
                let popped = self.pop_all(params)?;
                let slots: Vec<u32> = popped.into_iter().map(|p| self.slot(p)).collect();
                self.produce(result, |dst| Op::numeric(*op, dst, &slots));
            }
            Inst::RefNull { t } => self.constant(*t, 0),
            Inst::RefIsNull => {
                let value = self.pop_any()?;
                if !matches!(value.operand.t, None | Some(FuncRef) | Some(ExternRef)) {
                    return invalid("type mismatch");
                }
                let src = self.slot(value);
                self.produce(I32, |dst| Op::RefIsNull { dst, src });
            }
            Inst::RefFunc { x } => {
                c.func(*x)?;
                if !c.refs.contains(x) {
                    return invalid("undeclared function reference");
                }
                self.produce(FuncRef, |dst| Op::RefFunc { dst, func: *x });
            }
            Inst::MemoryInit { data } => {
                c.memory()?;
                c.data(*data)?;
                let at = self.pop_contiguous(&[I32, I32, I32])?;
                self.ops.push(Op::MemoryInit { data: *data, at });
            }
            Inst::DataDrop { data } => {
                c.data(*data)?;
                self.ops.push(Op::DataDrop(*data));
            }
            Inst::MemoryCopy | Inst::MemoryFill => {
                c.memory()?;
                let at = self.pop_contiguous(&[I32, I32, I32])?;
                self.ops.push(match inst {
                    Inst::MemoryCopy => Op::MemoryCopy { at },
                    _ => Op::MemoryFill { at },
                });
            }
            Inst::TableInit { elem, table } => {
                if c.table(*table)? != c.element(*elem)? {
                    return invalid("type mismatch");
                }
                let at = self.pop_contiguous(&[I32, I32, I32])?;
                self.ops.push(Op::TableInit { elem: *elem, table: *table, at });
            }
            Inst::ElemDrop { elem } => {
                c.element(*elem)?;
                self.ops.push(Op::ElemDrop(*elem));
            }
            Inst::TableCopy { dst, src } => {
                if c.table(*dst)? != c.table(*src)? {
                    return invalid("type mismatch");
                }
                let at = self.pop_contiguous(&[I32, I32, I32])?;
                self.ops.push(Op::TableCopy { dst: *dst, src: *src, at });
            }
            Inst::TableGrow { x } => {
                let t = c.table(*x)?;
                let at = self.pop_contiguous(&[t, I32])?;
                self.ops.push(Op::TableGrow { table: *x, at });
                self.push(I32);
            }
            Inst::TableSize { x } => {
                c.table(*x)?;
                self.produce(I32, |dst| Op::TableSize { dst, table: *x });
            }
            Inst::TableFill { x } => {
                let t = c.table(*x)?;
                let at = self.pop_contiguous(&[I32, t, I32])?;
                self.ops.push(Op::TableFill { table: *x, at });
            }
        }
        Ok(())
    }

    /// Puts the current block's results where code after it expects them.
    fn materialize_results(&mut self) {
        if let Some(count) = self.frames.last().map(|f| f.results.len()) {
            self.materialize_top(count);
        }
    }

    fn select(&mut self, t: Option<ValueType>, first: Popped, second: Popped, cond: u32) {
        let a = self.slot(first);
        let b = self.slot(second);
        let dst = self.own_slot(self.stack.len());
        self.last_result = Some((self.ops.len(), dst));
        self.ops.push(Op::Select { dst, a, b, cond });
        self.push_operand(Operand { t, loc: Loc::Own });
    }

    fn constant(&mut self, t: ValueType, value: u64) {
        self.push_operand(Operand { t: Some(t), loc: Loc::Const(value) });
    }
}

fn check_alignment(align: u32, width: u32) -> Result<()> {
    if align >= 32 || (1u32 << align) > width {
        return invalid("alignment must not be larger than natural");
    }
    Ok(())
}
