//! A small WebAssembly 2.0 (without SIMD) runtime.
//!
//! The pipeline is: `sections` / `instructions` decode the binary, `compile`
//! type checks it and lowers each function to a flat list of `Op`s, and
//! `runtime` instantiates and interprets the result.

pub mod error;
pub mod instructions;
mod jit;
pub mod module;
mod num_enum;
pub mod numeric;
pub mod runtime;
mod sections;
pub mod types;
mod utils;
mod compile;
pub mod wasi;

#[cfg(test)]
mod tests;

pub use error::{Error, Trap};
pub use module::Module;
pub use runtime::{Caller, Extern, Instance, Linker, Store, Value};
pub use types::{FuncType, ValueType};
