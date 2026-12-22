//! Floating point ops and conversions, using SSE2 plus `roundsd` from SSE4.1.
//! `xmm0` and `xmm1` are the only registers used beyond the integer ones.

use super::asm::{Cond, Reg};
use super::{Translator, INTEGER_OVERFLOW, INVALID_CONVERSION};

/// The mandatory prefix that picks single or double precision.
fn prefix(double: bool) -> u8 {
    if double {
        0xF2
    } else {
        0xF3
    }
}

/// Second opcode bytes of the scalar arithmetic instructions.
pub(super) const ADD: u8 = 0x58;
pub(super) const MUL: u8 = 0x59;
pub(super) const SUB: u8 = 0x5C;
pub(super) const DIV: u8 = 0x5E;
pub(super) const SQRT: u8 = 0x51;

/// Rounding modes of `roundss` and `roundsd`, with exceptions suppressed.
pub(super) const NEAREST: u8 = 8;
pub(super) const FLOOR: u8 = 9;
pub(super) const CEIL: u8 = 10;
pub(super) const TRUNC: u8 = 11;

#[derive(Clone, Copy)]
pub(super) enum Comparison {
    Eq,
    Ne,
    Lt,
    Gt,
    Le,
    Ge,
}

/// The integer type a float is converted to.
#[derive(Clone, Copy)]
pub(super) enum Int {
    I32,
    U32,
    I64,
    U64,
}

impl Int {
    /// Exclusive bounds of the values that truncate into the type.
    fn open_bounds(self) -> (f64, f64) {
        match self {
            Int::I32 => (-2147483649.0, 2147483648.0),
            Int::U32 => (-1.0, 4294967296.0),
            // The next f64 below -2^63.
            Int::I64 => (-9223372036854777856.0, 9223372036854775808.0),
            Int::U64 => (-1.0, 18446744073709551616.0),
        }
    }

    /// Smallest and largest value, as slots.
    fn limits(self) -> (u64, u64) {
        match self {
            Int::I32 => (i32::MIN as u32 as u64, i32::MAX as u64),
            Int::U32 => (0, u32::MAX as u64),
            Int::I64 => (i64::MIN as u64, i64::MAX as u64),
            Int::U64 => (0, u64::MAX),
        }
    }
}

