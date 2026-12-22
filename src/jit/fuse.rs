//! Fusing short sequences of ops into fewer instructions:
//!
//! * a constant used as the second operand becomes part of the instruction, and
//! * a comparison whose result only feeds a branch becomes a conditional jump.
//!
//! In both cases the slot between the two ops is an operand stack slot which
//! the second op pops, so nothing else can read it and it need not be written.

use std::collections::HashSet;

use super::asm::{Cond, Reg};
use super::Translator;
use crate::compile::Op;

/// A binary op that has a form taking an immediate.
#[derive(Clone, Copy)]
enum Kind {
    Compare(Cond),
    /// The ModRM byte selecting the operation of opcode `0x81`, on `eax`.
    Arithmetic(u8),
    Multiply,
    /// The ModRM byte selecting the operation of opcode `0xC1`, on `eax`.
    Shift(u8),
}

struct Binary {
    wide: bool,
    kind: Kind,
    dst: u32,
    a: u32,
    b: u32,
}

fn binary(op: &Op) -> Option<Binary> {
    use Cond::*;
    use Kind::*;
    macro_rules! table {
        ($($narrow:ident $wide:ident => $kind:expr,)*) => {
            match *op {
                $(
                    Op::$narrow { dst, a, b } => Some(Binary { wide: false, kind: $kind, dst, a, b }),
                    Op::$wide { dst, a, b } => Some(Binary { wide: true, kind: $kind, dst, a, b }),
                )*
                _ => None,
            }
        };
    }
    table! {
        I32Eq I64Eq => Compare(Equal),
        I32Ne I64Ne => Compare(NotEqual),
        I32LtS I64LtS => Compare(Less),
        I32LtU I64LtU => Compare(Below),
        I32GtS I64GtS => Compare(Greater),
        I32GtU I64GtU => Compare(Above),
        I32LeS I64LeS => Compare(LessEqual),
        I32LeU I64LeU => Compare(BelowEqual),
        I32GeS I64GeS => Compare(GreaterEqual),
        I32GeU I64GeU => Compare(AboveEqual),
        I32Add I64Add => Arithmetic(0xC0),
        I32Or I64Or => Arithmetic(0xC8),
        I32And I64And => Arithmetic(0xE0),
        I32Sub I64Sub => Arithmetic(0xE8),
        I32Xor I64Xor => Arithmetic(0xF0),
        I32Mul I64Mul => Multiply,
        I32Shl I64Shl => Shift(0xE0),
        I32ShrU I64ShrU => Shift(0xE8),
        I32ShrS I64ShrS => Shift(0xF8),
        I32Rotl I64Rotl => Shift(0xC0),
        I32Rotr I64Rotr => Shift(0xC8),
    }
}

/// The immediate standing for `value`, if there is one. 64 bit instructions
/// sign extend theirs.
fn immediate(wide: bool, kind: Kind, value: u64) -> Option<u32> {
    match kind {
        // x86 takes the count modulo the width, as wasm does.
        Kind::Shift(_) => Some(value as u32 & if wide { 63 } else { 31 }),
        _ if wide && value as i64 != value as i32 as i64 => None,
        _ => Some(value as u32),
    }
}

/// The slot a conditional jump tests.
fn condition(op: &Op) -> Option<u32> {
    match *op {
        Op::JumpIfZero { cond, .. } | Op::JumpIfNonZero { cond, .. } | Op::BrIf { cond, .. } => {
            Some(cond)
        }
        _ => None,
    }
}

impl Translator<'_> {
    /// Translates the first few of `ops` together, returning how many, or
    /// `None` if there is nothing to fuse. `at` is the index of the first,
    /// and slots from `operands` up are operand stack slots.
    pub(super) fn fuse(
        &mut self,
        ops: &[Op],
        at: usize,
        jumped_to: &HashSet<usize>,
        operands: usize,
    ) -> Option<usize> {
        // The op `n` ahead, if it can only be reached from the one before.
        let following = |n: usize| ops.get(n).filter(|_| !jumped_to.contains(&(at + n)));
        let temporary = |slot: u32| slot as usize >= operands;

        // A constant, then an op using it.
        if let Op::Const { dst: constant, value } = ops[0] {
            let next = binary(following(1)?)?;
            if !temporary(constant) || next.b != constant || next.a == constant {
                return None;
            }
            let value = immediate(next.wide, next.kind, value)?;
            self.asm.load(next.wide, Reg::Rax, next.a);
            self.asm.width(next.wide);
            match next.kind {
                Kind::Compare(_) | Kind::Arithmetic(_) => {
                    let operation = match next.kind {
                        Kind::Arithmetic(modrm) => modrm,
                        _ => 0xF8, // cmp
                    };
                    self.asm.bytes(&[0x81, operation]);
                    self.asm.bytes(&value.to_le_bytes());
                }
                Kind::Multiply => {
                    self.asm.bytes(&[0x69, 0xC0]); // imul eax, eax, imm32
                    self.asm.bytes(&value.to_le_bytes());
                }
                Kind::Shift(modrm) => self.asm.bytes(&[0xC1, modrm, value as u8]),
            }
            return Some(match next.kind {
                Kind::Compare(cond) => 1 + self.finish_compare(cond, next.dst, following(2), temporary),
                _ => {
                    self.asm.store(next.dst, Reg::Rax);
                    2
                }
            });
        }

        // A comparison, then a branch on its result.
        let branch = following(1)?;
        let tested = condition(branch)?;
        if !temporary(tested) {
            return None;
        }
        match *ops.first()? {
            Op::I32Eqz { dst, a } if dst == tested => {
                self.asm.test_slot(a);
                self.branch_if(branch, Cond::Equal);
            }
            ref op => {
                let first = binary(op)?;
                let cond = match first.kind {
                    Kind::Compare(cond) if first.dst == tested => cond,
                    _ => return None,
                };
                self.asm.load(first.wide, Reg::Rax, first.a);
                self.asm.slot_op(first.wide, &[0x3B], Reg::Rax, first.b); // cmp
                self.branch_if(branch, cond);
            }
        }
        Some(2)
    }

    /// After a `cmp`: branches on it if `next` tests the result and nothing
    /// else can, and otherwise stores the result. Returns the ops used.
    fn finish_compare(
        &mut self,
        cond: Cond,
        dst: u32,
        next: Option<&Op>,
        temporary: impl Fn(u32) -> bool,
    ) -> usize {
        match next {
            Some(branch) if temporary(dst) && condition(branch) == Some(dst) => {
                self.branch_if(branch, cond);
                2
            }
            _ => {
                self.asm.set(cond);
                self.asm.store(dst, Reg::Rax);
                1
            }
        }
    }

    /// The conditional jump `op`, where `holds` is true of the flags when the
    /// value it would have tested is not zero.
    fn branch_if(&mut self, op: &Op, holds: Cond) {
        match *op {
            Op::JumpIfZero { target, .. } => self.jump_to_if(holds.negate(), target),
            Op::JumpIfNonZero { target, .. } => self.jump_to_if(holds, target),
            Op::BrIf { ref branch, .. } => {
                let skip = self.asm.jump_if(holds.negate());
                self.branch(branch);
                let here = self.asm.here();
                self.asm.patch(skip, here);
            }
            _ => unreachable!("not a conditional jump"),
        }
    }
}
