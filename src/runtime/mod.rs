//! Instantiation and the public embedding API.

mod interpreter;

use std::collections::HashMap;
use std::rc::Rc;

use crate::error::{Error, Result, Trap};
use crate::instructions::Inst;
use crate::jit::{self, NativeFunc};
use crate::module::Module;
use crate::sections::data_section::Data;
use crate::sections::element_section::ElementMode;
use crate::sections::export_section::ExportDesc;
use crate::sections::import_section::ImportDesc;
use crate::types::{FuncType, ValueType};
use crate::compile::CompiledFunc;

pub const PAGE_SIZE: usize = 65536;
/// Implementation limit on table growth.
const MAX_TABLE_SIZE: u64 = 10_000_000;

/// A wasm value as seen by the host.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Value {
    I32(i32),
    I64(i64),
    F32(f32),
    F64(f64),
    /// A function address in the store.
    FuncRef(Option<usize>),
    /// An opaque host handle.
    ExternRef(Option<u32>),
}

impl Value {
    pub fn value_type(&self) -> ValueType {
        match self {
            Value::I32(_) => ValueType::I32,
            Value::I64(_) => ValueType::I64,
            Value::F32(_) => ValueType::F32,
            Value::F64(_) => ValueType::F64,
            Value::FuncRef(_) => ValueType::FuncRef,
            Value::ExternRef(_) => ValueType::ExternRef,
        }
    }

    // References are stored as index + 1 so that 0 is null.
    fn to_slot(self) -> u64 {
        match self {
            Value::I32(v) => v as u32 as u64,
            Value::I64(v) => v as u64,
            Value::F32(v) => v.to_bits() as u64,
            Value::F64(v) => v.to_bits(),
            Value::FuncRef(r) => r.map_or(0, |a| a as u64 + 1),
            Value::ExternRef(r) => r.map_or(0, |a| a as u64 + 1),
        }
    }

    fn from_slot(slot: u64, t: ValueType) -> Value {
        match t {
            ValueType::I32 => Value::I32(slot as i32),
            ValueType::I64 => Value::I64(slot as i64),
            ValueType::F32 => Value::F32(f32::from_bits(slot as u32)),
            ValueType::F64 => Value::F64(f64::from_bits(slot)),
            ValueType::FuncRef => Value::FuncRef(slot.checked_sub(1).map(|a| a as usize)),
            ValueType::ExternRef => Value::ExternRef(slot.checked_sub(1).map(|a| a as u32)),
            ValueType::V128 => unreachable!("rejected by validation"),
        }
    }
}

/// Something that can be imported or exported, by its address in the store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Extern {
    Func(usize),
    Table(usize),
    Memory(usize),
    Global(usize),
}

/// A handle to an instantiated module.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Instance(usize);

/// What a host function can see of the module calling it.
pub struct Caller<'a> {
    /// The calling module's memory, empty if it has none.
    pub memory: &'a mut [u8],
}

pub type HostFunc = Box<dyn FnMut(Caller, &[Value]) -> std::result::Result<Vec<Value>, Trap>>;

pub(crate) enum FuncKind {
    Wasm { instance: usize, code: Rc<CompiledFunc>, native: Option<NativeFunc> },
    Host(usize),
}

pub(crate) struct FuncInst {
    pub(crate) ty: Rc<FuncType>,
    pub(crate) kind: FuncKind,
}

pub(crate) struct TableInst {
    pub(crate) ref_type: ValueType,
    pub(crate) elements: Vec<u64>,
    pub(crate) max: Option<u32>,
}

impl TableInst {
    /// Returns the old size, or `None` if the table cannot grow that far.
    pub(crate) fn grow(&mut self, delta: u32, init: u64) -> Option<u32> {
        let old = self.elements.len() as u64;
        let new = old + delta as u64;
        if new > self.max.map_or(u32::MAX as u64, u64::from) || new > MAX_TABLE_SIZE {
            return None;
        }
        self.elements.resize(new as usize, init);
        Some(old as u32)
    }
}

pub(crate) struct MemoryInst {
    pub(crate) data: Vec<u8>,
    pub(crate) max: Option<u32>,
}

impl MemoryInst {
    pub(crate) fn pages(&self) -> u32 {
        (self.data.len() / PAGE_SIZE) as u32
    }

    /// Returns the old page count, or `None` if the memory cannot grow.
    pub(crate) fn grow(&mut self, delta: u32) -> Option<u32> {
        let old = self.pages();
        let new = old as u64 + delta as u64;
        if new > self.max.unwrap_or(65536) as u64 {
            return None;
        }
        let bytes = new as usize * PAGE_SIZE;
        self.data.try_reserve(bytes - self.data.len()).ok()?;
        self.data.resize(bytes, 0);
        Some(old)
    }
}

