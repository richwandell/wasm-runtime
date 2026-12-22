use crate::error::{malformed, Result};
use crate::num_enum;
use crate::sections::Section;
use crate::types::ValueType;
use crate::utils::Reader;

num_enum! {ImportDescId {
    Function = 0x00,
    Table = 0x01,
    Memory = 0x02,
    Global = 0x03
}}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ImportDesc {
    Function {
        type_id: u32,
    },
    Table {
        ref_type: ValueType,
        limits: Vec<u32>,
    },
    Memory {
        limits: Vec<u32>,
    },
    Global {
        val_type: ValueType,
        mutable: bool,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Import {
    pub(crate) module_name: String,
    pub(crate) name: String,
    pub(crate) desc: ImportDesc,
}

pub(crate) fn read_import_section(section_rest: Vec<u8>) -> Result<Section> {
    let mut r = Reader::new(&section_rest);
    let imports = r.vec(|r| {
        let module_name = r.name()?;
        let name = r.name()?;
        let desc = match ImportDescId::from_byte(r.byte()?) {
            Some(ImportDescId::Function) => ImportDesc::Function { type_id: r.u32()? },
            Some(ImportDescId::Table) => ImportDesc::Table {
                ref_type: r.ref_type()?,
                limits: r.limits()?,
            },
            Some(ImportDescId::Memory) => ImportDesc::Memory { limits: r.limits()? },
            Some(ImportDescId::Global) => ImportDesc::Global {
                val_type: r.value_type()?,
                mutable: r.mutability()?,
            },
            None => return malformed("malformed import kind"),
        };
        Ok(Import { module_name, name, desc })
    })?;
    r.finish()?;
    Ok(Section::Import { imports })
}
