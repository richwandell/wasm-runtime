use crate::error::Result;
use crate::instructions::{read_expression, Inst};
use crate::sections::Section;
use crate::types::ValueType;
use crate::utils::Reader;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Global {
    pub(crate) value_type: ValueType,
    pub(crate) mutable: bool,
    pub(crate) expression: Vec<Inst>,
}

pub(crate) fn read_global_section(section_rest: Vec<u8>) -> Result<Section> {
    let mut r = Reader::new(&section_rest);
    let globals = r.vec(|r| {
        Ok(Global {
            value_type: r.value_type()?,
            mutable: r.mutability()?,
            expression: read_expression(r)?,
        })
    })?;
    r.finish()?;
    Ok(Section::Global { globals })
}