pub(crate) struct GlobalInst {
    pub(crate) ty: ValueType,
    pub(crate) mutable: bool,
    pub(crate) value: u64,
}

#[derive(Default)]
pub(crate) struct InstanceData {
    pub(crate) types: Vec<Rc<FuncType>>,
    /// The store's id for each of `types`.
    pub(crate) type_ids: Vec<u32>,
    pub(crate) funcs: Vec<usize>,
    pub(crate) tables: Vec<usize>,
    pub(crate) memories: Vec<usize>,
    pub(crate) globals: Vec<usize>,
    /// Dropped segments are left empty.
    pub(crate) elements: Vec<Vec<u64>>,
    pub(crate) datas: Vec<Rc<[u8]>>,
    exports: HashMap<String, Extern>,
}

/// Owns all runtime state. Instances in one store can link to each other.
#[derive(Default)]
pub struct Store {
    pub(crate) funcs: Vec<FuncInst>,
    /// What compiled code knows about each of `funcs`.
    pub(crate) entries: Vec<jit::FuncEntry>,
    /// The distinct signatures seen, by id.
    signatures: Vec<FuncType>,
    pub(crate) tables: Vec<TableInst>,
    pub(crate) memories: Vec<MemoryInst>,
    pub(crate) globals: Vec<GlobalInst>,
    pub(crate) instances: Vec<InstanceData>,
    pub(crate) hosts: Vec<HostFunc>,
    /// Created when first needed.
    pub(crate) jit: Option<jit::Context>,
    /// The value stack, kept between calls.
    stack: Vec<u64>,
}

fn link_error<T>(message: String) -> Result<T> {
    Err(Error::Link(message))
}

/// Whether limits `(size, max)` satisfy the declared import limits.
fn limits_match(size: u64, max: Option<u32>, wanted: &[u32]) -> bool {
    size >= wanted[0] as u64
        && match (wanted.get(1), max) {
            (None, _) => true,
            (Some(w), Some(m)) => m <= *w,
            (Some(_), None) => false,
        }
}

impl Store {
    pub fn new() -> Store {
        Store::default()
    }

    pub fn host_func(&mut self, ty: FuncType, func: HostFunc) -> Extern {
        self.hosts.push(func);
        let kind = FuncKind::Host(self.hosts.len() - 1);
        Extern::Func(self.add_func(Rc::new(ty), kind))
    }

    /// An equal signature always gets the same id.
    fn type_id(&mut self, ty: &FuncType) -> u32 {
        let known = self.signatures.iter().position(|s| s == ty);
        known.unwrap_or_else(|| {
            self.signatures.push(ty.clone());
            self.signatures.len() - 1
        }) as u32
    }

    /// Returns the new function's address.
    fn add_func(&mut self, ty: Rc<FuncType>, kind: FuncKind) -> usize {
        let (code, instance) = match &kind {
            FuncKind::Wasm { instance, native, .. } => {
                let code = native.as_ref().map_or(std::ptr::null(), NativeFunc::address);
                (code, *instance as u32)
            }
            FuncKind::Host(_) => (std::ptr::null(), u32::MAX),
        };
        let type_id = self.type_id(&ty);
        self.entries.push(jit::FuncEntry { code, type_id, instance });
        self.funcs.push(FuncInst { ty, kind });
        self.funcs.len() - 1
    }

    /// A memory the host creates for modules to import. Sizes are in pages.
    pub fn memory(&mut self, min: u32, max: Option<u32>) -> Extern {
        self.memories.push(MemoryInst { data: vec![0; min as usize * PAGE_SIZE], max });
        Extern::Memory(self.memories.len() - 1)
    }

    pub fn table(&mut self, ref_type: ValueType, min: u32, max: Option<u32>) -> Extern {
        self.tables.push(TableInst { ref_type, elements: vec![0; min as usize], max });
        Extern::Table(self.tables.len() - 1)
    }

    pub fn global(&mut self, value: Value, mutable: bool) -> Extern {
        self.globals.push(GlobalInst { ty: value.value_type(), mutable, value: value.to_slot() });
        Extern::Global(self.globals.len() - 1)
    }

    pub fn export(&self, instance: Instance, name: &str) -> Option<Extern> {
        self.instances[instance.0].exports.get(name).copied()
    }

    pub fn exports(&self, instance: Instance) -> impl Iterator<Item = (&str, Extern)> {
        self.instances[instance.0].exports.iter().map(|(n, e)| (n.as_str(), *e))
    }

