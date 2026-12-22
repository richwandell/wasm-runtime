use std::fmt;

/// An error found while loading, linking or running a module.
#[derive(Debug)]
pub enum Error {
    /// The bytes are not a well formed wasm binary.
    Malformed(String),
    /// The module decodes but breaks the validation (typing) rules.
    Invalid(String),
    /// An import is missing or has the wrong type.
    Link(String),
    /// Execution stopped early.
    Trap(Trap),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Why execution stopped.
#[derive(Debug, Clone, PartialEq)]
pub enum Trap {
    Unreachable,
    MemoryOutOfBounds,
    TableOutOfBounds,
    IndirectCallTypeMismatch,
    UndefinedElement,
    UninitializedElement,
    IntegerDivideByZero,
    IntegerOverflow,
    InvalidConversionToInteger,
    CallStackExhausted,
    /// The program asked to exit (WASI `proc_exit`).
    Exit(i32),
    /// Raised by a host function.
    Host(String),
}

impl fmt::Display for Trap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Wording matches the messages used by the official spec tests.
        let message = match self {
            Trap::Unreachable => "unreachable",
            Trap::MemoryOutOfBounds => "out of bounds memory access",
            Trap::TableOutOfBounds => "out of bounds table access",
            Trap::IndirectCallTypeMismatch => "indirect call type mismatch",
            Trap::UndefinedElement => "undefined element",
            Trap::UninitializedElement => "uninitialized element",
            Trap::IntegerDivideByZero => "integer divide by zero",
            Trap::IntegerOverflow => "integer overflow",
            Trap::InvalidConversionToInteger => "invalid conversion to integer",
            Trap::CallStackExhausted => "call stack exhausted",
            Trap::Exit(code) => return write!(f, "exit with code {}", code),
            Trap::Host(message) => message,
        };
        f.write_str(message)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Malformed(m) => write!(f, "malformed module: {}", m),
            Error::Invalid(m) => write!(f, "invalid module: {}", m),
            Error::Link(m) => write!(f, "link error: {}", m),
            Error::Trap(t) => write!(f, "trap: {}", t),
        }
    }
}

impl std::error::Error for Error {}

impl From<Trap> for Error {
    fn from(t: Trap) -> Self {
        Error::Trap(t)
    }
}

pub(crate) fn malformed<T>(message: impl Into<String>) -> Result<T> {
    Err(Error::Malformed(message.into()))
}

pub(crate) fn invalid<T>(message: impl Into<String>) -> Result<T> {
    Err(Error::Invalid(message.into()))
}
