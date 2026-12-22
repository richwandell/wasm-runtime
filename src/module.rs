//! A decoded and validated module, ready to be instantiated any number of times.

use std::rc::Rc;

use crate::error::{malformed, Result};
use crate::instructions::Inst;
use crate::jit::{self, NativeFunc};
use crate::sections::data_section::Data;
use crate::sections::element_section::Element;
use crate::sections::export_section::Export;
use crate::sections::global_section::Global;
use crate::sections::import_section::{Import, ImportDesc};
use crate::sections::memory_section::Memory;
use crate::sections::table_section::Table;
use crate::sections::type_section::Type;
use crate::sections::{read_sections, code_section::Code, Section};
use crate::types::FuncType;
use crate::utils::Reader;
use crate::compile::{compile, CompiledFunc};

#[derive(Default)]
pub(crate) struct Contents {
    pub(crate) types: Vec<FuncType>,
    pub(crate) imports: Vec<Import>,
    /// Type index of every function defined (not imported) here.
    pub(crate) functions: Vec<usize>,
    pub(crate) tables: Vec<Table>,
    pub(crate) memories: Vec<Memory>,
    pub(crate) globals: Vec<Global>,
    pub(crate) exports: Vec<Export>,
    pub(crate) start: Option<usize>,
    pub(crate) elements: Vec<Element>,
    pub(crate) codes: Vec<Code>,
    pub(crate) datas: Vec<Data>,
    pub(crate) data_count: Option<u32>,
}

pub struct Module {
    pub(crate) contents: Contents,
    pub(crate) code: Vec<Rc<CompiledFunc>>,
    /// Machine code for the functions in `code`, where `jit` produced some.
    pub(crate) native: Vec<Option<NativeFunc>>,
}

impl Module {
    /// Decodes and validates a binary module.
    pub fn from_bytes(bytes: &[u8]) -> Result<Module> {
        let contents = decode(bytes)?;
        let code: Vec<Rc<CompiledFunc>> = compile(&contents)?.into_iter().map(Rc::new).collect();
        let native = code.iter().map(|_| None).collect();
        Ok(Module { contents, code, native })
    }

    /// Compiles the functions the JIT supports to machine code; the rest stay
    /// interpreted. Only affects instances created afterwards. Returns how many
    /// functions were compiled, and how many there are.
    pub fn jit(&mut self) -> (usize, usize) {
        let imported = self
            .contents
            .imports
            .iter()
            .filter(|i| matches!(i.desc, ImportDesc::Function { .. }))
            .count();
        self.native = jit::compile(&self.code, imported);
        (self.native.iter().filter(|n| n.is_some()).count(), self.code.len())
    }
}

fn decode(bytes: &[u8]) -> Result<Contents> {
    let mut reader = Reader::new(bytes);
    if reader.just_read(4)? != b"\0asm" {
        return malformed("magic header not detected");
    }
    if reader.just_read(4)? != [1, 0, 0, 0] {
        return malformed("unknown binary version");
    }

    let mut m = Contents::default();
    for section in read_sections(&mut reader)? {
        match section {
            Section::Type { types } => {
                m.types = types
                    .into_iter()
                    .map(|Type::Function { params, results }| FuncType { params, results })
                    .collect()
            }
            Section::Import { imports } => m.imports = imports,
            Section::Function { functions } => {
                m.functions = functions.into_iter().map(|f| f.type_index).collect()
            }
            Section::Table { tables } => m.tables = tables,
            Section::Memory { memories } => m.memories = memories,
            Section::Global { globals } => m.globals = globals,
            Section::Export { exports } => m.exports = exports,
            Section::Start { function_index } => m.start = Some(function_index),
            Section::Element { elements } => m.elements = elements,
            Section::Code { codes } => m.codes = codes,
            Section::Data { segments } => m.datas = segments,
            Section::DataCount { count } => m.data_count = Some(count),
            Section::Custom => {}
        }
    }

    if m.functions.len() != m.codes.len() {
        return malformed("function and code section have inconsistent lengths");
    }
    match m.data_count {
        Some(n) if n as usize != m.datas.len() => {
            return malformed("data count and data section have inconsistent lengths")
        }
        None if m.codes.iter().flat_map(|c| &c.instructions).any(|i| {
            matches!(i, Inst::MemoryInit { .. } | Inst::DataDrop { .. })
        }) =>
        {
            return malformed("data count section required")
        }
        _ => {}
    }
    Ok(m)
}