    /// The type of a function address.
    pub fn func_type(&self, func: usize) -> &FuncType {
        &self.funcs[func].ty
    }

    pub fn global_value(&self, global: usize) -> Value {
        let g = &self.globals[global];
        Value::from_slot(g.value, g.ty)
    }

    /// Calls the function at address `func`.
    pub fn invoke(&mut self, func: usize, args: &[Value]) -> Result<Vec<Value>> {
        let ty = self.funcs[func].ty.clone();
        if args.len() != ty.params.len()
            || args.iter().zip(&ty.params).any(|(a, t)| a.value_type() != *t)
        {
            return link_error(format!("arguments do not match {:?}", ty));
        }
        let slots: Vec<u64> = args.iter().map(|a| a.to_slot()).collect();
        let results = self.run(func, &slots)?;
        Ok(results.into_iter().zip(&ty.results).map(|(s, t)| Value::from_slot(s, *t)).collect())
    }

    pub fn invoke_export(&mut self, instance: Instance, name: &str, args: &[Value]) -> Result<Vec<Value>> {
        match self.export(instance, name) {
            Some(Extern::Func(f)) => self.invoke(f, args),
            _ => link_error(format!("no exported function named {:?}", name)),
        }
    }

    fn evaluate(&self, instance: &InstanceData, expression: &[Inst]) -> u64 {
        match &expression[0] {
            Inst::I32Const { n } => *n as u32 as u64,
            Inst::I64Const { n } => *n as u64,
            Inst::F32Const { bits } => *bits as u64,
            Inst::F64Const { bits } => *bits,
            Inst::RefNull { .. } => 0,
            Inst::RefFunc { x } => instance.funcs[*x as usize] as u64 + 1,
            Inst::GlobalGet { x } => self.globals[instance.globals[*x]].value,
            other => unreachable!("validated constant expression: {:?}", other),
        }
    }