impl Translator<'_> {
    /// `movss` or `movsd` from a slot into `xmm0`.
    fn load_float(&mut self, double: bool, slot: u32) {
        self.asm.slot_op(false, &[prefix(double), 0x0F, 0x10], Reg::Rax, slot);
    }

    /// Stores `xmm0` as a slot, with the upper half of an `f32` zeroed.
    fn store_float(&mut self, double: bool, dst: u32) {
        self.asm.bytes(&[0x66]); // movd or movq rax, xmm0
        self.asm.width(double);
        self.asm.bytes(&[0x0F, 0x7E, 0xC0]);
        self.asm.store(dst, Reg::Rax);
    }

    /// `dst = a <op> b`.
    pub(super) fn float_binary(&mut self, double: bool, opcode: u8, dst: u32, a: u32, b: u32) {
        self.load_float(double, a);
        self.asm.slot_op(false, &[prefix(double), 0x0F, opcode], Reg::Rax, b);
        self.store_float(double, dst);
    }

    pub(super) fn square_root(&mut self, double: bool, dst: u32, a: u32) {
        self.asm.slot_op(false, &[prefix(double), 0x0F, SQRT], Reg::Rax, a);
        self.store_float(double, dst);
    }

    pub(super) fn round(&mut self, double: bool, mode: u8, dst: u32, a: u32) {
        let opcode = if double { 0x0B } else { 0x0A };
        self.asm.slot_op(false, &[0x66, 0x0F, 0x3A, opcode], Reg::Rax, a);
        self.asm.bytes(&[mode]);
        self.store_float(double, dst);
    }

    /// wasm's `min` and `max` differ from x86's on NaNs and on equal zeros.
    pub(super) fn min_max(&mut self, double: bool, max: bool, dst: u32, a: u32, b: u32) {
        self.load_float(double, b);
        self.asm.bytes(&[0x0F, 0x28, 0xC8]); // movaps xmm1, xmm0
        self.load_float(double, a);
        if double {
            self.asm.bytes(&[0x66]);
        }
        self.asm.bytes(&[0x0F, 0x2E, 0xC1]); // ucomis xmm0, xmm1
        let nan = self.asm.jump_if(Cond::Parity);
        let different = self.asm.jump_if(Cond::NotEqual);
        // Equal, so only the sign of zero can differ: or picks -0, and +0.
        self.asm.bytes(&[0x0F, if max { 0x54 } else { 0x56 }, 0xC1]); // andps or orps
        let done_equal = self.asm.jump();

        let here = self.asm.here();
        self.asm.patch(nan, here);
        self.asm.bytes(&[prefix(double), 0x0F, ADD, 0xC1]);
        let done_nan = self.asm.jump();

        let here = self.asm.here();
        self.asm.patch(different, here);
        self.asm.bytes(&[prefix(double), 0x0F, if max { 0x5F } else { 0x5D }, 0xC1]);

        let here = self.asm.here();
        self.asm.patch(done_equal, here);
        self.asm.patch(done_nan, here);
        self.store_float(double, dst);
    }

    /// Every comparison with a NaN is false, except `ne`.
    pub(super) fn float_compare(&mut self, double: bool, how: Comparison, dst: u32, a: u32, b: u32) {
        use Comparison::*;
        // `lt` and `le` are `gt` and `ge` with the operands swapped, since
        // "above" is false for unordered operands and "below" is not.
        let (first, second) = match how {
            Lt | Le => (b, a),
            _ => (a, b),
        };
        self.load_float(double, first);
        let compare: &[u8] = if double { &[0x66, 0x0F, 0x2E] } else { &[0x0F, 0x2E] };
        self.asm.slot_op(false, compare, Reg::Rax, second);
        match how {
            Gt | Lt => self.asm.set(Cond::Above),
            Ge | Le => self.asm.set(Cond::AboveEqual),
            Eq => {
                self.asm.bytes(&[0x0F, 0x9B, 0xC1]); // setnp cl
                self.asm.set(Cond::Equal);
                self.asm.bytes(&[0x21, 0xC8]); // and eax, ecx
                self.asm.bytes(&[0x83, 0xE0, 0x01]); // and eax, 1
            }
            Ne => {
                self.asm.bytes(&[0x0F, 0x9A, 0xC1]); // setp cl
                self.asm.set(Cond::NotEqual);
                self.asm.bytes(&[0x09, 0xC8]); // or eax, ecx
                self.asm.bytes(&[0x83, 0xE0, 0x01]); // and eax, 1
            }
        }
        self.asm.store(dst, Reg::Rax);
    }

    /// `abs` and `neg` clear or flip the sign bit.
    pub(super) fn sign_bit(&mut self, double: bool, flip: bool, dst: u32, a: u32) {
        self.asm.load(double, Reg::Rax, a);
        self.asm.width(double);
        let operation = if flip { 0xF8 } else { 0xF0 }; // btc or btr rax, imm8
        self.asm.bytes(&[0x0F, 0xBA, operation, if double { 63 } else { 31 }]);
        self.asm.store(dst, Reg::Rax);
    }

    pub(super) fn copy_sign(&mut self, double: bool, dst: u32, a: u32, b: u32) {
        let top = if double { 63 } else { 31 };
        self.asm.load(double, Reg::Rax, a);
        self.asm.load(double, Reg::Rcx, b);
        self.asm.width(double);
        self.asm.bytes(&[0x0F, 0xBA, 0xF0, top]); // btr rax, top
        self.asm.width(double);
        self.asm.bytes(&[0xC1, 0xE9, top]); // shr rcx, top
        self.asm.width(double);
        self.asm.bytes(&[0xC1, 0xE1, top]); // shl rcx, top
        self.asm.width(double);
        self.asm.bytes(&[0x09, 0xC8]); // or rax, rcx
        self.asm.store(dst, Reg::Rax);
    }

    /// `f64.promote_f32` if `to_double`, else `f32.demote_f64`.
    pub(super) fn change_precision(&mut self, to_double: bool, dst: u32, a: u32) {
        // cvtss2sd or cvtsd2ss: the prefix names the source.
        self.asm.slot_op(false, &[prefix(!to_double), 0x0F, 0x5A], Reg::Rax, a);
        self.store_float(to_double, dst);
    }

    /// `cvtsi2ss` or `cvtsi2sd xmm0, rax`.
    fn convert_rax(&mut self, double: bool) {
        self.asm.bytes(&[prefix(double), 0x48, 0x0F, 0x2A, 0xC0]);
    }

    pub(super) fn int_to_float(&mut self, double: bool, from: Int, dst: u32, a: u32) {
        match from {
            Int::I32 | Int::I64 => {
                // The prefix has to come before REX.W.
                self.asm.bytes(&[prefix(double)]);
                let wide = matches!(from, Int::I64);
                self.asm.slot_op(wide, &[0x0F, 0x2A], Reg::Rax, a);
            }
            Int::U32 => {
                // Loading 32 bits zero extends, so a signed conversion does.
                self.asm.load(false, Reg::Rax, a);
                self.convert_rax(double);
            }
            Int::U64 => {
                self.asm.load(true, Reg::Rax, a);
                self.asm.bytes(&[0x48, 0x85, 0xC0]); // test rax, rax
                let large = self.asm.jump_if(Cond::Sign);
                self.convert_rax(double);
                let done = self.asm.jump();
                // Too big for a signed conversion: halve it, keeping the lost
                // bit so that rounding is unaffected, convert and double.
                let here = self.asm.here();
                self.asm.patch(large, here);
                self.asm.bytes(&[0x48, 0x89, 0xC1]); // mov rcx, rax
                self.asm.bytes(&[0x48, 0xD1, 0xE8]); // shr rax, 1
                self.asm.bytes(&[0x83, 0xE1, 0x01]); // and ecx, 1
                self.asm.bytes(&[0x48, 0x09, 0xC8]); // or rax, rcx
                self.convert_rax(double);
                self.asm.bytes(&[prefix(double), 0x0F, ADD, 0xC0]); // add xmm0, xmm0
                let here = self.asm.here();
                self.asm.patch(done, here);
            }
        }
        self.store_float(double, dst);
    }

    /// Puts the slot's value in `xmm0` as an `f64`, which is exact either way.
    fn load_as_double(&mut self, double: bool, slot: u32) {
        if double {
            self.load_float(true, slot);
        } else {
            self.asm.slot_op(false, &[0xF3, 0x0F, 0x5A], Reg::Rax, slot); // cvtss2sd
        }
    }

    /// Flags for comparing `xmm0` with `value`, as `ucomisd xmm0, value`.
    fn compare_with(&mut self, value: f64) {
        self.asm.bytes(&[0x48, 0xB8]); // mov rax, imm64
        self.asm.bytes(&value.to_bits().to_le_bytes());
        self.asm.bytes(&[0x66, 0x48, 0x0F, 0x6E, 0xC8]); // movq xmm1, rax
        self.asm.bytes(&[0x66, 0x0F, 0x2E, 0xC1]); // ucomisd xmm0, xmm1
    }

    /// Truncates `xmm0`, which is known to be in range, into `rax`.
    fn truncate_in_range(&mut self, to: Int) {
        const CONVERT: [u8; 5] = [0xF2, 0x48, 0x0F, 0x2C, 0xC0]; // cvttsd2si rax, xmm0
        match to {
            Int::I64 => self.asm.bytes(&CONVERT),
            Int::I32 | Int::U32 => {
                self.asm.bytes(&CONVERT);
                self.asm.bytes(&[0x89, 0xC0]); // mov eax, eax
            }
            Int::U64 => {
                // Values from 2^63 are converted less 2^63, then the bit is put back.
                self.compare_with(9223372036854775808.0);
                let large = self.asm.jump_if(Cond::AboveEqual);
                self.asm.bytes(&CONVERT);
                let done = self.asm.jump();
                let here = self.asm.here();
                self.asm.patch(large, here);
                self.asm.bytes(&[0xF2, 0x0F, SUB, 0xC1]); // subsd xmm0, xmm1
                self.asm.bytes(&CONVERT);
                self.asm.bytes(&[0x48, 0x0F, 0xBA, 0xF8, 63]); // btc rax, 63
                let here = self.asm.here();
                self.asm.patch(done, here);
            }
        }
    }

    /// The trapping conversions.
    pub(super) fn truncate(&mut self, double: bool, to: Int, dst: u32, a: u32) {
        let (low, high) = to.open_bounds();
        self.load_as_double(double, a);
        self.asm.bytes(&[0x66, 0x0F, 0x2E, 0xC0]); // ucomisd xmm0, xmm0
        self.trap_if(Cond::Parity, INVALID_CONVERSION);
        self.compare_with(low);
        self.trap_if(Cond::BelowEqual, INTEGER_OVERFLOW);
        self.compare_with(high);
        self.trap_if(Cond::AboveEqual, INTEGER_OVERFLOW);
        self.truncate_in_range(to);
        self.asm.store(dst, Reg::Rax);
    }

    /// The saturating conversions: NaN gives 0, and out of range the nearest limit.
    pub(super) fn truncate_saturating(&mut self, double: bool, to: Int, dst: u32, a: u32) {
        let (low, high) = to.open_bounds();
        let (min, max) = to.limits();
        let mut done = vec![];
        self.load_as_double(double, a);

        self.asm.bytes(&[0x66, 0x0F, 0x2E, 0xC0]); // ucomisd xmm0, xmm0
        let number = self.asm.jump_if(Cond::NotParity);
        self.asm.bytes(&[0x31, 0xC0]); // xor eax, eax
        done.push(self.asm.jump());
        let here = self.asm.here();
        self.asm.patch(number, here);

        for &(bound, outside, result) in &[(low, Cond::BelowEqual, min), (high, Cond::AboveEqual, max)] {
            self.compare_with(bound);
            let inside = self.asm.jump_if(outside.negate());
            self.asm.bytes(&[0x48, 0xB8]); // mov rax, imm64
            self.asm.bytes(&result.to_le_bytes());
            done.push(self.asm.jump());
            let here = self.asm.here();
            self.asm.patch(inside, here);
        }
        self.truncate_in_range(to);

        let here = self.asm.here();
        for hole in done {
            self.asm.patch(hole, here);
        }
        self.asm.store(dst, Reg::Rax);
    }
}
