//! The numeric, load and store instructions. Each table below is the single
//! source of truth for an instruction's opcode, type and behaviour.

use crate::error::Trap;
use crate::types::ValueType;

/// Conversion between a Rust value and an untyped 64 bit stack slot.
pub(crate) trait Slot: Copy {
    const TYPE: ValueType;
    fn from_slot(slot: u64) -> Self;
    fn into_slot(self) -> u64;
}

macro_rules! slot {
    ($t:ty, $vt:ident, $from:expr, $into:expr) => {
        impl Slot for $t {
            const TYPE: ValueType = ValueType::$vt;
            fn from_slot(slot: u64) -> Self {
                let f: fn(u64) -> $t = $from;
                f(slot)
            }
            fn into_slot(self) -> u64 {
                let f: fn($t) -> u64 = $into;
                f(self)
            }
        }
    };
}

slot!(i32, I32, |s| s as i32, |v| v as u32 as u64);
slot!(u32, I32, |s| s as u32, |v| v as u64);
slot!(i64, I64, |s| s as i64, |v| v as u64);
slot!(u64, I64, |s| s, |v| v);
slot!(f32, F32, |s| f32::from_bits(s as u32), |v| v.to_bits() as u64);
slot!(f64, F64, |s| f64::from_bits(s), |v| v.to_bits());

fn nonzero<T: PartialEq + Default>(divisor: T) -> Result<(), Trap> {
    if divisor == T::default() {
        Err(Trap::IntegerDivideByZero)
    } else {
        Ok(())
    }
}

macro_rules! float_helpers {
    ($t:ty, $min:ident, $max:ident, $nearest:ident, $round:ident) => {
        fn $min(a: $t, b: $t) -> $t {
            if a.is_nan() || b.is_nan() {
                a + b
            } else if a == b {
                // Picks -0.0 over +0.0.
                <$t>::from_bits(a.to_bits() | b.to_bits())
            } else if a < b {
                a
            } else {
                b
            }
        }

        fn $max(a: $t, b: $t) -> $t {
            if a.is_nan() || b.is_nan() {
                a + b
            } else if a == b {
                <$t>::from_bits(a.to_bits() & b.to_bits())
            } else if a > b {
                a
            } else {
                b
            }
        }

        /// Round to nearest, ties to even.
        fn $nearest(a: $t) -> $t {
            let rounded = a.round();
            let result = if (a - a.trunc()).abs() == 0.5 && rounded % 2.0 != 0.0 {
                rounded - (1.0 as $t).copysign(a)
            } else {
                rounded
            };
            result.copysign(a)
        }

        /// Applies a rounding function, making sure NaNs come out quiet.
        fn $round(a: $t, f: fn($t) -> $t) -> $t {
            if a.is_nan() {
                a + a
            } else {
                f(a)
            }
        }
    };
}

float_helpers!(f32, min32, max32, nearest32, round32);
float_helpers!(f64, min64, max64, nearest64, round64);

/// Trapping float to integer conversion; `low` and `high` are exclusive.
fn trunc_check(a: f64, low: f64, high: f64) -> Result<f64, Trap> {
    if a.is_nan() {
        Err(Trap::InvalidConversionToInteger)
    } else if a <= low || a >= high {
        Err(Trap::IntegerOverflow)
    } else {
        Ok(a)
    }
}

const I32_LOW: f64 = -2147483649.0;
const I32_HIGH: f64 = 2147483648.0;
const U32_HIGH: f64 = 4294967296.0;
// The next f64 below -2^63.
const I64_LOW: f64 = -9223372036854777856.0;
const I64_HIGH: f64 = 9223372036854775808.0;
const U64_HIGH: f64 = 18446744073709551616.0;

fn span(memory_len: usize, address: u32, offset: u32, width: usize) -> Result<std::ops::Range<usize>, Trap> {
    let start = address as u64 + offset as u64;
    let end = start + width as u64;
    if end > memory_len as u64 {
        Err(Trap::MemoryOutOfBounds)
    } else {
        Ok(start as usize..end as usize)
    }
}

