//! Runs the official WebAssembly spec tests. They are not vendored: point
//! `WASM_SPEC_TESTS` at the `test/core` directory of
//! https://github.com/WebAssembly/spec (tag `wg-2.0`). Without it the test is
//! skipped.

use std::collections::HashMap;
use std::path::Path;

use wasm_runtime::{Error, Extern, FuncType, Instance, Linker, Module, Store, Value, ValueType};
use wast::core::{HeapType, NanPattern, WastArgCore, WastRetCore};
use wast::lexer::Lexer;
use wast::parser::{self, ParseBuffer};
use wast::{QuoteWat, Wast, WastArg, WastDirective, WastExecute, WastInvoke, WastRet, Wat};

/// The host module the spec tests import from.
fn spectest(store: &mut Store, linker: &mut Linker) {
    use ValueType::{F32, F64, I32, I64};
    let prints: [(&str, &[ValueType]); 7] = [
        ("print", &[]),
        ("print_i32", &[I32]),
        ("print_i64", &[I64]),
        ("print_f32", &[F32]),
        ("print_f64", &[F64]),
        ("print_i32_f32", &[I32, F32]),
        ("print_f64_f64", &[F64, F64]),
    ];
    for (name, params) in prints.iter() {
        let ty = FuncType { params: params.to_vec(), results: vec![] };
        let f = store.host_func(ty, Box::new(|_, _| Ok(vec![])));
        linker.define("spectest", name, f);
    }
    let globals = [
        ("global_i32", Value::I32(666)),
        ("global_i64", Value::I64(666)),
        ("global_f32", Value::F32(666.6)),
        ("global_f64", Value::F64(666.6)),
    ];
    for (name, value) in globals.iter() {
        let g = store.global(*value, false);
        linker.define("spectest", name, g);
    }
    let table = store.table(ValueType::FuncRef, 10, Some(20));
    linker.define("spectest", "table", table);
    let memory = store.memory(1, Some(2));
    linker.define("spectest", "memory", memory);
}

#[derive(Default)]
struct Script {
    store: Store,
    linker: Linker,
    named: HashMap<String, Instance>,
    last: Option<Instance>,
}

fn argument(arg: &WastArg) -> Value {
    match arg {
        WastArg::Core(WastArgCore::I32(v)) => Value::I32(*v),
        WastArg::Core(WastArgCore::I64(v)) => Value::I64(*v),
        WastArg::Core(WastArgCore::F32(v)) => Value::F32(f32::from_bits(v.bits)),
        WastArg::Core(WastArgCore::F64(v)) => Value::F64(f64::from_bits(v.bits)),
        WastArg::Core(WastArgCore::RefNull(HeapType::Func)) => Value::FuncRef(None),
        WastArg::Core(WastArgCore::RefNull(_)) => Value::ExternRef(None),
        WastArg::Core(WastArgCore::RefExtern(v)) => Value::ExternRef(Some(*v)),
        other => panic!("unsupported argument {:?}", other),
    }
}

fn matches(actual: &Value, expected: &WastRet) -> bool {
    let expected = match expected {
        WastRet::Core(e) => e,
        _ => return false,
    };
    match (actual, expected) {
        (Value::I32(a), WastRetCore::I32(e)) => a == e,
        (Value::I64(a), WastRetCore::I64(e)) => a == e,
        (Value::F32(a), WastRetCore::F32(e)) => match e {
            NanPattern::CanonicalNan => a.to_bits() & 0x7FFF_FFFF == 0x7FC0_0000,
            NanPattern::ArithmeticNan => a.to_bits() & 0x7FC0_0000 == 0x7FC0_0000,
            NanPattern::Value(v) => a.to_bits() == v.bits,
        },
        (Value::F64(a), WastRetCore::F64(e)) => match e {
            NanPattern::CanonicalNan => a.to_bits() & (u64::MAX >> 1) == 0x7FF8 << 48,
            NanPattern::ArithmeticNan => a.to_bits() & (0x7FF8 << 48) == 0x7FF8 << 48,
            NanPattern::Value(v) => a.to_bits() == v.bits,
        },
        (Value::FuncRef(a), WastRetCore::RefNull(_)) => a.is_none(),
        (Value::ExternRef(a), WastRetCore::RefNull(_)) => a.is_none(),
        (Value::ExternRef(a), WastRetCore::RefExtern(e)) => *a == Some(*e),
        (Value::FuncRef(a), WastRetCore::RefFunc(_)) => a.is_some(),
        _ => false,
    }
}

