use std::convert::TryFrom;
use crate::error::{malformed, Result};
use crate::instructions::{read_expression, Inst};
use crate::num_enum;
use crate::sections::Section;
use crate::utils::Reader;

num_enum! {DataSegmentMode {
    ActiveWithExpression = 0x0,
    Passive = 0x1,
    ActiveSpecified = 0x2
}}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Data {
    ActiveExpression {
        expression: Vec<Inst>,
        data_string: Vec<u8>,
    },
    Passive {
        data_string: Vec<u8>,
    },
    ActiveSpecified {
        memory: u32,
        expression: Vec<Inst>,
        data_string: Vec<u8>,
    },
}

pub(crate) fn read_data_section(section_rest: Vec<u8>) -> Result<Section> {
    let mut r = Reader::new(&section_rest);
    let segments = r.vec(|r| {
        let mode = r.u32()?;
        Ok(match u8::try_from(mode).ok().and_then(DataSegmentMode::from_byte) {
            Some(DataSegmentMode::ActiveWithExpression) => Data::ActiveExpression {
                expression: read_expression(r)?,
                data_string: r.byte_vec()?,
            },
            Some(DataSegmentMode::Passive) => Data::Passive {
                data_string: r.byte_vec()?,
            },
            Some(DataSegmentMode::ActiveSpecified) => Data::ActiveSpecified {
                memory: r.u32()?,
                expression: read_expression(r)?,
                data_string: r.byte_vec()?,
            },
            None => return malformed("malformed data segment kind"),
        })
    })?;
    r.finish()?;
    Ok(Section::Data { segments })
}
