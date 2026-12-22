use crate::error::{malformed, Result};
use crate::types::ValueType;

#[cfg(test)]
#[macro_export]
macro_rules! read_wasm_file {
    ($cursor:ident, $path:literal) => {
        use crate::utils::Reader;
        let buffer = std::fs::read($path).unwrap();
        let mut $cursor = Reader::new(&buffer);

        let _ = $cursor.just_read(4).unwrap();
        let _ = $cursor.just_read(4).unwrap();
    };

    ($magic:ident, $version:ident, $cursor:ident, $path:literal) => {
        use crate::utils::Reader;
        let buffer = std::fs::read($path).unwrap();
        let mut $cursor = Reader::new(&buffer);

        let $magic = $cursor.just_read(4).unwrap();
        let $version = $cursor.just_read(4).unwrap();
    };
}

/// A bounds checked cursor over the bytes of a module.
pub(crate) struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Reader { bytes, pos: 0 }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    pub(crate) fn just_read(&mut self, len: usize) -> Result<&'a [u8]> {
        if len > self.bytes.len() - self.pos {
            return malformed("unexpected end");
        }
        let out = &self.bytes[self.pos..self.pos + len];
        self.pos += len;
        Ok(out)
    }

    pub(crate) fn byte(&mut self) -> Result<u8> {
        Ok(self.just_read(1)?[0])
    }

    pub(crate) fn peek(&self) -> Result<u8> {
        match self.bytes.get(self.pos) {
            Some(b) => Ok(*b),
            None => malformed("unexpected end"),
        }
    }

    /// Strict LEB128: at most ceil(bits / 7) bytes and no stray high bits.
    fn leb(&mut self, bits: u32, signed: bool) -> Result<u64> {
        let mut result: u64 = 0;
        let mut shift = 0;
        loop {
            let byte = self.byte()?;
            let low = (byte & 0x7F) as u64;
            if shift + 7 >= bits {
                // Last byte that may appear.
                if byte & 0x80 != 0 {
                    return malformed("integer representation too long");
                }
                let used = bits - shift;
                if signed {
                    // The unused bits must all copy the sign bit.
                    let rest = (byte & 0x7F) >> (used - 1);
                    if rest != 0 && rest != (0x7F >> (used - 1)) {
                        return malformed("integer too large");
                    }
                } else if low >> used != 0 {
                    return malformed("integer too large");
                }
            }
            result |= low << shift;
            shift += 7;
            if byte & 0x80 == 0 {
                if signed && shift < 64 && byte & 0x40 != 0 {
                    result |= u64::MAX << shift;
                }
                return Ok(result);
            }
        }
    }

    pub(crate) fn u32(&mut self) -> Result<u32> {
        Ok(self.leb(32, false)? as u32)
    }

    pub(crate) fn i32(&mut self) -> Result<i32> {
        Ok(self.leb(32, true)? as i32)
    }

    pub(crate) fn i33(&mut self) -> Result<i64> {
        Ok(self.leb(33, true)? as i64)
    }

    pub(crate) fn i64(&mut self) -> Result<i64> {
        Ok(self.leb(64, true)? as i64)
    }

    /// A length prefixed byte vector.
    pub(crate) fn byte_vec(&mut self) -> Result<Vec<u8>> {
        let len = self.u32()? as usize;
        Ok(self.just_read(len)?.to_vec())
    }

    pub(crate) fn name(&mut self) -> Result<String> {
        match String::from_utf8(self.byte_vec()?) {
            Ok(s) => Ok(s),
            Err(_) => malformed("malformed UTF-8 encoding"),
        }
    }

    /// A length prefixed list of items.
    pub(crate) fn vec<T>(&mut self, mut item: impl FnMut(&mut Self) -> Result<T>) -> Result<Vec<T>> {
        let count = self.u32()?;
        // Not pre-allocated: `count` is untrusted input.
        let mut out = Vec::new();
        for _ in 0..count {
            out.push(item(self)?);
        }
        Ok(out)
    }

    pub(crate) fn value_type(&mut self) -> Result<ValueType> {
        match ValueType::from_byte(self.byte()?) {
            Some(t) => Ok(t),
            None => malformed("malformed value type"),
        }
    }

    pub(crate) fn ref_type(&mut self) -> Result<ValueType> {
        match self.value_type()? {
            t @ (ValueType::FuncRef | ValueType::ExternRef) => Ok(t),
            _ => malformed("malformed reference type"),
        }
    }

    /// `[min]` or `[min, max]`.
    pub(crate) fn limits(&mut self) -> Result<Vec<u32>> {
        match self.byte()? {
            0 => Ok(vec![self.u32()?]),
            1 => Ok(vec![self.u32()?, self.u32()?]),
            _ => malformed("malformed limits flags"),
        }
    }

    pub(crate) fn mutability(&mut self) -> Result<bool> {
        match self.byte()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => malformed("malformed mutability"),
        }
    }

    /// Fails unless every byte has been consumed.
    pub(crate) fn finish(&self) -> Result<()> {
        if self.is_empty() {
            Ok(())
        } else {
            malformed("section size mismatch")
        }
    }
}
