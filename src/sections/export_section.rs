use crate::error::{malformed, Result};
use crate::num_enum;
use crate::sections::Section;
use crate::utils::Reader;

num_enum! {ExportDescId {
    Function = 0x00,
    Table = 0x01,
    Memory = 0x02,
    Global = 0x03
}}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ExportDesc {
    Function { index: usize },
    Table { index: usize },
    Memory { index: usize },
    Global { index: usize },
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Export {
    pub(crate) name: String,
    pub(crate) desc: ExportDesc,
}

pub(crate) fn read_export_section(section_rest: Vec<u8>) -> Result<Section> {
    let mut r = Reader::new(&section_rest);
    let exports = r.vec(|r| {
        let name = r.name()?;
        let kind = ExportDescId::from_byte(r.byte()?);
        let index = r.u32()? as usize;
        let desc = match kind {
            Some(ExportDescId::Function) => ExportDesc::Function { index },
            Some(ExportDescId::Table) => ExportDesc::Table { index },
            Some(ExportDescId::Memory) => ExportDesc::Memory { index },
            Some(ExportDescId::Global) => ExportDesc::Global { index },
            None => return malformed("malformed export kind"),
        };
        Ok(Export { name, desc })
    })?;
    r.finish()?;
    Ok(Section::Export { exports })
}
