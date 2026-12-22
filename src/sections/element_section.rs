use crate::error::{malformed, Result};
use crate::instructions::{read_expression, Inst};
use crate::sections::Section;
use crate::types::ValueType;
use crate::utils::Reader;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ElementMode {
    Active { table: u32, offset: Vec<Inst> },
    Passive,
    Declarative,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Element {
    pub(crate) ref_type: ValueType,
    /// One constant expression per element.
    pub(crate) init: Vec<Vec<Inst>>,
    pub(crate) mode: ElementMode,
}

pub(crate) fn read_element_section(section_rest: Vec<u8>) -> Result<Section> {
    let mut r = Reader::new(&section_rest);
    let elements = r.vec(read_element)?;
    r.finish()?;
    Ok(Section::Element { elements })
}

fn read_element(r: &mut Reader) -> Result<Element> {
    // Bit 0: not active. Bit 1: explicit table (or declarative).
    // Bit 2: elements are expressions rather than function indexes.
    let flags = r.u32()?;
    if flags > 7 {
        return malformed("malformed elements segment kind");
    }
    let mode = match flags & 3 {
        0 => ElementMode::Active { table: 0, offset: read_expression(r)? },
        1 => ElementMode::Passive,
        2 => ElementMode::Active { table: r.u32()?, offset: read_expression(r)? },
        _ => ElementMode::Declarative,
    };
    let uses_expressions = flags & 4 != 0;
    let mut ref_type = ValueType::FuncRef;
    if flags & 3 != 0 {
        if uses_expressions {
            ref_type = r.ref_type()?;
        } else if r.byte()? != 0 {
            return malformed("malformed element kind");
        }
    }
    let init = if uses_expressions {
        r.vec(read_expression)?
    } else {
        r.vec(|r| Ok(vec![Inst::RefFunc { x: r.u32()? }, Inst::End]))?
    };
    Ok(Element { ref_type, init, mode })
}
