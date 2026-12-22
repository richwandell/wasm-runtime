use crate::error::Result;
use crate::sections::Section;
use crate::utils::Reader;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Function {
    pub(crate) type_index: usize,
}

pub(crate) fn read_function_section(section_rest: Vec<u8>) -> Result<Section> {
    let mut r = Reader::new(&section_rest);
    let functions = r.vec(|r| Ok(Function { type_index: r.u32()? as usize }))?;
    r.finish()?;
    Ok(Section::Function { functions })
}
