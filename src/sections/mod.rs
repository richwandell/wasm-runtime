use crate::error::{malformed, Result};
use crate::num_enum;
use crate::sections::code_section::{read_code_section, Code};
use crate::sections::data_section::{read_data_section, Data};
use crate::sections::element_section::{read_element_section, Element};
use crate::sections::export_section::{read_export_section, Export};
use crate::sections::function_section::{read_function_section, Function};
use crate::sections::global_section::{read_global_section, Global};
use crate::sections::import_section::{read_import_section, Import};
use crate::sections::memory_section::{read_memory_section, Memory};
use crate::sections::start_section::read_start_section;
use crate::sections::table_section::{read_table_section, Table};
use crate::sections::type_section::{read_type_section, Type};
use crate::utils::Reader;

pub(crate) mod code_section;
pub(crate) mod data_section;
pub(crate) mod element_section;
pub(crate) mod export_section;
pub(crate) mod function_section;
pub(crate) mod global_section;
pub(crate) mod import_section;
pub(crate) mod memory_section;
pub(crate) mod start_section;
pub(crate) mod table_section;
pub(crate) mod type_section;

num_enum! {SectionId {
    Custom = 0,
    Type = 1,
    Import = 2,
    Function = 3,
    Table = 4,
    Memory = 5,
    Global = 6,
    Export = 7,
    Start = 8,
    Element = 9,
    Code = 10,
    Data = 11,
    DataCount = 12
}}

impl SectionId {
    /// Position in the required section order. DataCount sits before Code.
    fn order(&self) -> u8 {
        match self {
            SectionId::DataCount => 10,
            SectionId::Code => 11,
            SectionId::Data => 12,
            other => other.clone() as u8,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Section {
    Type { types: Vec<Type> },
    Import { imports: Vec<Import> },
    Function { functions: Vec<Function> },
    Custom,
    Export { exports: Vec<Export> },
    Code { codes: Vec<Code> },
    Memory { memories: Vec<Memory> },
    Table { tables: Vec<Table> },
    Data { segments: Vec<Data> },
    Global { globals: Vec<Global> },
    Start { function_index: usize },
    Element { elements: Vec<Element> },
    DataCount { count: u32 },
}

/// Reads every section following the 8 byte module header.
pub(crate) fn read_sections(cursor: &mut Reader) -> Result<Vec<Section>> {
    let mut sections = vec![];
    let mut last_order = 0;

    while !cursor.is_empty() {
        let id = match SectionId::from_byte(cursor.byte()?) {
            Some(id) => id,
            None => return malformed("malformed section id"),
        };
        let length = cursor.u32()? as usize;
        let rest = cursor.just_read(length)?.to_vec();

        if id != SectionId::Custom {
            if id.order() <= last_order {
                return malformed("unexpected content after last section");
            }
            last_order = id.order();
        }

        #[cfg(feature = "print_in_tests")]
        println!("{:?} section: {:X?}", id, rest);

        sections.push(match id {
            SectionId::Custom => {
                // The contents are ignored but the name must be well formed.
                Reader::new(&rest).name()?;
                Section::Custom
            }
            SectionId::Type => read_type_section(rest)?,
            SectionId::Import => read_import_section(rest)?,
            SectionId::Function => read_function_section(rest)?,
            SectionId::Table => read_table_section(rest)?,
            SectionId::Memory => read_memory_section(rest)?,
            SectionId::Global => read_global_section(rest)?,
            SectionId::Export => read_export_section(rest)?,
            SectionId::Start => read_start_section(rest)?,
            SectionId::Element => read_element_section(rest)?,
            SectionId::Code => read_code_section(rest)?,
            SectionId::Data => read_data_section(rest)?,
            SectionId::DataCount => {
                let mut r = Reader::new(&rest);
                let count = r.u32()?;
                r.finish()?;
                Section::DataCount { count }
            }
        })
    }
    Ok(sections)
}