    /// Links, allocates and initialises a module, then runs its start function.
    /// `imports` must be in the order of the module's import section.
    fn instantiate(&mut self, module: &Module, imports: &[Extern]) -> Result<Instance> {
        let m = &module.contents;
        let mut data = InstanceData {
            types: m.types.iter().cloned().map(Rc::new).collect(),
            ..InstanceData::default()
        };

        // Check every import before allocating anything.
        for (import, value) in m.imports.iter().zip(imports) {
            let matches = match (&import.desc, *value) {
                (ImportDesc::Function { type_id }, Extern::Func(a)) => {
                    data.funcs.push(a);
                    *self.funcs[a].ty == m.types[*type_id as usize]
                }
                (ImportDesc::Table { ref_type, limits }, Extern::Table(a)) => {
                    data.tables.push(a);
                    let t = &self.tables[a];
                    t.ref_type == *ref_type && limits_match(t.elements.len() as u64, t.max, limits)
                }
                (ImportDesc::Memory { limits }, Extern::Memory(a)) => {
                    data.memories.push(a);
                    let mem = &self.memories[a];
                    limits_match(mem.pages() as u64, mem.max, limits)
                }
                (ImportDesc::Global { val_type, mutable }, Extern::Global(a)) => {
                    data.globals.push(a);
                    let g = &self.globals[a];
                    g.ty == *val_type && g.mutable == *mutable
                }
                _ => false,
            };
            if !matches {
                return link_error(format!(
                    "incompatible import type for {}.{}",
                    import.module_name, import.name
                ));
            }
        }

        // Allocate. This is the only step that can fail for lack of memory.
        let mut new_memories = vec![];
        for memory in &m.memories {
            let mut inst = MemoryInst { data: vec![], max: memory.limits.get(1).copied() };
            if inst.grow(memory.limits[0]).is_none() {
                return link_error("cannot allocate memory".into());
            }
            new_memories.push(inst);
        }
        if m.tables.iter().any(|t| t.limits[0] as u64 > MAX_TABLE_SIZE) {
            return link_error("table too large".into());
        }

        let index = self.instances.len();
        data.type_ids = m.types.iter().map(|t| self.type_id(t)).collect();
        let functions = m.functions.iter().zip(&module.code).zip(&module.native);
        for ((type_index, code), native) in functions {
            let kind = FuncKind::Wasm {
                instance: index,
                code: code.clone(),
                native: native.clone(),
            };
            let ty = data.types[*type_index].clone();
            data.funcs.push(self.add_func(ty, kind));
        }
        for table in &m.tables {
            data.tables.push(self.tables.len());
            self.tables.push(TableInst {
                ref_type: table.ref_type,
                elements: vec![0; table.limits[0] as usize],
                max: table.limits.get(1).copied(),
            });
        }
        for memory in new_memories {
            data.memories.push(self.memories.len());
            self.memories.push(memory);
        }
        for global in &m.globals {
            let value = self.evaluate(&data, &global.expression);
            data.globals.push(self.globals.len());
            self.globals.push(GlobalInst { ty: global.value_type, mutable: global.mutable, value });
        }
        for element in &m.elements {
            let items = element.init.iter().map(|e| self.evaluate(&data, e)).collect();
            data.elements.push(items);
        }
        for segment in &m.datas {
            let bytes = match segment {
                Data::Passive { data_string }
                | Data::ActiveExpression { data_string, .. }
                | Data::ActiveSpecified { data_string, .. } => data_string,
            };
            data.datas.push(bytes.as_slice().into());
        }
        for export in &m.exports {
            let value = match export.desc {
                ExportDesc::Function { index } => Extern::Func(data.funcs[index]),
                ExportDesc::Table { index } => Extern::Table(data.tables[index]),
                ExportDesc::Memory { index } => Extern::Memory(data.memories[index]),
                ExportDesc::Global { index } => Extern::Global(data.globals[index]),
            };
            data.exports.insert(export.name.clone(), value);
        }
        self.instances.push(data);

        // Copy active segments. A trap here keeps the writes made so far.
        for (i, element) in m.elements.iter().enumerate() {
            match &element.mode {
                ElementMode::Active { table, offset } => {
                    let at = self.evaluate(&self.instances[index], offset) as u32 as usize;
                    let address = self.instances[index].tables[*table as usize];
                    let items = std::mem::take(&mut self.instances[index].elements[i]);
                    self.tables[address]
                        .elements
                        .get_mut(at..)
                        .and_then(|t| t.get_mut(..items.len()))
                        .ok_or(Trap::TableOutOfBounds)?
                        .copy_from_slice(&items);
                }
                ElementMode::Declarative => self.instances[index].elements[i].clear(),
                ElementMode::Passive => {}
            }
        }
        for (i, segment) in m.datas.iter().enumerate() {
            let offset = match segment {
                Data::Passive { .. } => continue,
                Data::ActiveExpression { expression, .. }
                | Data::ActiveSpecified { expression, .. } => expression,
            };
            let at = self.evaluate(&self.instances[index], offset) as u32 as usize;
            let address = self.instances[index].memories[0];
            let bytes = std::mem::replace(&mut self.instances[index].datas[i], Vec::new().into());
            self.memories[address]
                .data
                .get_mut(at..)
                .and_then(|d| d.get_mut(..bytes.len()))
                .ok_or(Trap::MemoryOutOfBounds)?
                .copy_from_slice(&bytes);
        }

        if let Some(start) = m.start {
            let func = self.instances[index].funcs[start];
            self.invoke(func, &[])?;
        }
        Ok(Instance(index))
    }
}

/// Names that modules can import from.
#[derive(Default)]
pub struct Linker {
    definitions: HashMap<(String, String), Extern>,
}

impl Linker {
    pub fn new() -> Linker {
        Linker::default()
    }

    pub fn define(&mut self, module: &str, name: &str, value: Extern) {
        self.definitions.insert((module.to_string(), name.to_string()), value);
    }

    /// Makes all exports of `instance` importable under `module`.
    pub fn register(&mut self, store: &Store, module: &str, instance: Instance) {
        for (name, value) in store.exports(instance) {
            self.define(module, name, value);
        }
    }

    pub fn instantiate(&self, store: &mut Store, module: &Module) -> Result<Instance> {
        let mut imports = vec![];
        for import in &module.contents.imports {
            let key = (import.module_name.clone(), import.name.clone());
            match self.definitions.get(&key) {
                Some(value) => imports.push(*value),
                None => return link_error(format!("unknown import {}.{}", key.0, key.1)),
            }
        }
        store.instantiate(module, &imports)
    }

    /// Imports the module wants that are not defined, with function types.
    pub(crate) fn missing_functions<'m>(&self, module: &'m Module) -> Vec<(&'m str, &'m str, &'m FuncType)> {
        let m = &module.contents;
        m.imports
            .iter()
            .filter_map(|i| match i.desc {
                ImportDesc::Function { type_id }
                    if !self.definitions.contains_key(&(i.module_name.clone(), i.name.clone())) =>
                {
                    Some((i.module_name.as_str(), i.name.as_str(), &m.types[type_id as usize]))
                }
                _ => None,
            })
            .collect()
    }
}
