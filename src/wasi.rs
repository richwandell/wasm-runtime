//! The parts of WASI preview 1 (and its predecessor `wasi_unstable`) that
//! command line programs need: arguments, environment, the three standard
//! streams, clocks, randomness and exit. There is no filesystem access.

use std::cell::RefCell;
use std::io::{Read, Write};
use std::rc::Rc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::error::Trap;
use crate::module::Module;
use crate::runtime::{Caller, Linker, Store, Value};
use crate::types::{FuncType, ValueType};

const MODULES: [&str; 2] = ["wasi_snapshot_preview1", "wasi_unstable"];

type Errno = i32;
const SUCCESS: Errno = 0;
const BADF: Errno = 8;
const FAULT: Errno = 21;
const INVAL: Errno = 28;
const IO: Errno = 29;
const NOSYS: Errno = 52;
const SPIPE: Errno = 70;

pub struct Wasi {
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub stdin: Box<dyn Read>,
    pub stdout: Box<dyn Write>,
    pub stderr: Box<dyn Write>,
    closed: [bool; 3],
    started: Instant,
}

impl Default for Wasi {
    fn default() -> Self {
        Wasi {
            args: vec![],
            env: vec![],
            stdin: Box::new(std::io::stdin()),
            stdout: Box::new(std::io::stdout()),
            stderr: Box::new(std::io::stderr()),
            closed: [false; 3],
            started: Instant::now(),
        }
    }
}

/// Bounds checked access to guest memory.
struct Guest<'a>(&'a mut [u8]);

impl Guest<'_> {
    fn slice(&mut self, at: u32, len: u32) -> Result<&mut [u8], Errno> {
        let start = at as usize;
        let end = start.checked_add(len as usize).ok_or(FAULT)?;
        self.0.get_mut(start..end).ok_or(FAULT)
    }

    fn write(&mut self, at: u32, bytes: &[u8]) -> Result<(), Errno> {
        self.slice(at, bytes.len() as u32)?.copy_from_slice(bytes);
        Ok(())
    }

    fn write_u32(&mut self, at: u32, v: u32) -> Result<(), Errno> {
        self.write(at, &v.to_le_bytes())
    }

    fn write_u64(&mut self, at: u32, v: u64) -> Result<(), Errno> {
        self.write(at, &v.to_le_bytes())
    }

    fn read_u32(&mut self, at: u32) -> Result<u32, Errno> {
        let mut b = [0; 4];
        b.copy_from_slice(self.slice(at, 4)?);
        Ok(u32::from_le_bytes(b))
    }

    /// The `(pointer, length)` pairs of a scatter/gather list.
    fn iovecs(&mut self, at: u32, count: u32) -> Result<Vec<(u32, u32)>, Errno> {
        let mut out = vec![];
        for i in 0..count {
            let entry = i.checked_mul(8).and_then(|o| at.checked_add(o)).ok_or(FAULT)?;
            let len_at = entry.checked_add(4).ok_or(FAULT)?;
            out.push((self.read_u32(entry)?, self.read_u32(len_at)?));
        }
        Ok(out)
    }

    /// Writes a string table in the layout used by `args_get`.
    fn strings(&mut self, strings: &[String], mut pointers: u32, mut buffer: u32) -> Result<(), Errno> {
        for s in strings {
            self.write_u32(pointers, buffer)?;
            self.write(buffer, s.as_bytes())?;
            self.write(buffer + s.len() as u32, &[0])?;
            pointers += 4;
            buffer += s.len() as u32 + 1;
        }
        Ok(())
    }

    fn string_sizes(&mut self, strings: &[String], count: u32, size: u32) -> Result<(), Errno> {
        self.write_u32(count, strings.len() as u32)?;
        let bytes: usize = strings.iter().map(|s| s.len() + 1).sum();
        self.write_u32(size, bytes as u32)
    }
}

impl Wasi {
    fn env_strings(&self) -> Vec<String> {
        self.env.iter().map(|(k, v)| format!("{}={}", k, v)).collect()
    }

    fn is_open(&self, fd: u32) -> bool {
        fd < 3 && !self.closed[fd as usize]
    }

    fn fd_write(&mut self, mem: &mut Guest, fd: u32, iovs: u32, len: u32, written: u32) -> Result<(), Errno> {
        if !self.is_open(fd) || fd == 0 {
            return Err(BADF);
        }
        let out = if fd == 1 { &mut self.stdout } else { &mut self.stderr };
        let mut total = 0u32;
        for (at, n) in mem.iovecs(iovs, len)? {
            out.write_all(mem.slice(at, n)?).map_err(|_| IO)?;
            total = total.checked_add(n).ok_or(INVAL)?;
        }
        out.flush().map_err(|_| IO)?;
        mem.write_u32(written, total)
    }

    fn fd_read(&mut self, mem: &mut Guest, fd: u32, iovs: u32, len: u32, read: u32) -> Result<(), Errno> {
        if !self.is_open(fd) || fd != 0 {
            return Err(BADF);
        }
        let mut total = 0;
        // One read only: asking again could block on an interactive stream.
        if let Some((at, n)) = mem.iovecs(iovs, len)?.into_iter().find(|(_, n)| *n > 0) {
            total = self.stdin.read(mem.slice(at, n)?).map_err(|_| IO)? as u32;
        }
        mem.write_u32(read, total)
    }