macro_rules! define_ops {
    (
        numeric { $($code:literal $name:ident ($($arg:ident : $at:ty),+) -> $rt:ty $body:block)* }
        load { $($lcode:literal $load:ident $lty:ident : $lmem:ty => $value:ty)* }
        store { $($scode:literal $store:ident $sty:ident : $smem:ty)* }
    ) => {
        /// Operators that only touch the value stack.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum NumOp { $($name),* }

        impl NumOp {
            /// Opcodes behind the 0xFC prefix are given as `0xFCxx`.
            pub(crate) fn from_opcode(code: u16) -> Option<NumOp> {
                match code {
                    $($code => Some(NumOp::$name),)*
                    _ => None,
                }
            }

            pub(crate) fn signature(self) -> (&'static [ValueType], ValueType) {
                match self {
                    $(NumOp::$name => (&[$(<$at as Slot>::TYPE),+], <$rt as Slot>::TYPE),)*
                }
            }
        }

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum LoadOp { $($load),* }

        impl LoadOp {
            pub(crate) fn from_opcode(code: u8) -> Option<LoadOp> {
                match code {
                    $($lcode => Some(LoadOp::$load),)*
                    _ => None,
                }
            }

            /// Result type and access width in bytes.
            pub(crate) fn info(self) -> (ValueType, u32) {
                match self {
                    $(LoadOp::$load => (ValueType::$lty, std::mem::size_of::<$lmem>() as u32),)*
                }
            }
        }

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum StoreOp { $($store),* }

        impl StoreOp {
            pub(crate) fn from_opcode(code: u8) -> Option<StoreOp> {
                match code {
                    $($scode => Some(StoreOp::$store),)*
                    _ => None,
                }
            }

            /// Operand type and access width in bytes.
            pub(crate) fn info(self) -> (ValueType, u32) {
                match self {
                    $(StoreOp::$store => (ValueType::$sty, std::mem::size_of::<$smem>() as u32),)*
                }
            }
        }

        /// What each instruction does, as one function apiece so that the
        /// interpreter can give every instruction its own `match` arm.
        #[allow(non_snake_case)]
        pub(crate) mod exec {
            use super::*;

            $(
                #[inline(always)]
                pub(crate) fn $name(regs: &mut [u64], dst: u32, $($arg: u32),+) -> Result<(), Trap> {
                    $(let $arg = <$at as Slot>::from_slot(regs[$arg as usize]);)+
                    let result: $rt = $body;
                    regs[dst as usize] = result.into_slot();
                    Ok(())
                }
            )*

            $(
                /// Reads from `address + offset`, extending to a slot.
                #[inline(always)]
                pub(crate) fn $load(regs: &mut [u64], memory: &[u8], dst: u32, address: u32, offset: u32) -> Result<(), Trap> {
                    let mut bytes = [0; std::mem::size_of::<$lmem>()];
                    let range = span(memory.len(), regs[address as usize] as u32, offset, bytes.len())?;
                    bytes.copy_from_slice(&memory[range]);
                    regs[dst as usize] = (<$lmem>::from_le_bytes(bytes) as $value).into_slot();
                    Ok(())
                }
            )*

            $(
                #[inline(always)]
                pub(crate) fn $store(regs: &mut [u64], memory: &mut [u8], address: u32, value: u32, offset: u32) -> Result<(), Trap> {
                    // Narrowing keeps the low bytes, which is what wasm wants.
                    let bytes = (regs[value as usize] as $smem).to_le_bytes();
                    let range = span(memory.len(), regs[address as usize] as u32, offset, bytes.len())?;
                    memory[range].copy_from_slice(&bytes);
                    Ok(())
                }
            )*
        }
    };
}

