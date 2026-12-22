JFF i'm working on a wasm runtime. Goal of this project is just for fun. Learning and exploring the wasm format and
abstract vm.
Ill slowing add to this repo as I progress on this journey. This readme will be a living document
where I can add notes and update my roadmap. I'm hoping I can use this project for a blog post or two and
maybe a few videos and talks on how wasm works.

![Build Status](https://github.com/richwandell/wasm-runtime/actions/workflows/rust.yml/badge.svg)

# Usage

```sh
cargo build --release

# run a WASI command module (anything built for wasm32-wasi)
./target/release/wasm-runtime wasm/hello-world.wasm
./target/release/wasm-runtime --env KEY=value program.wasm arg1 arg2

# call a single exported function
./target/release/wasm-runtime --invoke add wasm/add.wasm 2 3
```

As a library:

```rust
use wasm_runtime::{Linker, Module, Store, Value};

let module = Module::from_bytes(&std::fs::read("wasm/add.wasm")?)?;
let mut store = Store::new();
let instance = Linker::new().instantiate(&mut store, &module)?;
let result = store.invoke_export(instance, "add", &[Value::I32(2), Value::I32(3)])?;
```

Host functions are created with `Store::host_func` and made importable with
`Linker::define`.

`--jit` compiles functions to x86-64 machine code before running them. It
handles every instruction the interpreter does. A function is only left to the
interpreter if its stack frame is very large, or it needs SSE4.1 or POPCNT and
the CPU lacks them.

```sh
./target/release/wasm-runtime --jit --invoke fib fib.wasm 32
```

# How it works

1. `src/sections/` and `src/instructions.rs` decode the binary.
2. `src/compile.rs` type checks the module and turns each function into a flat
   list of register-style ops: branch targets are already worked out, and each
   op names the stack-frame slots it reads and writes.
3. `src/runtime/` instantiates modules and interprets those ops.
4. `src/numeric.rs` has one table row per numeric, load and store instruction.
5. `src/wasi.rs` implements the WASI host functions.
6. `src/jit/` is the baseline compiler from ops to x86-64.

# Tests

```sh
cargo test
```

The official spec tests are not part of this repo. To run them:

```sh
git clone --depth 1 --branch wg-2.0 https://github.com/WebAssembly/spec.git ../wasm-spec
WASM_SPEC_TESTS=../wasm-spec/test/core cargo test --release --test spec -- --nocapture
```

Set `WASM_JIT=1` to run them with the JIT enabled.

# Roadmap

-------

* [x] Read all sections (custom sections are skipped)
* [x] All WebAssembly 2.0 instructions except SIMD
* [x] Validation
* [x] Linking, imports and host functions
* [x] WASI (`wasi_snapshot_preview1` and `wasi_unstable`)
    * [x] args, environment, stdin/stdout/stderr, clocks, random, exit
    * [ ] files and directories
    * [x] `_start`, `_initialize`
* [ ] SIMD (`v128`)
* [ ] WebAssembly 3.0 features (GC, exceptions, tail calls, memory64, ...)
* [ ] Component model (`wasm32-wasip2`)
* [ ] JIT
    * [x] every instruction
    * [x] calls between compiled, interpreted and host functions
    * [x] indirect calls within an instance, without going back to the runtime
    * [x] the busiest locals and stack values of each function kept in registers
    * [x] comparisons fused with branches, constants built into instructions
    * [ ] registers chosen per loop rather than per function

# build.sh

compiles all .wat files in the wat folder in .wasm fils in wasm folder. This is used
for testing purposes. 