impl Script {
    fn instance(&self, id: Option<wast::token::Id>) -> Result<Instance, Error> {
        let found = match id {
            Some(id) => self.named.get(id.name()).copied(),
            None => self.last,
        };
        found.ok_or_else(|| Error::Link("no such module".into()))
    }

    fn instantiate(&mut self, bytes: &[u8]) -> Result<Instance, Error> {
        let mut module = Module::from_bytes(bytes)?;
        if std::env::var_os("WASM_JIT").is_some() {
            module.jit();
        }
        self.linker.instantiate(&mut self.store, &module)
    }

    fn invoke(&mut self, call: &WastInvoke) -> Result<Vec<Value>, Error> {
        let instance = self.instance(call.module)?;
        let args: Vec<Value> = call.args.iter().map(argument).collect();
        self.store.invoke_export(instance, call.name, &args)
    }

    fn execute(&mut self, exec: WastExecute) -> Result<Vec<Value>, Error> {
        match exec {
            WastExecute::Invoke(call) => self.invoke(&call),
            WastExecute::Wat(mut wat) => {
                let bytes = wat.encode().expect("encodable module");
                self.instantiate(&bytes).map(|_| vec![])
            }
            WastExecute::Get { module, global } => {
                let instance = self.instance(module)?;
                match self.store.export(instance, global) {
                    Some(Extern::Global(g)) => Ok(vec![self.store.global_value(g)]),
                    _ => Err(Error::Link("no such global".into())),
                }
            }
        }
    }

    fn run(&mut self, directive: WastDirective) -> Result<(), String> {
        match directive {
            WastDirective::Wat(mut wat) => {
                let id = match &wat {
                    QuoteWat::Wat(Wat::Module(m)) => m.id.map(|i| i.name().to_string()),
                    _ => None,
                };
                let bytes = wat.encode().map_err(|e| e.to_string())?;
                self.last = None;
                let instance = self.instantiate(&bytes).map_err(|e| e.to_string())?;
                self.last = Some(instance);
                if let Some(id) = id {
                    self.named.insert(id, instance);
                }
            }
            WastDirective::Register { name, module, .. } => {
                let instance = self.instance(module).map_err(|e| e.to_string())?;
                self.linker.register(&self.store, name, instance);
            }
            WastDirective::Invoke(call) => {
                self.invoke(&call).map_err(|e| e.to_string())?;
            }
            WastDirective::AssertReturn { exec, results, .. } => {
                let actual = self.execute(exec).map_err(|e| e.to_string())?;
                if actual.len() != results.len()
                    || !actual.iter().zip(&results).all(|(a, e)| matches(a, e))
                {
                    return Err(format!("got {:?}, expected {:?}", actual, results));
                }
            }
            WastDirective::AssertTrap { exec, message, .. } => match self.execute(exec) {
                Err(Error::Trap(t)) if message.starts_with(&t.to_string()) => {}
                other => return Err(format!("expected trap {:?}, got {:?}", message, other)),
            },
            WastDirective::AssertExhaustion { call, message, .. } => match self.invoke(&call) {
                Err(Error::Trap(t)) if message.starts_with(&t.to_string()) => {}
                other => return Err(format!("expected trap {:?}, got {:?}", message, other)),
            },
            WastDirective::AssertInvalid { mut module, message, .. } => {
                let bytes = module.encode().map_err(|e| e.to_string())?;
                match Module::from_bytes(&bytes) {
                    Err(Error::Invalid(_)) => {}
                    Err(e) => return Err(format!("expected invalid ({}), got {}", message, e)),
                    Ok(_) => return Err(format!("accepted invalid module: {}", message)),
                }
            }
            WastDirective::AssertMalformed { mut module, message, .. } => {
                // Quoted modules test a text parser, which we do not have.
                if let QuoteWat::Wat(_) = module {
                    let bytes = module.encode().map_err(|e| e.to_string())?;
                    match Module::from_bytes(&bytes) {
                        Err(Error::Malformed(_)) => {}
                        Err(e) => return Err(format!("expected malformed ({}), got {}", message, e)),
                        Ok(_) => return Err(format!("accepted malformed module: {}", message)),
                    }
                }
            }
            WastDirective::AssertUnlinkable { mut module, message, .. } => {
                let bytes = module.encode().map_err(|e| e.to_string())?;
                match self.instantiate(&bytes) {
                    Err(Error::Link(_)) => {}
                    other => return Err(format!("expected link error ({}), got {:?}", message, other.map(|_| ()))),
                }
            }
            WastDirective::AssertException { .. } => return Err("unsupported directive".into()),
        }
        Ok(())
    }
}