/// The instruction tables. Calls `$callback!` with all of them, after any extra
/// tokens given here, so that other modules can generate code per instruction.
macro_rules! for_each_op {
    ($callback:ident $($extra:tt)*) => {
        $callback! {
            $($extra)*
            numeric {
                0x45 I32Eqz (a: i32) -> i32 { (a == 0) as i32 }
                0x46 I32Eq (a: i32, b: i32) -> i32 { (a == b) as i32 }
                0x47 I32Ne (a: i32, b: i32) -> i32 { (a != b) as i32 }
                0x48 I32LtS (a: i32, b: i32) -> i32 { (a < b) as i32 }
                0x49 I32LtU (a: u32, b: u32) -> i32 { (a < b) as i32 }
                0x4A I32GtS (a: i32, b: i32) -> i32 { (a > b) as i32 }
                0x4B I32GtU (a: u32, b: u32) -> i32 { (a > b) as i32 }
                0x4C I32LeS (a: i32, b: i32) -> i32 { (a <= b) as i32 }
                0x4D I32LeU (a: u32, b: u32) -> i32 { (a <= b) as i32 }
                0x4E I32GeS (a: i32, b: i32) -> i32 { (a >= b) as i32 }
                0x4F I32GeU (a: u32, b: u32) -> i32 { (a >= b) as i32 }
                0x50 I64Eqz (a: i64) -> i32 { (a == 0) as i32 }
                0x51 I64Eq (a: i64, b: i64) -> i32 { (a == b) as i32 }
                0x52 I64Ne (a: i64, b: i64) -> i32 { (a != b) as i32 }
                0x53 I64LtS (a: i64, b: i64) -> i32 { (a < b) as i32 }
                0x54 I64LtU (a: u64, b: u64) -> i32 { (a < b) as i32 }
                0x55 I64GtS (a: i64, b: i64) -> i32 { (a > b) as i32 }
                0x56 I64GtU (a: u64, b: u64) -> i32 { (a > b) as i32 }
                0x57 I64LeS (a: i64, b: i64) -> i32 { (a <= b) as i32 }
                0x58 I64LeU (a: u64, b: u64) -> i32 { (a <= b) as i32 }
                0x59 I64GeS (a: i64, b: i64) -> i32 { (a >= b) as i32 }
                0x5A I64GeU (a: u64, b: u64) -> i32 { (a >= b) as i32 }
                0x5B F32Eq (a: f32, b: f32) -> i32 { (a == b) as i32 }
                0x5C F32Ne (a: f32, b: f32) -> i32 { (a != b) as i32 }
                0x5D F32Lt (a: f32, b: f32) -> i32 { (a < b) as i32 }
                0x5E F32Gt (a: f32, b: f32) -> i32 { (a > b) as i32 }
                0x5F F32Le (a: f32, b: f32) -> i32 { (a <= b) as i32 }
                0x60 F32Ge (a: f32, b: f32) -> i32 { (a >= b) as i32 }
                0x61 F64Eq (a: f64, b: f64) -> i32 { (a == b) as i32 }
                0x62 F64Ne (a: f64, b: f64) -> i32 { (a != b) as i32 }
                0x63 F64Lt (a: f64, b: f64) -> i32 { (a < b) as i32 }
                0x64 F64Gt (a: f64, b: f64) -> i32 { (a > b) as i32 }
                0x65 F64Le (a: f64, b: f64) -> i32 { (a <= b) as i32 }
                0x66 F64Ge (a: f64, b: f64) -> i32 { (a >= b) as i32 }

                0x67 I32Clz (a: u32) -> u32 { a.leading_zeros() }
                0x68 I32Ctz (a: u32) -> u32 { a.trailing_zeros() }
                0x69 I32Popcnt (a: u32) -> u32 { a.count_ones() }
                0x6A I32Add (a: i32, b: i32) -> i32 { a.wrapping_add(b) }
                0x6B I32Sub (a: i32, b: i32) -> i32 { a.wrapping_sub(b) }
                0x6C I32Mul (a: i32, b: i32) -> i32 { a.wrapping_mul(b) }
                0x6D I32DivS (a: i32, b: i32) -> i32 { nonzero(b)?; a.checked_div(b).ok_or(Trap::IntegerOverflow)? }
                0x6E I32DivU (a: u32, b: u32) -> u32 { nonzero(b)?; a / b }
                0x6F I32RemS (a: i32, b: i32) -> i32 { nonzero(b)?; a.wrapping_rem(b) }
                0x70 I32RemU (a: u32, b: u32) -> u32 { nonzero(b)?; a % b }
                0x71 I32And (a: u32, b: u32) -> u32 { a & b }
                0x72 I32Or (a: u32, b: u32) -> u32 { a | b }
                0x73 I32Xor (a: u32, b: u32) -> u32 { a ^ b }
                0x74 I32Shl (a: u32, b: u32) -> u32 { a.wrapping_shl(b) }
                0x75 I32ShrS (a: i32, b: u32) -> i32 { a.wrapping_shr(b) }
                0x76 I32ShrU (a: u32, b: u32) -> u32 { a.wrapping_shr(b) }
                0x77 I32Rotl (a: u32, b: u32) -> u32 { a.rotate_left(b) }
                0x78 I32Rotr (a: u32, b: u32) -> u32 { a.rotate_right(b) }
                0x79 I64Clz (a: u64) -> u64 { a.leading_zeros() as u64 }
                0x7A I64Ctz (a: u64) -> u64 { a.trailing_zeros() as u64 }
                0x7B I64Popcnt (a: u64) -> u64 { a.count_ones() as u64 }
                0x7C I64Add (a: i64, b: i64) -> i64 { a.wrapping_add(b) }
                0x7D I64Sub (a: i64, b: i64) -> i64 { a.wrapping_sub(b) }
                0x7E I64Mul (a: i64, b: i64) -> i64 { a.wrapping_mul(b) }
                0x7F I64DivS (a: i64, b: i64) -> i64 { nonzero(b)?; a.checked_div(b).ok_or(Trap::IntegerOverflow)? }
                0x80 I64DivU (a: u64, b: u64) -> u64 { nonzero(b)?; a / b }
                0x81 I64RemS (a: i64, b: i64) -> i64 { nonzero(b)?; a.wrapping_rem(b) }
                0x82 I64RemU (a: u64, b: u64) -> u64 { nonzero(b)?; a % b }
                0x83 I64And (a: u64, b: u64) -> u64 { a & b }
                0x84 I64Or (a: u64, b: u64) -> u64 { a | b }
                0x85 I64Xor (a: u64, b: u64) -> u64 { a ^ b }
                0x86 I64Shl (a: u64, b: u64) -> u64 { a.wrapping_shl(b as u32) }
                0x87 I64ShrS (a: i64, b: u64) -> i64 { a.wrapping_shr(b as u32) }
                0x88 I64ShrU (a: u64, b: u64) -> u64 { a.wrapping_shr(b as u32) }
                0x89 I64Rotl (a: u64, b: u64) -> u64 { a.rotate_left(b as u32) }
                0x8A I64Rotr (a: u64, b: u64) -> u64 { a.rotate_right(b as u32) }

                0x8B F32Abs (a: f32) -> f32 { a.abs() }
                0x8C F32Neg (a: f32) -> f32 { -a }
                0x8D F32Ceil (a: f32) -> f32 { round32(a, f32::ceil) }
                0x8E F32Floor (a: f32) -> f32 { round32(a, f32::floor) }
                0x8F F32Trunc (a: f32) -> f32 { round32(a, f32::trunc) }
                0x90 F32Nearest (a: f32) -> f32 { round32(a, nearest32) }
                0x91 F32Sqrt (a: f32) -> f32 { round32(a, f32::sqrt) }
                0x92 F32Add (a: f32, b: f32) -> f32 { a + b }
                0x93 F32Sub (a: f32, b: f32) -> f32 { a - b }
                0x94 F32Mul (a: f32, b: f32) -> f32 { a * b }
                0x95 F32Div (a: f32, b: f32) -> f32 { a / b }
                0x96 F32Min (a: f32, b: f32) -> f32 { min32(a, b) }
                0x97 F32Max (a: f32, b: f32) -> f32 { max32(a, b) }
                0x98 F32Copysign (a: f32, b: f32) -> f32 { a.copysign(b) }
                0x99 F64Abs (a: f64) -> f64 { a.abs() }
                0x9A F64Neg (a: f64) -> f64 { -a }
                0x9B F64Ceil (a: f64) -> f64 { round64(a, f64::ceil) }
                0x9C F64Floor (a: f64) -> f64 { round64(a, f64::floor) }
                0x9D F64Trunc (a: f64) -> f64 { round64(a, f64::trunc) }
                0x9E F64Nearest (a: f64) -> f64 { round64(a, nearest64) }
                0x9F F64Sqrt (a: f64) -> f64 { round64(a, f64::sqrt) }
                0xA0 F64Add (a: f64, b: f64) -> f64 { a + b }
                0xA1 F64Sub (a: f64, b: f64) -> f64 { a - b }
                0xA2 F64Mul (a: f64, b: f64) -> f64 { a * b }
                0xA3 F64Div (a: f64, b: f64) -> f64 { a / b }
                0xA4 F64Min (a: f64, b: f64) -> f64 { min64(a, b) }
                0xA5 F64Max (a: f64, b: f64) -> f64 { max64(a, b) }
                0xA6 F64Copysign (a: f64, b: f64) -> f64 { a.copysign(b) }

                0xA7 I32WrapI64 (a: u64) -> u32 { a as u32 }
                0xA8 I32TruncF32S (a: f32) -> i32 { trunc_check(a as f64, I32_LOW, I32_HIGH)? as i32 }
                0xA9 I32TruncF32U (a: f32) -> u32 { trunc_check(a as f64, -1.0, U32_HIGH)? as u32 }
                0xAA I32TruncF64S (a: f64) -> i32 { trunc_check(a, I32_LOW, I32_HIGH)? as i32 }
                0xAB I32TruncF64U (a: f64) -> u32 { trunc_check(a, -1.0, U32_HIGH)? as u32 }
                0xAC I64ExtendI32S (a: i32) -> i64 { a as i64 }
                0xAD I64ExtendI32U (a: u32) -> u64 { a as u64 }
                0xAE I64TruncF32S (a: f32) -> i64 { trunc_check(a as f64, I64_LOW, I64_HIGH)? as i64 }
                0xAF I64TruncF32U (a: f32) -> u64 { trunc_check(a as f64, -1.0, U64_HIGH)? as u64 }
                0xB0 I64TruncF64S (a: f64) -> i64 { trunc_check(a, I64_LOW, I64_HIGH)? as i64 }
                0xB1 I64TruncF64U (a: f64) -> u64 { trunc_check(a, -1.0, U64_HIGH)? as u64 }
                0xB2 F32ConvertI32S (a: i32) -> f32 { a as f32 }
                0xB3 F32ConvertI32U (a: u32) -> f32 { a as f32 }
                0xB4 F32ConvertI64S (a: i64) -> f32 { a as f32 }
                0xB5 F32ConvertI64U (a: u64) -> f32 { a as f32 }
                0xB6 F32DemoteF64 (a: f64) -> f32 { a as f32 }
                0xB7 F64ConvertI32S (a: i32) -> f64 { a as f64 }
                0xB8 F64ConvertI32U (a: u32) -> f64 { a as f64 }
                0xB9 F64ConvertI64S (a: i64) -> f64 { a as f64 }
                0xBA F64ConvertI64U (a: u64) -> f64 { a as f64 }
                0xBB F64PromoteF32 (a: f32) -> f64 { a as f64 }
                0xBC I32ReinterpretF32 (a: f32) -> u32 { a.to_bits() }
                0xBD I64ReinterpretF64 (a: f64) -> u64 { a.to_bits() }
                0xBE F32ReinterpretI32 (a: u32) -> f32 { f32::from_bits(a) }
                0xBF F64ReinterpretI64 (a: u64) -> f64 { f64::from_bits(a) }
                0xC0 I32Extend8S (a: i32) -> i32 { a as i8 as i32 }
                0xC1 I32Extend16S (a: i32) -> i32 { a as i16 as i32 }
                0xC2 I64Extend8S (a: i64) -> i64 { a as i8 as i64 }
                0xC3 I64Extend16S (a: i64) -> i64 { a as i16 as i64 }
                0xC4 I64Extend32S (a: i64) -> i64 { a as i32 as i64 }

                // Saturating truncation; `as` saturates and maps NaN to 0.
                0xFC00 I32TruncSatF32S (a: f32) -> i32 { a as i32 }
                0xFC01 I32TruncSatF32U (a: f32) -> u32 { a as u32 }
                0xFC02 I32TruncSatF64S (a: f64) -> i32 { a as i32 }
                0xFC03 I32TruncSatF64U (a: f64) -> u32 { a as u32 }
                0xFC04 I64TruncSatF32S (a: f32) -> i64 { a as i64 }
                0xFC05 I64TruncSatF32U (a: f32) -> u64 { a as u64 }
                0xFC06 I64TruncSatF64S (a: f64) -> i64 { a as i64 }
                0xFC07 I64TruncSatF64U (a: f64) -> u64 { a as u64 }
            }
            // Columns: opcode, name, wasm type, width in memory, extension.
            // Float loads and stores move raw bits, so NaN payloads are preserved.
            load {
                0x28 I32Load I32: u32 => u32
                0x29 I64Load I64: u64 => u64
                0x2A F32Load F32: u32 => u32
                0x2B F64Load F64: u64 => u64
                0x2C I32Load8S I32: i8 => i32
                0x2D I32Load8U I32: u8 => u32
                0x2E I32Load16S I32: i16 => i32
                0x2F I32Load16U I32: u16 => u32
                0x30 I64Load8S I64: i8 => i64
                0x31 I64Load8U I64: u8 => u64
                0x32 I64Load16S I64: i16 => i64
                0x33 I64Load16U I64: u16 => u64
                0x34 I64Load32S I64: i32 => i64
                0x35 I64Load32U I64: u32 => u64
            }
            store {
                0x36 I32Store I32: u32
                0x37 I64Store I64: u64
                0x38 F32Store F32: u32
                0x39 F64Store F64: u64
                0x3A I32Store8 I32: u8
                0x3B I32Store16 I32: u16
                0x3C I64Store8 I64: u8
                0x3D I64Store16 I64: u16
                0x3E I64Store32 I64: u32
            }
        }
    };
}
pub(crate) use for_each_op;

for_each_op!(define_ops);
