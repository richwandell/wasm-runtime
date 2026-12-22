use crate::error::Result;
use crate::sections::Section;
use crate::utils::Reader;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Memory {
    pub(crate) limits: Vec<u32>,
}

pub(crate) fn read_memory_section(section_rest: Vec<u8>) -> Result<Section> {
    let mut r = Reader::new(&section_rest);
    let memories = r.vec(|r| Ok(Memory { limits: r.limits()? }))?;
    r.finish()?;
    Ok(Section::Memory { memories })
}
