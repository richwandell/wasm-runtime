use std::process::exit;

use wasm_runtime::wasi::Wasi;
use wasm_runtime::{Error, Extern, Linker, Module, Store, Trap, Value, ValueType};

const USAGE: &str = "\
usage: wasm-runtime [options] <file.wasm> [args...]

Runs a WASI command module (its `_start` export), or a single export.

options:
  --invoke <name>   call an exported function, parsing args to match its type
  --jit             compile supported functions to machine code (x86-64)
  --env <KEY=VAL>   set a WASI environment variable (repeatable)
  -h, --help        show this help";

struct Options {
    path: String,
    invoke: Option<String>,
    env: Vec<(String, String)>,
    args: Vec<String>,
    jit: bool,
}

fn parse_options() -> Option<Options> {
    let mut args = std::env::args().skip(1);
    let mut invoke = None;
    let mut env = vec![];
    let mut jit = false;
    let path = loop {
        let arg = args.next()?;
        match arg.as_str() {
            "-h" | "--help" => return None,
            "--jit" => jit = true,
            "--invoke" => invoke = Some(args.next()?),
            "--env" => {
                let pair = args.next()?;
                let (k, v) = pair.split_once('=')?;
                env.push((k.to_string(), v.to_string()));
            }
            _ if arg.starts_with('-') => return None,
            _ => break arg,
        }
    };
    Some(Options { path, invoke, env, args: args.collect(), jit })
}

fn parse_value(text: &str, ty: ValueType) -> Result<Value, String> {
    let error = || format!("{:?} is not a valid {:?}", text, ty);
    Ok(match ty {
        // Accept both signed and unsigned spellings.
        ValueType::I32 => Value::I32(
            text.parse::<i32>()
                .or_else(|_| text.parse::<u32>().map(|v| v as i32))
                .map_err(|_| error())?,
        ),
        ValueType::I64 => Value::I64(
            text.parse::<i64>()
                .or_else(|_| text.parse::<u64>().map(|v| v as i64))
                .map_err(|_| error())?,
        ),
        ValueType::F32 => Value::F32(text.parse().map_err(|_| error())?),
        ValueType::F64 => Value::F64(text.parse().map_err(|_| error())?),
        _ => return Err(format!("cannot pass a {:?} on the command line", ty)),
    })
}

fn format_value(value: &Value) -> String {
    match value {
        Value::I32(v) => v.to_string(),
        Value::I64(v) => v.to_string(),
        Value::F32(v) => v.to_string(),
        Value::F64(v) => v.to_string(),
        other => format!("{:?}", other),
    }
}

fn run(options: Options) -> Result<(), String> {
    let text = |e: Error| e.to_string();
    let bytes = std::fs::read(&options.path).map_err(|e| format!("{}: {}", options.path, e))?;
    let mut module = Module::from_bytes(&bytes).map_err(text)?;
    if options.jit {
        let (compiled, total) = module.jit();
        eprintln!("jit: compiled {} of {} functions", compiled, total);
    }

    let mut store = Store::new();
    let mut linker = Linker::new();
    let mut wasi = Wasi::default();
    wasi.env = options.env.clone();
    wasi.args = vec![options.path.clone()];
    if options.invoke.is_none() {
        wasi.args.extend(options.args.iter().cloned());
    }
    wasi.define(&mut store, &mut linker, &module);

    let result = (|| {
        let instance = linker.instantiate(&mut store, &module)?;
        let name = options.invoke.as_deref().unwrap_or("_start");
        let func = match store.export(instance, name) {
            Some(Extern::Func(f)) => f,
            _ => {
                let mut names: Vec<&str> = store
                    .exports(instance)
                    .filter(|(_, e)| matches!(e, Extern::Func(_)))
                    .map(|(n, _)| n)
                    .collect();
                names.sort_unstable();
                return Ok(Err(format!(
                    "no exported function {:?}; exported functions: {}",
                    name,
                    names.join(", ")
                )));
            }
        };
        let mut args = vec![];
        if options.invoke.is_some() {
            // Reactor modules expect to be initialised before use.
            if let Some(Extern::Func(init)) = store.export(instance, "_initialize") {
                store.invoke(init, &[])?;
            }
            let params = store.func_type(func).params.clone();
            if params.len() != options.args.len() {
                return Ok(Err(format!("{} takes {} argument(s)", name, params.len())));
            }
            for (text, ty) in options.args.iter().zip(params) {
                match parse_value(text, ty) {
                    Ok(v) => args.push(v),
                    Err(e) => return Ok(Err(e)),
                }
            }
        }
        for value in store.invoke(func, &args)? {
            println!("{}", format_value(&value));
        }
        Ok(Ok(()))
    })();

    match result {
        Ok(outcome) => outcome,
        Err(Error::Trap(Trap::Exit(code))) => exit(code),
        Err(e) => Err(text(e)),
    }
}

fn main() {
    let options = match parse_options() {
        Some(o) => o,
        None => {
            eprintln!("{}", USAGE);
            exit(2);
        }
    };
    if let Err(message) = run(options) {
        eprintln!("error: {}", message);
        exit(1);
    }
}
