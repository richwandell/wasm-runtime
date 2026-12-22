use std::convert::TryFrom;

use crate::error::{malformed, Result};
use crate::numeric::{LoadOp, NumOp, StoreOp};
use crate::types::ValueType;
use crate::utils::Reader;

#[derive(Clone, Debug, PartialEq)]
pub enum BlockType {
    Empty,
    Value { t: ValueType },
    Index { i: usize },
}

/// A decoded instruction. Plain numeric operators, loads and stores are grouped
/// into `Num`, `Load` and `Store`; see `numeric.rs` for their opcodes.
#[derive(Clone, Debug, PartialEq)]
pub enum Inst {
    Unreachable,
    Nop,
    Block { block_type: BlockType },
    Loop { block_type: BlockType },
    If { block_type: BlockType },
    Else,
    End,
    Br { l: usize },
    BrIf { l: usize },
    /// `label_id` is the default label.
    BrTable { labels: Vec<usize>, label_id: usize },
    Return,
    Call { x: u32 },
    CallIndirect { type_index: u32, table: u32 },
    Drop,
    Select,
    SelectT { types: Vec<ValueType> },
    LocalGet { x: usize },
    LocalSet { x: usize },
    LocalTee { x: usize },
    GlobalGet { x: usize },
    GlobalSet { x: usize },
    TableGet { x: u32 },
    TableSet { x: u32 },
    Load { op: LoadOp, align: u32, offset: u32 },
    Store { op: StoreOp, align: u32, offset: u32 },
    MemorySize,
    MemoryGrow,
    I32Const { n: i32 },
    I64Const { n: i64 },
    F32Const { bits: u32 },
    F64Const { bits: u64 },
    Num(NumOp),
    RefNull { t: ValueType },
    RefIsNull,
    RefFunc { x: u32 },
    MemoryInit { data: u32 },
    DataDrop { data: u32 },
    MemoryCopy,
    MemoryFill,
    TableInit { elem: u32, table: u32 },
    ElemDrop { elem: u32 },
    TableCopy { dst: u32, src: u32 },
    TableGrow { x: u32 },
    TableSize { x: u32 },
    TableFill { x: u32 },
}

fn block_type(r: &mut Reader) -> Result<BlockType> {
    let byte = r.peek()?;
    if byte == 0x40 {
        r.byte()?;
        return Ok(BlockType::Empty);
    }
    if let Some(t) = ValueType::from_byte(byte) {
        r.byte()?;
        return Ok(BlockType::Value { t });
    }
    match usize::try_from(r.i33()?) {
        Ok(i) => Ok(BlockType::Index { i }),
        Err(_) => malformed("malformed block type"),
    }
}

fn zero_byte(r: &mut Reader) -> Result<()> {
    if r.byte()? != 0 {
        return malformed("zero byte expected");
    }
    Ok(())
}

fn index(r: &mut Reader) -> Result<usize> {
    Ok(r.u32()? as usize)
}

/// Reads instructions up to and including the closing `end` of a constant
/// expression. Constant expressions never contain nested blocks.
pub(crate) fn read_expression(r: &mut Reader) -> Result<Vec<Inst>> {
    let mut expression = vec![];
    loop {
        let instruction = read_instruction(r)?;
        let done = instruction == Inst::End;
        expression.push(instruction);
        if done {
            return Ok(expression);
        }
    }
}

pub(crate) fn read_instruction(r: &mut Reader) -> Result<Inst> {
    let opcode = r.byte()?;
    Ok(match opcode {
        0x00 => Inst::Unreachable,
        0x01 => Inst::Nop,
        0x02 => Inst::Block { block_type: block_type(r)? },
        0x03 => Inst::Loop { block_type: block_type(r)? },
        0x04 => Inst::If { block_type: block_type(r)? },
        0x05 => Inst::Else,
        0x0B => Inst::End,
        0x0C => Inst::Br { l: index(r)? },
        0x0D => Inst::BrIf { l: index(r)? },
        0x0E => Inst::BrTable { labels: r.vec(index)?, label_id: index(r)? },
        0x0F => Inst::Return,
        0x10 => Inst::Call { x: r.u32()? },
        0x11 => Inst::CallIndirect { type_index: r.u32()?, table: r.u32()? },
        0x1A => Inst::Drop,
        0x1B => Inst::Select,
        0x1C => Inst::SelectT { types: r.vec(Reader::value_type)? },
        0x20 => Inst::LocalGet { x: index(r)? },
        0x21 => Inst::LocalSet { x: index(r)? },
        0x22 => Inst::LocalTee { x: index(r)? },
        0x23 => Inst::GlobalGet { x: index(r)? },
        0x24 => Inst::GlobalSet { x: index(r)? },
        0x25 => Inst::TableGet { x: r.u32()? },
        0x26 => Inst::TableSet { x: r.u32()? },
        0x28..=0x3E => {
            let align = r.u32()?;
            if align >= 32 {
                return malformed("malformed memop flags");
            }
            let offset = r.u32()?;
            if let Some(op) = LoadOp::from_opcode(opcode) {
                Inst::Load { op, align, offset }
            } else if let Some(op) = StoreOp::from_opcode(opcode) {
                Inst::Store { op, align, offset }
            } else {
                return malformed("illegal opcode");
            }
        }
        0x3F => {
            zero_byte(r)?;
            Inst::MemorySize
        }
        0x40 => {
            zero_byte(r)?;
            Inst::MemoryGrow
        }
        0x41 => Inst::I32Const { n: r.i32()? },
        0x42 => Inst::I64Const { n: r.i64()? },
        0x43 => {
            let mut b = [0; 4];
            b.copy_from_slice(r.just_read(4)?);
            Inst::F32Const { bits: u32::from_le_bytes(b) }
        }
        0x44 => {
            let mut b = [0; 8];
            b.copy_from_slice(r.just_read(8)?);
            Inst::F64Const { bits: u64::from_le_bytes(b) }
        }
        0xD0 => Inst::RefNull { t: r.ref_type()? },
        0xD1 => Inst::RefIsNull,
        0xD2 => Inst::RefFunc { x: r.u32()? },
        0xFC => prefixed(r)?,
        0xFD => return malformed("illegal opcode: SIMD instructions are not supported"),
        _ => match NumOp::from_opcode(opcode as u16) {
            Some(op) => Inst::Num(op),
            None => return malformed(format!("illegal opcode 0x{:02X}", opcode)),
        },
    })
}

/// Instructions behind the 0xFC prefix.
fn prefixed(r: &mut Reader) -> Result<Inst> {
    let opcode = r.u32()?;
    Ok(match opcode {
        8 => {
            let data = r.u32()?;
            zero_byte(r)?;
            Inst::MemoryInit { data }
        }
        9 => Inst::DataDrop { data: r.u32()? },
        10 => {
            zero_byte(r)?;
            zero_byte(r)?;
            Inst::MemoryCopy
        }
        11 => {
            zero_byte(r)?;
            Inst::MemoryFill
        }
        12 => Inst::TableInit { elem: r.u32()?, table: r.u32()? },
        13 => Inst::ElemDrop { elem: r.u32()? },
        14 => Inst::TableCopy { dst: r.u32()?, src: r.u32()? },
        15 => Inst::TableGrow { x: r.u32()? },
        16 => Inst::TableSize { x: r.u32()? },
        17 => Inst::TableFill { x: r.u32()? },
        _ => match u8::try_from(opcode).ok().and_then(|o| NumOp::from_opcode(0xFC00 | o as u16)) {
            Some(op) => Inst::Num(op),
            None => return malformed("illegal opcode"),
        },
    })
}
