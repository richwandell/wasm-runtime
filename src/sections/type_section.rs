use crate::error::{malformed, Result};
use crate::num_enum;
use crate::sections::Section;
use crate::types::ValueType;
use crate::utils::Reader;

num_enum! {SectionTypeId {
    Function = 0x60
}}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Type {
    Function {
        params: Vec<ValueType>,
        results: Vec<ValueType>,
    },
}

pub(crate) fn read_type_section(section_rest: Vec<u8>) -> Result<Section> {
    let mut r = Reader::new(&section_rest);
    let types = r.vec(|r| match SectionTypeId::from_byte(r.byte()?) {
        Some(SectionTypeId::Function) => Ok(Type::Function {
            params: r.vec(Reader::value_type)?,
            results: r.vec(Reader::value_type)?,
        }),
        None => malformed("malformed function type"),
    })?;
    r.finish()?;
    Ok(Section::Type { types })
}
