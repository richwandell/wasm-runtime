use crate::error::Result;
use crate::sections::Section;
use crate::types::ValueType;
use crate::utils::Reader;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Table {
    pub(crate) ref_type: ValueType,
    pub(crate) limits: Vec<u32>,
}

pub(crate) fn read_table_section(section_rest: Vec<u8>) -> Result<Section> {
    let mut r = Reader::new(&section_rest);
    let tables = r.vec(|r| {
        Ok(Table {
            ref_type: r.ref_type()?,
            limits: r.limits()?,
        })
    })?;
    r.finish()?;
    Ok(Section::Table { tables })
}