    fn call(&mut self, name: &str, unstable: bool, mem: &mut Guest, args: &[Value]) -> Result<(), Errno> {
        let int = |i: usize| match args.get(i) {
            Some(Value::I32(v)) => *v as u32,
            _ => 0,
        };
        match name {
            "args_get" => mem.strings(&self.args, int(0), int(1)),
            "args_sizes_get" => mem.string_sizes(&self.args, int(0), int(1)),
            "environ_get" => mem.strings(&self.env_strings(), int(0), int(1)),
            "environ_sizes_get" => mem.string_sizes(&self.env_strings(), int(0), int(1)),
            "clock_res_get" => mem.write_u64(int(1), 1),
            "clock_time_get" => {
                let time = match int(0) {
                    0 => SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default(),
                    1..=3 => self.started.elapsed(),
                    _ => return Err(INVAL),
                };
                mem.write_u64(int(2), time.as_nanos() as u64)
            }
            "random_get" => getrandom::getrandom(mem.slice(int(0), int(1))?).map_err(|_| IO),
            "fd_write" => self.fd_write(mem, int(0), int(1), int(2), int(3)),
            "fd_read" => self.fd_read(mem, int(0), int(1), int(2), int(3)),
            "fd_close" => {
                if !self.is_open(int(0)) {
                    return Err(BADF);
                }
                self.closed[int(0) as usize] = true;
                Ok(())
            }
            // The standard streams cannot seek.
            "fd_seek" => Err(if self.is_open(int(0)) { SPIPE } else { BADF }),
            "fd_fdstat_get" => {
                if !self.is_open(int(0)) {
                    return Err(BADF);
                }
                let mut stat = [0u8; 24];
                stat[0] = 2; // character device
                let rights: u64 = if int(0) == 0 { 1 << 1 } else { 1 << 6 };
                stat[8..16].copy_from_slice(&rights.to_le_bytes());
                mem.write(int(1), &stat)
            }
            "fd_filestat_get" => {
                if !self.is_open(int(0)) {
                    return Err(BADF);
                }
                let mut stat = vec![0u8; if unstable { 56 } else { 64 }];
                stat[16] = 2;
                mem.write(int(1), &stat)
            }
            // No preopened directories.
            "fd_prestat_get" | "fd_prestat_dir_name" => Err(BADF),
            "sched_yield" => Ok(()),
            _ => Err(NOSYS),
        }
    }

    /// Defines every WASI function `module` imports. Functions that are not
    /// implemented are still linked, and report `ENOSYS` when called.
    pub fn define(self, store: &mut Store, linker: &mut Linker, module: &Module) {
        let wasi = Rc::new(RefCell::new(self));
        for (from, name, ty) in linker.missing_functions(module) {
            if !MODULES.contains(&from) {
                continue;
            }
            let expected = signature(name);
            let ty: FuncType = expected.unwrap_or_else(|| ty.clone());
            let (wasi, name_owned, unstable) = (wasi.clone(), name.to_string(), from == MODULES[1]);
            let returns_errno = ty.results == [ValueType::I32];
            let func = store.host_func(
                ty,
                Box::new(move |caller: Caller, args: &[Value]| {
                    if name_owned == "proc_exit" {
                        return match args {
                            [Value::I32(code)] => Err(Trap::Exit(*code)),
                            _ => Err(Trap::Host("bad proc_exit call".into())),
                        };
                    }
                    let mut mem = Guest(caller.memory);
                    let errno = match wasi.borrow_mut().call(&name_owned, unstable, &mut mem, args) {
                        Ok(()) => SUCCESS,
                        Err(e) => e,
                    };
                    if returns_errno {
                        Ok(vec![Value::I32(errno)])
                    } else {
                        Err(Trap::Host(format!("unsupported WASI function {}", name_owned)))
                    }
                }),
            );
            linker.define(from, name, func);
        }
    }
}

/// Types of the implemented functions, so a module declaring the wrong one is
/// rejected at link time.
fn signature(name: &str) -> Option<FuncType> {
    use ValueType::{I32, I64};
    let params: &[ValueType] = match name {
        "proc_exit" => return Some(FuncType { params: vec![I32], results: vec![] }),
        "sched_yield" => &[],
        "fd_close" => &[I32],
        "args_get" | "args_sizes_get" | "environ_get" | "environ_sizes_get" | "clock_res_get"
        | "random_get" | "fd_fdstat_get" | "fd_filestat_get" | "fd_prestat_get" => &[I32, I32],
        "fd_prestat_dir_name" => &[I32, I32, I32],
        "clock_time_get" => &[I32, I64, I32],
        "fd_write" | "fd_read" => &[I32, I32, I32, I32],
        "fd_seek" => &[I32, I64, I32, I32],
        _ => return None,
    };
    Some(FuncType { params: params.to_vec(), results: vec![I32] })
}