fn span_of(directive: &WastDirective) -> wast::token::Span {
    match directive {
        WastDirective::Wat(QuoteWat::Wat(Wat::Module(m))) => m.span,
        WastDirective::Wat(QuoteWat::QuoteModule(span, _)) => *span,
        WastDirective::AssertMalformed { span, .. }
        | WastDirective::AssertInvalid { span, .. }
        | WastDirective::Register { span, .. }
        | WastDirective::AssertTrap { span, .. }
        | WastDirective::AssertReturn { span, .. }
        | WastDirective::AssertExhaustion { span, .. }
        | WastDirective::AssertUnlinkable { span, .. }
        | WastDirective::AssertException { span, .. } => *span,
        WastDirective::Invoke(call) => call.span,
        _ => wast::token::Span::from_offset(0),
    }
}

/// The pinned `wast` crate is older than the test suite, so a few constructs
/// are rewritten into forms it understands.
fn work_around_parser(name: &str, source: String) -> String {
    match name {
        // It cannot parse an empty `(data)` or `(data $name)` segment.
        "data.wast" => source
            .lines()
            .map(|line| {
                let t = line.trim();
                let empty = t.starts_with("(data") && t.ends_with(')') && t.matches(' ').count() <= 1
                    && !t.contains('"') && t.matches('(').count() == 1;
                if empty { "" } else { line }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        // Nor this folded `if` condition.
        "if.wast" => source.replace(
            "(if (i32.const 1) (i32.eqz) (then) (else))",
            "(if (i32.eqz (i32.const 1)) (then) (else))",
        ),
        _ => source,
    }
}

/// It also does not end a `;;` comment at a lone carriage return.
const PARSER_FAILURES: [&str; 1] = ["comments.wast:105:"];

/// Returns (passed, failure messages).
fn run_file(path: &Path) -> (usize, Vec<String>) {
    let name = path.file_name().unwrap().to_string_lossy().into_owned();
    let source = work_around_parser(&name, std::fs::read_to_string(path).unwrap());
    // names.wast deliberately uses unusual unicode.
    let mut lexer = Lexer::new(&source);
    lexer.allow_confusing_unicode(true);
    let buffer = match ParseBuffer::new_with_lexer(lexer) {
        Ok(b) => b,
        Err(e) => return (0, vec![format!("{}: cannot lex: {}", name, e)]),
    };
    let wast = match parser::parse::<Wast>(&buffer) {
        Ok(w) => w,
        Err(e) => return (0, vec![format!("{}: cannot parse: {}", name, e)]),
    };

    let mut script = Script::default();
    spectest(&mut script.store, &mut script.linker);
    let (mut passed, mut failures) = (0, vec![]);
    for directive in wast.directives {
        let line = span_of(&directive).linecol_in(&source).0 + 1;
        match script.run(directive) {
            Ok(()) => passed += 1,
            Err(e) => {
                let failure = format!("{}:{}: {}", name, line, e);
                if PARSER_FAILURES.iter().any(|known| failure.starts_with(known)) {
                    eprintln!("skipped (test parser limitation): {}", failure);
                } else {
                    failures.push(failure);
                }
            }
        }
    }
    (passed, failures)
}

#[test]
fn spec_tests() {
    let dir = match std::env::var("WASM_SPEC_TESTS") {
        Ok(d) => d,
        Err(_) => {
            eprintln!("skipped: set WASM_SPEC_TESTS to run the spec tests");
            return;
        }
    };
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .expect("cannot read WASM_SPEC_TESTS")
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().map_or(false, |e| e == "wast"))
        .collect();
    files.sort();

    let (mut passed, mut failures) = (0, vec![]);
    for file in &files {
        let (p, f) = run_file(file);
        passed += p;
        failures.extend(f);
    }
    eprintln!("{} files, {} directives passed, {} failed", files.len(), passed, failures.len());
    for failure in failures.iter().take(60) {
        eprintln!("{}", failure);
    }
    assert!(failures.is_empty());
}
