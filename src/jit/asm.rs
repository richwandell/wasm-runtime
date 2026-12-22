//! Just enough x86-64 encoding for the baseline compiler. Every memory operand
//! is a frame slot, `[rbx + slot * 8]`, or a field of the environment,
//! `[r15 + offset]`.

#[derive(Clone, Copy)]
pub(super) enum Reg {
    Rax = 0,
    Rcx = 1,
    Rdx = 2,
}

/// Condition codes, as used in the second byte of `jcc` and `setcc`.
#[derive(Clone, Copy)]
pub(super) enum Cond {
    Overflow = 0x0,
    Below = 0x2,
    AboveEqual = 0x3,
    Equal = 0x4,
    NotEqual = 0x5,
    BelowEqual = 0x6,
    Above = 0x7,
    Sign = 0x8,
    Parity = 0xA,
    NotParity = 0xB,
    Less = 0xC,
    GreaterEqual = 0xD,
    LessEqual = 0xE,
    Greater = 0xF,
}

impl Cond {
    /// The opposite condition; x86 pairs them up in the low bit.
    pub(super) fn negate(self) -> Cond {
        use Cond::*;
        match self {
            Below => AboveEqual,
            AboveEqual => Below,
            BelowEqual => Above,
            Above => BelowEqual,
            _ => unreachable!("not needed"),
        }
    }
}

#[derive(Default)]
pub(super) struct Asm {
    pub(super) code: Vec<u8>,
}

impl Asm {
    pub(super) fn here(&self) -> usize {
        self.code.len()
    }

    pub(super) fn bytes(&mut self, bytes: &[u8]) {
        self.code.extend_from_slice(bytes);
    }

    /// REX.W selects 64 bit operands.
    pub(super) fn width(&mut self, wide: bool) {
        if wide {
            self.code.push(0x48);
        }
    }

    /// `opcode reg, [rbx + slot * 8]` (or the reverse, depending on opcode).
    pub(super) fn slot_op(&mut self, wide: bool, opcode: &[u8], reg: Reg, slot: u32) {
        self.width(wide);
        self.bytes(opcode);
        self.code.push(0x80 | (reg as u8) << 3 | 3);
        self.bytes(&(slot as i32 * 8).to_le_bytes());
    }

    pub(super) fn load(&mut self, wide: bool, reg: Reg, slot: u32) {
        self.slot_op(wide, &[0x8B], reg, slot);
    }

    /// Always writes all 64 bits; 32 bit operations have zeroed the upper half.
    pub(super) fn store(&mut self, slot: u32, reg: Reg) {
        self.slot_op(true, &[0x89], reg, slot);
    }

    pub(super) fn copy(&mut self, dst: u32, src: u32) {
        self.load(true, Reg::Rax, src);
        self.store(dst, Reg::Rax);
    }

    pub(super) fn constant(&mut self, dst: u32, value: u64) {
        self.bytes(&[0x48, 0xB8]); // mov rax, imm64
        self.bytes(&value.to_le_bytes());
        self.store(dst, Reg::Rax);
    }

    pub(super) fn env_store_rdi(&mut self, offset: u8) {
        self.bytes(&[0x49, 0x89, 0x7F, offset]);
    }

    pub(super) fn env_store_eax(&mut self, offset: u8) {
        self.bytes(&[0x41, 0x89, 0x47, offset]);
    }

    pub(super) fn env_constant(&mut self, offset: u8, value: u32) {
        self.bytes(&[0x41, 0xC7, 0x47, offset]);
        self.bytes(&value.to_le_bytes());
    }

    /// Sets eax to 1 if `cond` holds, else 0.
    pub(super) fn set(&mut self, cond: Cond) {
        self.bytes(&[0x0F, 0x90 | cond as u8, 0xC0]); // setcc al
        self.bytes(&[0x0F, 0xB6, 0xC0]); // movzx eax, al
    }

    /// Flags for comparing the low 32 bits of a slot with zero.
    pub(super) fn test_slot(&mut self, slot: u32) {
        self.bytes(&[0x83, 0xBB]);
        self.bytes(&(slot as i32 * 8).to_le_bytes());
        self.code.push(0);
    }

    /// Emits a jump with an empty target and returns where to patch it.
    pub(super) fn jump(&mut self) -> usize {
        self.code.push(0xE9);
        self.hole()
    }

    pub(super) fn jump_if(&mut self, cond: Cond) -> usize {
        self.bytes(&[0x0F, 0x80 | cond as u8]);
        self.hole()
    }

    pub(super) fn call(&mut self) -> usize {
        self.code.push(0xE8);
        self.hole()
    }

    fn hole(&mut self) -> usize {
        let at = self.here();
        self.bytes(&[0; 4]);
        at
    }

    /// Points the jump or call whose displacement is at `hole` to `target`.
    pub(super) fn patch(&mut self, hole: usize, target: usize) {
        let relative = target as i64 - (hole as i64 + 4);
        self.code[hole..hole + 4].copy_from_slice(&(relative as i32).to_le_bytes());
    }
}
