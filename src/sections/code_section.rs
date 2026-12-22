use crate::error::{malformed, Result};
use crate::instructions::{read_instruction, Inst};
use crate::sections::Section;
use crate::types::ValueType;
use crate::utils::Reader;

/// Upper bound on declared locals, so a tiny module cannot demand gigabytes.
const MAX_LOCALS: u64 = 100_000;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Code {
    /// Declared locals (not including parameters), run length encoded.
    pub(crate) locals: Vec<(u32, ValueType)>,
    pub(crate) instructions: Vec<Inst>,
}

pub(crate) fn read_code_section(section_rest: Vec<u8>) -> Result<Section> {
    let mut r = Reader::new(&section_rest);
    let codes = r.vec(|r| {
        let size = r.u32()? as usize;
        let mut body = Reader::new(r.just_read(size)?);
        let locals = body.vec(|b| Ok((b.u32()?, b.value_type()?)))?;
        if locals.iter().map(|(n, _)| *n as u64).sum::<u64>() > MAX_LOCALS {
            return malformed("too many locals");
        }
        let mut instructions = vec![];
        // The body's own `end` closes the first level.
        let mut depth = 1usize;
        while depth > 0 {
            let instruction = read_instruction(&mut body)?;
            match instruction {
                Inst::Block { .. } | Inst::Loop { .. } | Inst::If { .. } => depth += 1,
                Inst::End => depth -= 1,
                _ => {}
            }
            instructions.push(instruction);
        }
        body.finish()?;
        Ok(Code { locals, instructions })
    })?;
    r.finish()?;
    Ok(Section::Code { codes })
}
