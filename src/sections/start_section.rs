use crate::error::Result;
use crate::sections::Section;
use crate::utils::Reader;

pub(crate) fn read_start_section(section_rest: Vec<u8>) -> Result<Section> {
    let mut r = Reader::new(&section_rest);
    let function_index = r.u32()? as usize;
    r.finish()?;
    Ok(Section::Start { function_index })
}
