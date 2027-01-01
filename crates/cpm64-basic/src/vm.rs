//! Bytecode compiler, serializer and VM. The interpreter and the
//! compiled-program runtime both execute this bytecode.

use crate::parse::{parse_program, DeleteTarget, Expr, Sep, Stmt, VarRef};
use crate::{fabs, ffloor, format_number, fround, ftrunc, parse_number, Host, Value};
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

#[derive(Clone, Debug, PartialEq)]
enum Instr {
    Line(u32),
    PushNum(f64),
    PushStr(u32),
    Load(u32),
    Store(u32),
    LoadArr(u32, u8),
    StoreArr(u32, u8),
    Dim(u32, u8),
    Bin(u8), // op code below
    Un(u8),
    Jump(u32),
    JumpIfFalse(u32),
    GotoLine,
    GosubLine,
    Return,
    PrintItem(u8), // sep: 0 semi, 1 comma, 2 end(newline)
    PrintChanBegin(bool), // has record; channel[, record] on stack
    PrintChan(u8), // sep; value on stack, buffered to statement end
    PrintChanEnd(u8), // sep of last item (2 = newline at end)
    PrintNewline,
    InputList(u32, Vec<(u32, u8)>), // prompt idx, (var, ndims) list
    InputChanBegin(u8), // flags: 1 has record, 2 field-wise list
    InputChan(u32), // var; channel context from InputChanBegin
    InputChanEnd,
    ReadChanBegin(bool), // has record; channel[, record] on stack
    ReadChan(u32), // var
    ReadChanArr(u32, u8),
    ReadChanEnd,
    FileDecl(u32, bool), // name var, has record length on stack
    IfEnd(u32), // target line; channel on stack
    OnGoto(Vec<u32>),
    OnGosub(Vec<u32>),
    CallUser(u32, u8), // FN name idx, argc
    FuncReturn,
    Out,
    ForInit(u32),
    ForNext(u32, u32), // var, jump target
    Func(u8, u8),      // function id, argc
    Open(u8),          // mode; name, chan on stack
    Close,
    CloseAll,
    FileOpen(u8), // flags: 1 chan, 2 reclen; name[, chan][, reclen]
    DeleteChan,   // channel on stack
    DeleteName,   // name on stack
    Read(u32),
    ReadArr(u32, u8),
    Restore,
    Color(bool), // has bg
    Font,
    Cls,
    Randomize(bool),
    End,
    Pop,
}

const OP_ADD: u8 = 0;
const OP_SUB: u8 = 1;
const OP_MUL: u8 = 2;
const OP_DIV: u8 = 3;
const OP_MOD: u8 = 4;
const OP_POW: u8 = 5;
const OP_EQ: u8 = 6;
const OP_NE: u8 = 7;
const OP_LT: u8 = 8;
const OP_GT: u8 = 9;
const OP_LE: u8 = 10;
const OP_GE: u8 = 11;
const OP_AND: u8 = 12;
const OP_OR: u8 = 13;
const OP_XOR: u8 = 14;

fn bin_op(op: &str) -> u8 {
    match op {
        "+" => OP_ADD,
        "-" => OP_SUB,
        "*" => OP_MUL,
        "/" => OP_DIV,
        "MOD" => OP_MOD,
        "^" => OP_POW,
        "=" => OP_EQ,
        "<>" => OP_NE,
        "<" => OP_LT,
        ">" => OP_GT,
        "<=" => OP_LE,
        ">=" => OP_GE,
        "AND" => OP_AND,
        "XOR" => OP_XOR,
        _ => OP_OR,
    }
}

fn func_id(name: &str) -> u8 {
    match name {
        "ABS" => 0,
        "INT" => 1,
        "SGN" => 2,
        "SQR" => 3,
        "RND" => 4,
        "LEN" => 5,
        "VAL" => 6,
        "STR$" => 7,
        "CHR$" => 8,
        "ASC" => 9,
        "LEFT$" => 10,
        "RIGHT$" => 11,
        "MID$" => 12,
        "INSTR" => 13,
        "UPPER$" => 14,
        "LOWER$" => 15,
        "EOF" => 16,
        "BDOS" => 17,
        "SIN" => 18,
        "COS" => 19,
        "ATN" => 20,
        "EXP" => 21,
        "LOG" => 22,
        "TAN" => 23,
        "COSH" => 24,
        "SINH" => 25,
        "FRE" => 26,
        "POS" => 27,
        "TAB" => 28,
        _ => 29, // INP
    }
}

#[derive(Clone, Debug, Default)]
pub struct Bytecode {
    strings: Vec<String>,
    names: Vec<String>,
    data: Vec<Value>,
    line_pc: Vec<(u32, u32)>,
    code: Vec<Instr>,
    funcs: Vec<UserFunc>,
}

/// A DEF FN user function: body code is appended after the main
/// program's End; entry is its pc there.
#[derive(Clone, Debug, PartialEq)]
struct UserFunc {
    name: u32, // names idx
    params: Vec<u32>, // names idx
    entry: u32,
}

struct Compiler {
    bc: Bytecode,
    loops: Vec<LoopCtx>,
    defs: Vec<String>,
}

enum LoopCtx {
    For { var: u32, start_pc: u32, end: Expr, step: Option<Expr> },
    While { start_pc: u32, exit_patch: usize },
}

impl Compiler {
    fn string_idx(&mut self, s: &str) -> u32 {
        if let Some(i) = self.bc.strings.iter().position(|x| x == s) {
            return i as u32;
        }
        self.bc.strings.push(String::from(s));
        (self.bc.strings.len() - 1) as u32
    }
    fn name_idx(&mut self, s: &str) -> u32 {
        if let Some(i) = self.bc.names.iter().position(|x| x == s) {
            return i as u32;
        }
        self.bc.names.push(String::from(s));
        (self.bc.names.len() - 1) as u32
    }
    fn emit(&mut self, i: Instr) -> usize {
        self.bc.code.push(i);
        self.bc.code.len() - 1
    }
    fn here(&self) -> u32 {
        self.bc.code.len() as u32
    }
    fn patch_jump(&mut self, at: usize, target: u32) {
        match &mut self.bc.code[at] {
            Instr::Jump(t) | Instr::JumpIfFalse(t) => *t = target,
            _ => {}
        }
    }

    fn expr(&mut self, e: &Expr) -> Result<(), String> {
        match e {
            Expr::Num(n) => {
                self.emit(Instr::PushNum(*n));
            }
            Expr::Str(s) => {
                let i = self.string_idx(s);
                self.emit(Instr::PushStr(i));
            }
            Expr::Var(name) => {
                let i = self.name_idx(name);
                self.emit(Instr::Load(i));
            }
            Expr::Arr(name, idx) => {
                for x in idx {
                    self.expr(x)?;
                }
                let i = self.name_idx(name);
                self.emit(Instr::LoadArr(i, idx.len() as u8));
            }
            Expr::Bin(op, l, r) => {
                self.expr(l)?;
                self.expr(r)?;
                self.emit(Instr::Bin(bin_op(op)));
            }
            Expr::Un(op, x) => {
                self.expr(x)?;
                self.emit(Instr::Un(if *op == "NOT" { 1 } else { 0 }));
            }
            Expr::Func(name, args) => {
                for a in args {
                    self.expr(a)?;
                }
                if name.starts_with("FN") {
                    if !self.defs.iter().any(|d| d == name) {
                        return Err(format!(
                            "function {name} is not defined (DEF {name}(...) = ...)"
                        ));
                    }
                    let i = self.name_idx(name);
                    self.emit(Instr::CallUser(i, args.len() as u8));
                } else {
                    self.emit(Instr::Func(func_id(name), args.len() as u8));
                }
            }
        }
        Ok(())
    }

    fn store_var(&mut self, v: &VarRef) -> Result<(), String> {
        // Value already on stack; indices must be under it, so the
        // caller compiles indices first (see let_stmt).
        let i = self.name_idx(&v.name);
        if v.indices.is_empty() {
            self.emit(Instr::Store(i));
        } else {
            self.emit(Instr::StoreArr(i, v.indices.len() as u8));
        }
        Ok(())
    }

    fn let_stmt(&mut self, v: &VarRef, e: &Expr) -> Result<(), String> {
        for x in &v.indices {
            self.expr(x)?;
        }
        self.expr(e)?;
        self.store_var(v)
    }

    fn stmts(&mut self, list: &[Stmt]) -> Result<(), String> {
        for s in list {
            self.stmt(s)?;
        }
        Ok(())
    }

    fn stmt(&mut self, s: &Stmt) -> Result<(), String> {
        match s {
            Stmt::Rem | Stmt::Data(_) => {}
            Stmt::Print { chan, record, items } => {
                if let Some(c) = chan {
                    self.expr(c)?;
                    if let Some(r) = record {
                        self.expr(r)?;
                    }
                    self.emit(Instr::PrintChanBegin(record.is_some()));
                    if items.is_empty() {
                        let empty = self.string_idx("");
                        self.emit(Instr::PushStr(empty));
                        self.emit(Instr::PrintChan(2));
                        self.emit(Instr::PrintChanEnd(2));
                    } else {
                        let mut last = 2u8;
                        for (e, sep) in items {
                            let code = match sep {
                                Sep::Semi => 0,
                                Sep::Comma => 1,
                                Sep::End => 2,
                            };
                            last = code;
                            self.expr(e)?;
                            self.emit(Instr::PrintChan(code));
                        }
                        self.emit(Instr::PrintChanEnd(last));
                    }
                } else if items.is_empty() {
                    self.emit(Instr::PrintNewline);
                } else {
                    for (e, sep) in items {
                        let code = match sep {
                            Sep::Semi => 0,
                            Sep::Comma => 1,
                            Sep::End => 2,
                        };
                        self.expr(e)?;
                        self.emit(Instr::PrintItem(code));
                    }
                }
            }
            Stmt::Input { chan, record, prompt, vars } => {
                if let Some(c) = chan {
                    self.expr(c)?;
                    if let Some(r) = record {
                        self.expr(r)?;
                    }
                    // One variable reads a whole line (INPUT #1, L$);
                    // a list reads comma-separated fields, the
                    // classic INPUT #1; LINE$; NUM form.
                    let flags = (record.is_some() as u8)
                        | if vars.len() > 1 { 2 } else { 0 };
                    self.emit(Instr::InputChanBegin(flags));
                    for v in vars {
                        for x in &v.indices {
                            self.expr(x)?;
                        }
                        let i = self.name_idx(&v.name);
                        if v.indices.is_empty() {
                            self.emit(Instr::InputChan(i));
                        } else {
                            let tmp = if v.name.ends_with('$') {
                                "\u{1}TMP$"
                            } else {
                                "\u{1}TMP"
                            };
                            let t = self.name_idx(tmp);
                            self.emit(Instr::InputChan(t));
                            self.emit(Instr::Load(t));
                            self.store_var(v)?;
                        }
                    }
                    self.emit(Instr::InputChanEnd);
                } else {
                    // One console line for the whole list, classic
                    // style: fields separated by commas or blanks.
                    for v in vars {
                        for x in &v.indices {
                            self.expr(x)?;
                        }
                    }
                    let p = match prompt {
                        Some(p) => self.string_idx(p),
                        None => u32::MAX,
                    };
                    let list: Vec<(u32, u8)> = vars
                        .iter()
                        .map(|v| (self.name_idx(&v.name), v.indices.len() as u8))
                        .collect();
                    self.emit(Instr::InputList(p, list));
                }
            }
            Stmt::Let(v, e) => self.let_stmt(v, e)?,
            Stmt::If { cond, then, els } => {
                self.expr(cond)?;
                let jf = self.emit(Instr::JumpIfFalse(0));
                self.stmts(then)?;
                if els.is_empty() {
                    let t = self.here();
                    self.patch_jump(jf, t);
                } else {
                    let j = self.emit(Instr::Jump(0));
                    let t = self.here();
                    self.patch_jump(jf, t);
                    self.stmts(els)?;
                    let t = self.here();
                    self.patch_jump(j, t);
                }
            }
            Stmt::For { var, start, end, step } => {
                // Only the start value is taken now; TO and STEP
                // are re-evaluated at NEXT, as in classic BASIC-E,
                // and STEP 0 loops until something else exits.
                self.expr(start)?;
                let vi = self.name_idx(var);
                self.emit(Instr::ForInit(vi));
                let start_pc = self.here();
                self.loops.push(LoopCtx::For {
                    var: vi,
                    start_pc,
                    end: end.clone(),
                    step: step.clone(),
                });
            }
            Stmt::Next(vars) => {
                let count = if vars.is_empty() { 1 } else { vars.len() };
                for k in 0..count {
                    match self.loops.pop() {
                        Some(LoopCtx::For { var: vi, start_pc, end, step }) => {
                            if let Some(v) = vars.get(k) {
                                if self.name_idx(v) != vi {
                                    return Err(format!("NEXT {v} does not match FOR"));
                                }
                            }
                            self.expr(&end)?;
                            match &step {
                                Some(s) => self.expr(s)?,
                                None => {
                                    self.emit(Instr::PushNum(1.0));
                                }
                            }
                            self.emit(Instr::ForNext(vi, start_pc));
                        }
                        _ => return Err(String::from("NEXT without FOR")),
                    }
                }
            }
            Stmt::While(cond) => {
                let start_pc = self.here();
                self.expr(cond)?;
                let exit_patch = self.emit(Instr::JumpIfFalse(0));
                self.loops.push(LoopCtx::While { start_pc, exit_patch });
            }
            Stmt::Wend => match self.loops.pop() {
                Some(LoopCtx::While { start_pc, exit_patch }) => {
                    self.emit(Instr::Jump(start_pc));
                    let t = self.here();
                    self.patch_jump(exit_patch, t);
                }
                _ => return Err(String::from("WEND without WHILE")),
            },
            Stmt::Goto(e) => {
                self.expr(e)?;
                self.emit(Instr::GotoLine);
            }
            Stmt::Gosub(e) => {
                self.expr(e)?;
                self.emit(Instr::GosubLine);
            }
            Stmt::On { expr, gosub, targets } => {
                self.expr(expr)?;
                if *gosub {
                    self.emit(Instr::OnGosub(targets.clone()));
                } else {
                    self.emit(Instr::OnGoto(targets.clone()));
                }
            }
            Stmt::IfEnd { chan, target } => {
                self.expr(chan)?;
                self.emit(Instr::IfEnd(*target));
            }
            Stmt::Return => {
                self.emit(Instr::Return);
            }
            Stmt::Dim(list) => {
                for (name, dims) in list {
                    for d in dims {
                        self.expr(d)?;
                    }
                    let i = self.name_idx(name);
                    self.emit(Instr::Dim(i, dims.len() as u8));
                }
            }
            Stmt::Def { .. } => {
                // Registered before the program compiles; the
                // statement itself does nothing when reached.
            }
            Stmt::File(files) => {
                for spec in files {
                    match (&spec.var, &spec.chan) {
                        (Some(name), None) => {
                            // Classic FILE F$ / FILE F$(reclen):
                            // channel assigned in order.
                            if let Some(r) = &spec.reclen {
                                self.expr(r)?;
                            }
                            // Ensure the numeric counterpart exists
                            // so the assigned file number can be
                            // stored in it (FILE F$ also sets F).
                            if let Some(base) = name.strip_suffix('$') {
                                self.name_idx(base);
                            }
                            let i = self.name_idx(name);
                            self.emit(Instr::FileDecl(i, spec.reclen.is_some()));
                        }
                        _ => {
                            // FILE "TEST.DAT"(1) and friends: name
                            // expression (or variable) and channel.
                            match (&spec.name, &spec.var) {
                                (Some(e), _) => self.expr(e)?,
                                (None, Some(name)) => {
                                    let i = self.name_idx(name);
                                    self.emit(Instr::Load(i));
                                }
                                (None, None) => {
                                    return Err(String::from("FILE needs a file name"))
                                }
                            }
                            if let Some(c) = &spec.chan {
                                self.expr(c)?;
                            }
                            if let Some(r) = &spec.reclen {
                                self.expr(r)?;
                            }
                            let flags = (spec.chan.is_some() as u8)
                                | if spec.reclen.is_some() { 2 } else { 0 };
                            self.emit(Instr::FileOpen(flags));
                        }
                    }
                }
            }
            Stmt::Open { chan, mode, name } => {
                self.expr(name)?;
                self.expr(chan)?;
                self.emit(Instr::Open(*mode));
            }
            Stmt::Close(chans) => {
                if chans.is_empty() {
                    self.emit(Instr::CloseAll);
                }
                for chan in chans {
                    self.expr(chan)?;
                    self.emit(Instr::Close);
                }
            }
            Stmt::Delete(targets) => {
                for t in targets {
                    match t {
                        DeleteTarget::Chan(e) => {
                            self.expr(e)?;
                            self.emit(Instr::DeleteChan);
                        }
                        DeleteTarget::Name(e) => {
                            self.expr(e)?;
                            self.emit(Instr::DeleteName);
                        }
                    }
                }
            }
            Stmt::Read { chan, record, vars } => {
                if let Some(c) = chan {
                    self.expr(c)?;
                    if let Some(r) = record {
                        self.expr(r)?;
                    }
                    self.emit(Instr::ReadChanBegin(record.is_some()));
                    for v in vars {
                        for x in &v.indices {
                            self.expr(x)?;
                        }
                        let i = self.name_idx(&v.name);
                        if v.indices.is_empty() {
                            self.emit(Instr::ReadChan(i));
                        } else {
                            self.emit(Instr::ReadChanArr(i, v.indices.len() as u8));
                        }
                    }
                    self.emit(Instr::ReadChanEnd);
                } else {
                    for v in vars {
                        for x in &v.indices {
                            self.expr(x)?;
                        }
                        let i = self.name_idx(&v.name);
                        if v.indices.is_empty() {
                            self.emit(Instr::Read(i));
                        } else {
                            self.emit(Instr::ReadArr(i, v.indices.len() as u8));
                        }
                    }
                }
            }
            Stmt::Restore => {
                self.emit(Instr::Restore);
            }
            Stmt::Color(fg, bg) => {
                self.expr(fg)?;
                if let Some(bg) = bg {
                    self.expr(bg)?;
                }
                self.emit(Instr::Color(bg.is_some()));
            }
            Stmt::Font(e) => {
                self.expr(e)?;
                self.emit(Instr::Font);
            }
            Stmt::Cls => {
                self.emit(Instr::Cls);
            }
            Stmt::Out(port, data) => {
                self.expr(port)?;
                self.expr(data)?;
                self.emit(Instr::Out);
            }
            Stmt::Randomize(seed) => {
                if let Some(s) = seed {
                    self.expr(s)?;
                }
                self.emit(Instr::Randomize(seed.is_some()));
            }
            Stmt::End => {
                self.emit(Instr::End);
            }
        }
        Ok(())
    }
}

/// Compile BASIC source to bytecode. Errors name the line.
pub fn compile_program(source: &str) -> Result<Bytecode, String> {
    let lines = parse_program(source)?;
    let mut c = Compiler { bc: Bytecode::default(), loops: Vec::new(), defs: Vec::new() };
    // DATA is collected from the whole program first (classic).
    fn collect(stmts: &[Stmt], data: &mut Vec<Value>) {
        for s in stmts {
            match s {
                Stmt::Data(vals) => data.extend(vals.iter().cloned()),
                Stmt::If { then, els, .. } => {
                    collect(then, data);
                    collect(els, data);
                }
                _ => {}
            }
        }
    }
    // DEF FN definitions are registered before anything compiles,
    // wherever they stand in the program.
    let mut def_stmts: Vec<(String, Vec<String>, Expr)> = Vec::new();
    fn collect_defs(stmts: &[Stmt], out: &mut Vec<(String, Vec<String>, Expr)>) {
        for s in stmts {
            match s {
                Stmt::Def { name, params, body } => {
                    out.push((name.clone(), params.clone(), body.clone()))
                }
                Stmt::If { then, els, .. } => {
                    collect_defs(then, out);
                    collect_defs(els, out);
                }
                _ => {}
            }
        }
    }
    for line in &lines {
        collect(&line.stmts, &mut c.bc.data);
        collect_defs(&line.stmts, &mut def_stmts);
    }
    for (name, _, _) in &def_stmts {
        if c.defs.iter().any(|d| d == name) {
            return Err(format!("function {name} is defined twice"));
        }
        c.defs.push(name.clone());
    }
    for line in &lines {
        c.bc.line_pc.push((line.number, c.here()));
        c.emit(Instr::Line(line.number));
        c.stmts(&line.stmts)
            .map_err(|e| format!("line {}: {e}", line.number))?;
    }
    if !c.loops.is_empty() {
        return Err(String::from("FOR/WHILE without NEXT/WEND"));
    }
    c.emit(Instr::End);
    // User-function bodies after the main program.
    for (name, params, body) in &def_stmts {
        let entry = c.here();
        c.expr(body)
            .map_err(|e| format!("in DEF {name}: {e}"))?;
        c.emit(Instr::FuncReturn);
        let name_idx = c.name_idx(name);
        let param_idx: Vec<u32> = params.iter().map(|p| c.name_idx(p)).collect();
        c.bc.funcs.push(UserFunc { name: name_idx, params: param_idx, entry });
    }
    Ok(c.bc)
}

/// Compile and run source directly (the interpreter path).
pub fn run_source(host: &mut dyn Host, source: &str) -> Result<(), String> {
    let bc = compile_program(source)?;
    run_bytecode(host, &bc)
}

const MAGIC: &[u8; 4] = b"C64B";

impl Bytecode {
    /// Serialize for appending to the BASICRT runtime stub.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        out.push(3); // version (3: CREATE/DELETE/FILE-literal set)
        let put_u32 = |out: &mut Vec<u8>, v: u32| out.extend_from_slice(&v.to_le_bytes());
        put_u32(&mut out, self.strings.len() as u32);
        for s in &self.strings {
            put_u32(&mut out, s.len() as u32);
            out.extend_from_slice(s.as_bytes());
        }
        put_u32(&mut out, self.names.len() as u32);
        for s in &self.names {
            put_u32(&mut out, s.len() as u32);
            out.extend_from_slice(s.as_bytes());
        }
        put_u32(&mut out, self.data.len() as u32);
        for v in &self.data {
            match v {
                Value::Num(n) => {
                    out.push(0);
                    out.extend_from_slice(&n.to_le_bytes());
                }
                Value::Str(s) => {
                    out.push(1);
                    put_u32(&mut out, s.len() as u32);
                    out.extend_from_slice(s.as_bytes());
                }
            }
        }
        put_u32(&mut out, self.line_pc.len() as u32);
        for (line, pc) in &self.line_pc {
            put_u32(&mut out, *line);
            put_u32(&mut out, *pc);
        }
        put_u32(&mut out, self.code.len() as u32);
        for instr in &self.code {
            encode_instr(&mut out, instr);
        }
        put_u32(&mut out, self.funcs.len() as u32);
        for f in &self.funcs {
            put_u32(&mut out, f.name);
            put_u32(&mut out, f.entry);
            put_u32(&mut out, f.params.len() as u32);
            for param in &f.params {
                put_u32(&mut out, *param);
            }
        }
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Bytecode, String> {
        let mut r = Reader { b: bytes, pos: 0 };
        if r.take(4)? != MAGIC {
            return Err(String::from("not a compiled BASIC program"));
        }
        // Version 2 bytecode still runs; version 3 adds the
        // CREATE / DELETE / FILE "name"(chan) instructions.
        if !matches!(r.u8()?, 2 | 3) {
            return Err(String::from(
                "compiled BASIC version not supported (recompile it with this BASIC)",
            ));
        }
        let mut bc = Bytecode::default();
        for _ in 0..r.u32()? {
            bc.strings.push(r.string()?);
        }
        for _ in 0..r.u32()? {
            bc.names.push(r.string()?);
        }
        for _ in 0..r.u32()? {
            match r.u8()? {
                0 => bc.data.push(Value::Num(r.f64()?)),
                _ => bc.data.push(Value::Str(r.string()?)),
            }
        }
        for _ in 0..r.u32()? {
            let line = r.u32()?;
            let pc = r.u32()?;
            bc.line_pc.push((line, pc));
        }
        for _ in 0..r.u32()? {
            bc.code.push(decode_instr(&mut r)?);
        }
        for _ in 0..r.u32()? {
            let name = r.u32()?;
            let entry = r.u32()?;
            let mut params = Vec::new();
            for _ in 0..r.u32()? {
                params.push(r.u32()?);
            }
            bc.funcs.push(UserFunc { name, params, entry });
        }
        Ok(bc)
    }
}

struct Reader<'a> {
    b: &'a [u8],
    pos: usize,
}
impl Reader<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8], String> {
        if self.pos + n > self.b.len() {
            return Err(String::from("compiled program is truncated"));
        }
        let s = &self.b[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn f64(&mut self) -> Result<f64, String> {
        Ok(f64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn string(&mut self) -> Result<String, String> {
        let n = self.u32()? as usize;
        Ok(String::from_utf8_lossy(self.take(n)?).into_owned())
    }
}

fn encode_instr(out: &mut Vec<u8>, i: &Instr) {
    let u32v = |out: &mut Vec<u8>, v: u32| out.extend_from_slice(&v.to_le_bytes());
    match i {
        Instr::Line(n) => { out.push(0); u32v(out, *n); }
        Instr::PushNum(n) => { out.push(1); out.extend_from_slice(&n.to_le_bytes()); }
        Instr::PushStr(n) => { out.push(2); u32v(out, *n); }
        Instr::Load(n) => { out.push(3); u32v(out, *n); }
        Instr::Store(n) => { out.push(4); u32v(out, *n); }
        Instr::LoadArr(n, d) => { out.push(5); u32v(out, *n); out.push(*d); }
        Instr::StoreArr(n, d) => { out.push(6); u32v(out, *n); out.push(*d); }
        Instr::Dim(n, d) => { out.push(7); u32v(out, *n); out.push(*d); }
        Instr::Bin(op) => { out.push(8); out.push(*op); }
        Instr::Un(op) => { out.push(9); out.push(*op); }
        Instr::Jump(t) => { out.push(10); u32v(out, *t); }
        Instr::JumpIfFalse(t) => { out.push(11); u32v(out, *t); }
        Instr::GotoLine => out.push(12),
        Instr::GosubLine => out.push(13),
        Instr::Return => out.push(14),
        Instr::PrintItem(s) => { out.push(15); out.push(*s); }
        Instr::PrintChan(s) => { out.push(16); out.push(*s); }
        Instr::PrintNewline => out.push(17),
        Instr::PrintChanBegin(r) => { out.push(35); out.push(*r as u8); }
        Instr::PrintChanEnd(s) => { out.push(36); out.push(*s); }
        Instr::InputList(p, vars) => {
            out.push(37); u32v(out, *p); u32v(out, vars.len() as u32);
            for (v, d) in vars { u32v(out, *v); out.push(*d); }
        }
        Instr::InputChanBegin(f) => { out.push(38); out.push(*f); }
        Instr::InputChan(v) => { out.push(20); u32v(out, *v); }
        Instr::InputChanEnd => out.push(39),
        Instr::ReadChanBegin(r) => { out.push(40); out.push(*r as u8); }
        Instr::ReadChan(v) => { out.push(41); u32v(out, *v); }
        Instr::ReadChanArr(v, d) => { out.push(42); u32v(out, *v); out.push(*d); }
        Instr::ReadChanEnd => out.push(43),
        Instr::FileDecl(n, r) => { out.push(44); u32v(out, *n); out.push(*r as u8); }
        Instr::IfEnd(t) => { out.push(45); u32v(out, *t); }
        Instr::OnGoto(ts) => {
            out.push(46); u32v(out, ts.len() as u32);
            for t in ts { u32v(out, *t); }
        }
        Instr::OnGosub(ts) => {
            out.push(47); u32v(out, ts.len() as u32);
            for t in ts { u32v(out, *t); }
        }
        Instr::CallUser(n, a) => { out.push(48); u32v(out, *n); out.push(*a); }
        Instr::FuncReturn => out.push(49),
        Instr::Out => out.push(50),
        Instr::ForInit(v) => { out.push(21); u32v(out, *v); }
        Instr::ForNext(v, t) => { out.push(22); u32v(out, *v); u32v(out, *t); }
        Instr::Func(id, argc) => { out.push(23); out.push(*id); out.push(*argc); }
        Instr::Open(m) => { out.push(24); out.push(*m); }
        Instr::Close => out.push(25),
        Instr::Read(v) => { out.push(26); u32v(out, *v); }
        Instr::ReadArr(v, d) => { out.push(27); u32v(out, *v); out.push(*d); }
        Instr::Restore => out.push(28),
        Instr::Color(bg) => { out.push(29); out.push(*bg as u8); }
        Instr::Font => out.push(30),
        Instr::Cls => out.push(31),
        Instr::Randomize(s) => { out.push(32); out.push(*s as u8); }
        Instr::End => out.push(33),
        Instr::Pop => out.push(34),
        Instr::CloseAll => out.push(51),
        Instr::FileOpen(f) => { out.push(52); out.push(*f); }
        Instr::DeleteChan => out.push(53),
        Instr::DeleteName => out.push(54),
    }
}

fn decode_instr(r: &mut Reader) -> Result<Instr, String> {
    Ok(match r.u8()? {
        0 => Instr::Line(r.u32()?),
        1 => Instr::PushNum(r.f64()?),
        2 => Instr::PushStr(r.u32()?),
        3 => Instr::Load(r.u32()?),
        4 => Instr::Store(r.u32()?),
        5 => Instr::LoadArr(r.u32()?, r.u8()?),
        6 => Instr::StoreArr(r.u32()?, r.u8()?),
        7 => Instr::Dim(r.u32()?, r.u8()?),
        8 => Instr::Bin(r.u8()?),
        9 => Instr::Un(r.u8()?),
        10 => Instr::Jump(r.u32()?),
        11 => Instr::JumpIfFalse(r.u32()?),
        12 => Instr::GotoLine,
        13 => Instr::GosubLine,
        14 => Instr::Return,
        15 => Instr::PrintItem(r.u8()?),
        16 => Instr::PrintChan(r.u8()?),
        17 => Instr::PrintNewline,
        35 => Instr::PrintChanBegin(r.u8()? != 0),
        36 => Instr::PrintChanEnd(r.u8()?),
        37 => {
            let prompt = r.u32()?;
            let mut vars = Vec::new();
            for _ in 0..r.u32()? {
                vars.push((r.u32()?, r.u8()?));
            }
            Instr::InputList(prompt, vars)
        }
        38 => Instr::InputChanBegin(r.u8()?),
        20 => Instr::InputChan(r.u32()?),
        39 => Instr::InputChanEnd,
        40 => Instr::ReadChanBegin(r.u8()? != 0),
        41 => Instr::ReadChan(r.u32()?),
        42 => Instr::ReadChanArr(r.u32()?, r.u8()?),
        43 => Instr::ReadChanEnd,
        44 => Instr::FileDecl(r.u32()?, r.u8()? != 0),
        45 => Instr::IfEnd(r.u32()?),
        46 => {
            let mut ts = Vec::new();
            for _ in 0..r.u32()? { ts.push(r.u32()?); }
            Instr::OnGoto(ts)
        }
        47 => {
            let mut ts = Vec::new();
            for _ in 0..r.u32()? { ts.push(r.u32()?); }
            Instr::OnGosub(ts)
        }
        48 => Instr::CallUser(r.u32()?, r.u8()?),
        49 => Instr::FuncReturn,
        50 => Instr::Out,
        21 => Instr::ForInit(r.u32()?),
        22 => Instr::ForNext(r.u32()?, r.u32()?),
        23 => Instr::Func(r.u8()?, r.u8()?),
        24 => Instr::Open(r.u8()?),
        25 => Instr::Close,
        26 => Instr::Read(r.u32()?),
        27 => Instr::ReadArr(r.u32()?, r.u8()?),
        28 => Instr::Restore,
        29 => Instr::Color(r.u8()? != 0),
        30 => Instr::Font,
        31 => Instr::Cls,
        32 => Instr::Randomize(r.u8()? != 0),
        33 => Instr::End,
        34 => Instr::Pop,
        51 => Instr::CloseAll,
        52 => Instr::FileOpen(r.u8()?),
        53 => Instr::DeleteChan,
        54 => Instr::DeleteName,
        _ => return Err(String::from("bad instruction in compiled program")),
    })
}

// ---------------------------------------------------------------------
// VM
// ---------------------------------------------------------------------

/// An open file channel. Whole files are buffered in memory
/// (CPM64 files are small); `pos` is the sequential cursor.
/// Blocked files (FILE name$(reclen)) are fixed-length records,
/// each padded with blanks and ended by CR LF, addressable by
/// record number for random access.
struct Chan {
    name: String,
    data: Vec<u8>,
    pos: usize,
    record_len: Option<usize>,
    readable: bool,
    writable: bool,
    dirty: bool,
}

impl Chan {
    fn write_at(&mut self, at: usize, bytes: &[u8]) {
        if at > self.data.len() {
            self.data.resize(at, b' ');
        }
        let end = at + bytes.len();
        if end > self.data.len() {
            self.data.resize(end, 0);
        }
        self.data[at..end].copy_from_slice(bytes);
        self.pos = end;
        self.dirty = true;
    }
    fn record_offset(&self, record: i64) -> Result<usize, String> {
        let reclen = self
            .record_len
            .ok_or("random access needs a record length: FILE name$(length)")?;
        if record < 1 {
            return Err(format!("record number {record} is not valid (1 or more)"));
        }
        Ok((record as usize - 1) * (reclen + 2))
    }
}

/// A PRINT # statement being assembled.
struct PrintBuf {
    chan: i64,
    record: Option<i64>,
    text: String,
}

/// A READ # / INPUT # statement in progress.
struct ReadCtx {
    chan: i64,
    record: Option<i64>,
    record_end: Option<usize>,
    fieldwise: bool, // INPUT # list: comma-separated fields
}

struct ForFrame {
    var: u32,
}

struct CallFrame {
    return_pc: usize,
    name: u32,
    saved: Vec<(u32, Value)>,
}

fn default_value(name: &str) -> Value {
    if name.ends_with('$') {
        Value::Str(String::new())
    } else {
        Value::Num(0.0)
    }
}

fn coerce(name: &str, v: Value) -> Result<Value, String> {
    if name.ends_with('$') {
        Ok(Value::Str(v.string()))
    } else if name.ends_with('%') {
        Ok(Value::Num(ftrunc(v.num()?)))
    } else {
        Ok(Value::Num(v.num()?))
    }
}

pub fn run_bytecode(host: &mut dyn Host, bc: &Bytecode) -> Result<(), String> {
    let mut vars: Vec<Value> = bc.names.iter().map(|n| default_value(n)).collect();
    let mut arrays: Vec<Option<(Vec<usize>, Vec<Value>)>> =
        (0..bc.names.len()).map(|_| None).collect();
    let mut stack: Vec<Value> = Vec::new();
    let mut gosub: Vec<usize> = Vec::new();
    let mut fors: Vec<ForFrame> = Vec::new();
    let mut chans: BTreeMap<i64, Chan> = BTreeMap::new();
    // Last file name on each channel, kept after CLOSE so
    // DELETE 1 still knows which file channel 1 was.
    let mut chan_names: BTreeMap<i64, String> = BTreeMap::new();
    let mut data_pos = 0usize;
    let mut rng: u64 = 0x2545F4914F6CDD1D;
    let mut pc = 0usize;
    let mut line = 0u32;
    let mut column = 0usize; // console print position, chars on line
    let mut eof_handlers: BTreeMap<i64, u32> = BTreeMap::new();
    let mut print_buf: Option<PrintBuf> = None;
    let mut read_ctx: Option<ReadCtx> = None;
    let mut calls: Vec<CallFrame> = Vec::new();

    macro_rules! err {
        ($msg:expr) => {
            return Err(format!("line {line}: {}", $msg))
        };
    }
    macro_rules! pop {
        () => {
            match stack.pop() {
                Some(v) => v,
                None => err!("internal stack error"),
            }
        };
    }
    macro_rules! pop_num {
        () => {
            match pop!().num() {
                Ok(n) => n,
                Err(e) => err!(e),
            }
        };
    }

    let flush_chan = |host: &mut dyn Host, chans: &mut BTreeMap<i64, Chan>, id: i64| -> bool {
        if let Some(ch) = chans.remove(&id) {
            if ch.writable && ch.dirty {
                return host.write_file(&ch.name, &ch.data);
            }
        }
        true
    };

    loop {
        let instr = match bc.code.get(pc) {
            Some(i) => i.clone(),
            None => break,
        };
        pc += 1;
        match instr {
            Instr::Line(n) => line = n,
            Instr::PushNum(n) => stack.push(Value::Num(n)),
            Instr::PushStr(i) => {
                stack.push(Value::Str(bc.strings[i as usize].clone()))
            }
            Instr::Load(i) => stack.push(vars[i as usize].clone()),
            Instr::Store(i) => {
                let v = pop!();
                match coerce(&bc.names[i as usize], v) {
                    Ok(v) => vars[i as usize] = v,
                    Err(e) => err!(e),
                }
            }
            Instr::Dim(i, ndims) => {
                let mut dims = Vec::new();
                for _ in 0..ndims {
                    dims.push(fround(pop_num!()) as i64);
                }
                dims.reverse();
                let mut total = 1usize;
                let mut sizes = Vec::new();
                for d in dims {
                    if d < 0 {
                        err!("DIM size cannot be negative");
                    }
                    // Classic BASIC: DIM A(10) is 0..10.
                    sizes.push(d as usize + 1);
                    total = total.saturating_mul(d as usize + 1);
                }
                if total > 65536 {
                    err!("array too large");
                }
                let init = default_value(&bc.names[i as usize]);
                arrays[i as usize] = Some((sizes, alloc::vec![init; total]));
            }
            Instr::LoadArr(i, ndims) => {
                let mut idx = Vec::new();
                for _ in 0..ndims {
                    idx.push(pop_num!() as i64);
                }
                idx.reverse();
                match array_offset(&arrays, i, &idx) {
                    Ok(off) => {
                        let v = arrays[i as usize].as_ref().unwrap().1[off].clone();
                        stack.push(v);
                    }
                    Err(e) => err!(e),
                }
            }
            Instr::StoreArr(i, ndims) => {
                let v = pop!();
                let mut idx = Vec::new();
                for _ in 0..ndims {
                    idx.push(pop_num!() as i64);
                }
                idx.reverse();
                match array_offset(&arrays, i, &idx) {
                    Ok(off) => match coerce(&bc.names[i as usize], v) {
                        Ok(v) => arrays[i as usize].as_mut().unwrap().1[off] = v,
                        Err(e) => err!(e),
                    },
                    Err(e) => err!(e),
                }
            }
            Instr::Bin(op) => {
                let r = pop!();
                let l = pop!();
                match eval_bin(op, l, r) {
                    Ok(v) => stack.push(v),
                    Err(e) => err!(e),
                }
            }
            Instr::Un(op) => {
                let v = pop!();
                let n = match v.num() {
                    Ok(n) => n,
                    Err(e) => err!(e),
                };
                stack.push(Value::Num(if op == 1 {
                    // NOT is bitwise, classic style: NOT -1 is 0.
                    (!(n as i32)) as f64
                } else {
                    -n
                }));
            }
            Instr::Jump(t) => pc = t as usize,
            Instr::JumpIfFalse(t) => {
                let v = pop!();
                match v.truthy() {
                    Ok(false) => pc = t as usize,
                    Ok(true) => {}
                    Err(e) => err!(e),
                }
            }
            Instr::GotoLine => {
                let target = pop_num!() as u32;
                match bc.line_pc.iter().find(|(n, _)| *n == target) {
                    Some((_, p)) => pc = *p as usize,
                    None => err!(format!("no such line {target}")),
                }
            }
            Instr::GosubLine => {
                let target = pop_num!() as u32;
                match bc.line_pc.iter().find(|(n, _)| *n == target) {
                    Some((_, p)) => {
                        gosub.push(pc);
                        pc = *p as usize;
                    }
                    None => err!(format!("no such line {target}")),
                }
            }
            Instr::Return => match gosub.pop() {
                Some(p) => pc = p,
                None => err!("RETURN without GOSUB"),
            },
            Instr::PrintItem(sep) => {
                let v = pop!();
                let text = v.string();
                // Classic print buffer: 72 columns, comma moves to
                // the next 14-column zone (14, 28, 42, 56).
                print_wrapped(host, &text, &mut column);
                match sep {
                    0 => {}
                    1 => {
                        if column >= 56 {
                            host.print("\r\n");
                            column = 0;
                        } else {
                            let next_zone = (column / 14 + 1) * 14;
                            let pad = next_zone - column;
                            for _ in 0..pad {
                                host.print(" ");
                            }
                            column = next_zone;
                        }
                    }
                    _ => {
                        host.print("\r\n");
                        column = 0;
                    }
                }
            }
            Instr::PrintChanBegin(has_record) => {
                let record = if has_record { Some(pop_num!() as i64) } else { None };
                let id = pop_num!() as i64;
                match chans.get(&id) {
                    Some(ch) if ch.writable => {}
                    Some(_) => err!(format!("channel {id} is open for input")),
                    None => err!(format!("channel {id} is not open")),
                }
                print_buf = Some(PrintBuf { chan: id, record, text: String::new() });
            }
            Instr::PrintChan(sep) => {
                let v = pop!();
                match &mut print_buf {
                    Some(buf) => {
                        buf.text.push_str(&v.string());
                        if sep == 1 {
                            // Comma in a file PRINT separates fields.
                            buf.text.push(',');
                        }
                    }
                    None => err!("internal print error"),
                }
            }
            Instr::PrintChanEnd(last_sep) => {
                let buf = match print_buf.take() {
                    Some(b) => b,
                    None => err!("internal print error"),
                };
                let ch = match chans.get_mut(&buf.chan) {
                    Some(ch) => ch,
                    None => err!(format!("channel {} is not open", buf.chan)),
                };
                if let Some(record) = buf.record {
                    // Random access: one fixed-length record.
                    let reclen = match ch.record_len {
                        Some(r) => r,
                        None => err!(
                            "random access needs a record length: FILE name$(length)"
                        ),
                    };
                    if buf.text.len() > reclen {
                        err!(format!(
                            "record too long: {} characters for a {reclen}-character record",
                            buf.text.len()
                        ));
                    }
                    let at = match ch.record_offset(record) {
                        Ok(at) => at,
                        Err(e) => err!(e),
                    };
                    let mut rec = buf.text.clone();
                    while rec.len() < reclen {
                        rec.push(' ');
                    }
                    rec.push_str("\r\n");
                    ch.write_at(at, rec.as_bytes());
                } else if let Some(reclen) = ch.record_len {
                    // Sequential blocked: pad to a full record.
                    if buf.text.len() > reclen {
                        err!(format!(
                            "record too long: {} characters for a {reclen}-character record",
                            buf.text.len()
                        ));
                    }
                    let mut rec = buf.text.clone();
                    while rec.len() < reclen {
                        rec.push(' ');
                    }
                    rec.push_str("\r\n");
                    let at = ch.pos;
                    ch.write_at(at, rec.as_bytes());
                } else {
                    let mut text = buf.text.clone();
                    if last_sep == 2 {
                        text.push_str("\r\n");
                    }
                    let at = ch.pos;
                    ch.write_at(at, text.as_bytes());
                }
            }
            Instr::PrintNewline => {
                host.print("\r\n");
                column = 0;
            }
            Instr::InputList(prompt, list) => {
                // Indices for array variables are on the stack in
                // order; take them off first.
                let total_idx: usize = list.iter().map(|(_, d)| *d as usize).sum();
                let mut idx_stack: Vec<i64> = Vec::new();
                for _ in 0..total_idx {
                    idx_stack.push(pop_num!() as i64);
                }
                idx_stack.reverse();
                if prompt != u32::MAX {
                    // Trailing blanks in the prompt are ignored;
                    // one blank is always supplied.
                    host.print(bc.strings[prompt as usize].trim_end());
                    host.print(" ");
                } else {
                    host.print("? ");
                }
                // Classic INPUT: one line, fields separated by
                // commas or blanks, strings may be quoted. The
                // whole line is re-entered if the count is wrong.
                // A single string variable takes the whole line.
                let single_string = list.len() == 1
                    && bc.names[list[0].0 as usize].ends_with('$');
                let fields: Vec<String> = loop {
                    let text = host.read_line();
                    column = 0;
                    if text.contains('\u{1a}') {
                        // ^Z at an input request ends the program.
                        pc = bc.code.len();
                        break Vec::new();
                    }
                    if single_string {
                        break alloc::vec![text];
                    }
                    let fields = split_fields(&text);
                    if fields.len() == list.len() {
                        break fields;
                    }
                    host.print(&format!(
                        "Please enter {} value(s), separated by commas. ? ",
                        list.len()
                    ));
                };
                if pc >= bc.code.len() && fields.is_empty() && !list.is_empty() {
                    // ^Z termination: flush and finish via End path.
                    break;
                }
                let mut idx_at = 0usize;
                for (k, (var, ndims)) in list.iter().enumerate() {
                    let name = bc.names[*var as usize].clone();
                    let text = &fields[k];
                    let v = if name.ends_with('$') {
                        Value::Str(text.clone())
                    } else {
                        match parse_number(text) {
                            Some(n) => Value::Num(n),
                            None => err!(format!("expected a number, got \"{text}\"")),
                        }
                    };
                    if *ndims == 0 {
                        match coerce(&name, v) {
                            Ok(v) => vars[*var as usize] = v,
                            Err(e) => err!(e),
                        }
                    } else {
                        let idx: Vec<i64> =
                            idx_stack[idx_at..idx_at + *ndims as usize].to_vec();
                        idx_at += *ndims as usize;
                        match array_offset(&arrays, *var, &idx) {
                            Ok(off) => match coerce(&name, v) {
                                Ok(v) => arrays[*var as usize].as_mut().unwrap().1[off] = v,
                                Err(e) => err!(e),
                            },
                            Err(e) => err!(e),
                        }
                    }
                }
            }
            Instr::InputChanBegin(flags) => {
                let record = if flags & 1 != 0 { Some(pop_num!() as i64) } else { None };
                let id = pop_num!() as i64;
                let record_end = match chans.get_mut(&id) {
                    Some(ch) if ch.readable => match record {
                        Some(rec) => match ch.record_offset(rec) {
                            Ok(at) => {
                                ch.pos = at;
                                Some(at + ch.record_len.unwrap_or(0))
                            }
                            Err(e) => err!(e),
                        },
                        None => None,
                    },
                    Some(_) => err!(format!("channel {id} is open for output")),
                    None => err!(format!("channel {id} is not open")),
                };
                read_ctx = Some(ReadCtx { chan: id, record, record_end, fieldwise: flags & 2 != 0 });
            }
            Instr::InputChan(var) => {
                let ctx = match &read_ctx {
                    Some(c) => (c.chan, c.record_end, c.fieldwise),
                    None => err!("internal input error"),
                };
                let name = bc.names[var as usize].clone();
                let text = {
                    let ch = chans.get_mut(&ctx.0).unwrap();
                    let got = if ctx.2 {
                        read_input_field(ch, ctx.1)
                    } else {
                        read_line_from(ch, ctx.1)
                    };
                    match got {
                        Some(t) => t,
                        None => {
                            if let Some(target) = eof_handlers.get(&ctx.0).cloned() {
                                match bc.line_pc.iter().find(|(n, _)| *n == target) {
                                    Some((_, p)) => {
                                        pc = *p as usize;
                                        stack.clear();
                                        read_ctx = None;
                                        continue;
                                    }
                                    None => err!(format!("no such line {target}")),
                                }
                            }
                            err!(format!("end of file on channel {}", ctx.0));
                        }
                    }
                };
                let v = if name.ends_with('$') {
                    Value::Str(text)
                } else if ctx.2 {
                    match field_value(&name, &text) {
                        Ok(v) => v,
                        Err(e) => err!(e),
                    }
                } else {
                    Value::Num(parse_number(&text).unwrap_or(0.0))
                };
                match coerce(&name, v) {
                    Ok(v) => vars[var as usize] = v,
                    Err(e) => err!(e),
                }
            }
            Instr::InputChanEnd => {
                if let Some(ctx) = read_ctx.take() {
                    advance_past_record(&mut chans, &ctx);
                }
            }
            Instr::ReadChanBegin(has_record) => {
                let record = if has_record { Some(pop_num!() as i64) } else { None };
                let id = pop_num!() as i64;
                let record_end = match chans.get_mut(&id) {
                    Some(ch) if ch.readable => match record {
                        Some(rec) => match ch.record_offset(rec) {
                            Ok(at) => {
                                ch.pos = at;
                                Some(at + ch.record_len.unwrap_or(0))
                            }
                            Err(e) => err!(e),
                        },
                        None => ch
                            .record_len
                            .map(|reclen| (ch.pos / (reclen + 2) + 1) * (reclen + 2) - 2),
                    },
                    Some(_) => err!(format!("channel {id} is open for output")),
                    None => err!(format!("channel {id} is not open")),
                };
                read_ctx = Some(ReadCtx { chan: id, record, record_end, fieldwise: false });
            }
            Instr::ReadChan(var) => {
                let name = bc.names[var as usize].clone();
                match read_field(&mut chans, &read_ctx, &eof_handlers, bc) {
                    ReadOutcome::Value(text) => {
                        let v = field_value(&name, &text);
                        match v.and_then(|v| coerce(&name, v)) {
                            Ok(v) => vars[var as usize] = v,
                            Err(e) => err!(e),
                        }
                    }
                    ReadOutcome::Jump(p) => {
                        pc = p;
                        stack.clear();
                        read_ctx = None;
                        continue;
                    }
                    ReadOutcome::Error(e) => err!(e),
                }
            }
            Instr::ReadChanArr(var, ndims) => {
                let mut idx = Vec::new();
                for _ in 0..ndims {
                    idx.push(pop_num!() as i64);
                }
                idx.reverse();
                let name = bc.names[var as usize].clone();
                match read_field(&mut chans, &read_ctx, &eof_handlers, bc) {
                    ReadOutcome::Value(text) => {
                        let v = field_value(&name, &text);
                        match array_offset(&arrays, var, &idx) {
                            Ok(off) => match v.and_then(|v| coerce(&name, v)) {
                                Ok(v) => arrays[var as usize].as_mut().unwrap().1[off] = v,
                                Err(e) => err!(e),
                            },
                            Err(e) => err!(e),
                        }
                    }
                    ReadOutcome::Jump(p) => {
                        pc = p;
                        stack.clear();
                        read_ctx = None;
                        continue;
                    }
                    ReadOutcome::Error(e) => err!(e),
                }
            }
            Instr::ReadChanEnd => {
                if let Some(ctx) = read_ctx.take() {
                    advance_past_record(&mut chans, &ctx);
                }
            }
            Instr::ForInit(var) => {
                let start = pop_num!();
                vars[var as usize] = Value::Num(start);
                fors.push(ForFrame { var });
            }
            Instr::ForNext(var, target) => {
                // TO and STEP were re-evaluated just before NEXT.
                let step = pop_num!();
                let end = pop_num!();
                let pos = fors.iter().rposition(|f| f.var == var);
                match pos {
                    Some(p) => {
                        let cur = vars[var as usize].num().unwrap_or(0.0) + step;
                        vars[var as usize] = Value::Num(cur);
                        let done = if step > 0.0 {
                            cur > end
                        } else if step < 0.0 {
                            cur < end
                        } else {
                            false // STEP 0 loops until EXITed by GOTO/STOP
                        };
                        if done {
                            fors.remove(p);
                        } else {
                            pc = target as usize;
                        }
                    }
                    None => err!("NEXT without FOR"),
                }
            }
            Instr::Func(id, argc) => {
                let mut args = Vec::new();
                for _ in 0..argc {
                    args.push(pop!());
                }
                args.reverse();
                let fre = free_estimate(bc, &vars, &arrays, &chans);
                match eval_func(id, &args, host, &chans, &mut rng, &mut column, fre, print_buf.is_some()) {
                    Ok(v) => stack.push(v),
                    Err(e) => err!(e),
                }
            }
            Instr::CallUser(name, argc) => {
                let mut args = Vec::new();
                for _ in 0..argc {
                    args.push(pop!());
                }
                args.reverse();
                let func = match bc.funcs.iter().find(|f| f.name == name) {
                    Some(f) => f.clone(),
                    None => err!(format!(
                        "function {} is not defined",
                        bc.names[name as usize]
                    )),
                };
                if args.len() != func.params.len() {
                    err!(format!(
                        "{} takes {} argument(s), got {}",
                        bc.names[name as usize],
                        func.params.len(),
                        args.len()
                    ));
                }
                if calls.len() >= 100 {
                    err!(format!(
                        "{} calls itself too deeply",
                        bc.names[name as usize]
                    ));
                }
                let mut saved = Vec::new();
                for (param, arg) in func.params.iter().zip(args.into_iter()) {
                    saved.push((*param, vars[*param as usize].clone()));
                    match coerce(&bc.names[*param as usize], arg) {
                        Ok(v) => vars[*param as usize] = v,
                        Err(e) => err!(e),
                    }
                }
                calls.push(CallFrame { return_pc: pc, name, saved });
                pc = func.entry as usize;
            }
            Instr::FuncReturn => {
                let result = pop!();
                match calls.pop() {
                    Some(frame) => {
                        for (param, old) in frame.saved {
                            vars[param as usize] = old;
                        }
                        match coerce(&bc.names[frame.name as usize], result) {
                            Ok(v) => stack.push(v),
                            Err(e) => err!(e),
                        }
                        pc = frame.return_pc;
                    }
                    None => err!("internal function return error"),
                }
            }
            Instr::OnGoto(targets) => {
                let n = fround(pop_num!()) as i64;
                if n < 1 || n as usize > targets.len() {
                    err!(format!(
                        "ON index {n} out of range (1 to {})",
                        targets.len()
                    ));
                }
                let target = targets[n as usize - 1];
                match bc.line_pc.iter().find(|(ln, _)| *ln == target) {
                    Some((_, p)) => pc = *p as usize,
                    None => err!(format!("no such line {target}")),
                }
            }
            Instr::OnGosub(targets) => {
                let n = fround(pop_num!()) as i64;
                if n < 1 || n as usize > targets.len() {
                    err!(format!(
                        "ON index {n} out of range (1 to {})",
                        targets.len()
                    ));
                }
                let target = targets[n as usize - 1];
                match bc.line_pc.iter().find(|(ln, _)| *ln == target) {
                    Some((_, p)) => {
                        gosub.push(pc);
                        pc = *p as usize;
                    }
                    None => err!(format!("no such line {target}")),
                }
            }
            Instr::IfEnd(target) => {
                let id = pop_num!() as i64;
                if !bc.line_pc.iter().any(|(ln, _)| *ln == target) {
                    err!(format!("no such line {target}"));
                }
                eof_handlers.insert(id, target);
            }
            Instr::FileDecl(name, has_reclen) => {
                let reclen = if has_reclen {
                    let r = fround(pop_num!()) as i64;
                    if r < 1 {
                        err!("FILE record length must be 1 or more");
                    }
                    Some(r as usize)
                } else {
                    None
                };
                // Filename is the string variable's value. If the
                // name has no $ and is empty, try the $ form
                // (old listings occasionally omit it).
                let mut filename = vars[name as usize].string();
                if filename.is_empty() || filename == "0" {
                    let alt = format!("{}$", bc.names[name as usize]);
                    if let Some(i) = bc.names.iter().position(|n| *n == alt) {
                        let v = vars[i].string();
                        if !v.is_empty() {
                            filename = v;
                        }
                    }
                }
                if filename.is_empty() || filename == "0" {
                    err!(format!(
                        "FILE {} has no file name (set it first, e.g. with INPUT)",
                        bc.names[name as usize]
                    ));
                }
                if chans.len() >= 6 {
                    err!("too many files open (6 at a time)");
                }
                let mut id = 1i64;
                while chans.contains_key(&id) {
                    id += 1;
                }
                let data = host.read_file(&filename).unwrap_or_default();
                let data: Vec<u8> = data
                    .into_iter()
                    .take_while(|b| *b != 0x1a)
                    .collect();
                chan_names.insert(id, filename.clone());
                chans.insert(
                    id,
                    Chan {
                        name: filename,
                        data,
                        pos: 0,
                        record_len: reclen,
                        readable: true,
                        writable: true,
                        dirty: false,
                    },
                );
                // Convenience: FILE F$ also sets F to the number.
                if let Some(base) = bc.names[name as usize].strip_suffix('$') {
                    if let Some(i) = bc.names.iter().position(|n| n == base) {
                        vars[i] = Value::Num(id as f64);
                    }
                }
            }
            Instr::Out => {
                let _data = pop_num!();
                let _port = pop_num!();
                err!("OUT port access is not part of CPM64 BASIC; use BDOS(fn, arg) or DEVICE");
            }
            Instr::FileOpen(flags) => {
                let reclen = if flags & 2 != 0 {
                    let r = fround(pop_num!()) as i64;
                    if r < 1 {
                        err!("FILE record length must be 1 or more");
                    }
                    Some(r as usize)
                } else {
                    None
                };
                let chan_id = if flags & 1 != 0 {
                    let id = fround(pop_num!()) as i64;
                    if id < 1 {
                        err!(format!("channel {id} is not valid (1 or more)"));
                    }
                    Some(id)
                } else {
                    None
                };
                let filename = pop!().string();
                if filename.trim().is_empty() || filename == "0" {
                    err!("FILE has no file name, e.g. FILE \"TEST.DAT\"(1)");
                }
                let id = match chan_id {
                    Some(id) => id,
                    None => {
                        let mut id = 1i64;
                        while chans.contains_key(&id) {
                            id += 1;
                        }
                        id
                    }
                };
                if !chans.contains_key(&id) && chans.len() >= 6 {
                    err!("too many files open (6 at a time)");
                }
                // Reopening a channel writes the old file out first.
                if chans.contains_key(&id) && !flush_chan(host, &mut chans, id) {
                    err!(format!("cannot write channel {id}"));
                }
                let data = host.read_file(&filename).unwrap_or_default();
                let data: Vec<u8> =
                    data.into_iter().take_while(|b| *b != 0x1a).collect();
                chan_names.insert(id, filename.clone());
                chans.insert(
                    id,
                    Chan {
                        name: filename,
                        data,
                        pos: 0,
                        record_len: reclen,
                        readable: true,
                        writable: true,
                        dirty: false,
                    },
                );
            }
            Instr::Open(mode) => {
                let id = fround(pop_num!()) as i64;
                let name = pop!().string();
                if id < 1 {
                    err!(format!("channel {id} is not valid (1 or more)"));
                }
                if name.trim().is_empty() {
                    err!("OPEN/CREATE has no file name");
                }
                if chans.contains_key(&id) {
                    // CREATE and OPEN ... AS replace the channel
                    // (FILE "TEST.DAT"(1) then CREATE ... AS 1 is
                    // the classic sequence); the FOR forms keep
                    // the old already-open error.
                    if mode >= 3 {
                        let same = chans.get(&id).map(|c| c.name == name).unwrap_or(false);
                        if mode == 3 && same {
                            chans.remove(&id); // truncate: discard buffer
                        } else if !flush_chan(host, &mut chans, id) {
                            err!(format!("cannot write channel {id}"));
                        }
                    } else {
                        err!(format!("channel {id} is already open"));
                    }
                }
                if chans.len() >= 6 {
                    err!("too many files open (6 at a time)");
                }
                let chan = match mode {
                    0 => match host.read_file(&name) {
                        Some(bytes) => {
                            let data: Vec<u8> =
                                bytes.into_iter().take_while(|b| *b != 0x1a).collect();
                            Chan {
                                name: name.clone(),
                                data,
                                pos: 0,
                                record_len: None,
                                readable: true,
                                writable: false,
                                dirty: false,
                            }
                        }
                        None => err!(format!("cannot open {name} for input")),
                    },
                    2 => {
                        let data = host
                            .read_file(&name)
                            .map(|b| {
                                b.into_iter().take_while(|x| *x != 0x1a).collect::<Vec<u8>>()
                            })
                            .unwrap_or_default();
                        let pos = data.len();
                        Chan {
                            name: name.clone(),
                            data,
                            pos,
                            record_len: None,
                            readable: false,
                            writable: true,
                            dirty: false,
                        }
                    }
                    4 => match host.read_file(&name) {
                        // OPEN name AS n: existing file, read/write.
                        Some(bytes) => {
                            let data: Vec<u8> =
                                bytes.into_iter().take_while(|b| *b != 0x1a).collect();
                            Chan {
                                name: name.clone(),
                                data,
                                pos: 0,
                                record_len: None,
                                readable: true,
                                writable: true,
                                dirty: false,
                            }
                        }
                        None => err!(format!(
                            "cannot open {name} (no such file; CREATE it first)"
                        )),
                    },
                    // 1 OUTPUT and 3 CREATE: create or truncate.
                    _ => Chan {
                        name: name.clone(),
                        data: Vec::new(),
                        pos: 0,
                        record_len: None,
                        readable: mode == 3,
                        writable: true,
                        dirty: true, // create/truncate even if empty
                    },
                };
                chan_names.insert(id, name);
                chans.insert(id, chan);
            }
            Instr::Close => {
                let id = pop_num!() as i64;
                if !chans.contains_key(&id) {
                    err!(format!("channel {id} is not open"));
                }
                if !flush_chan(host, &mut chans, id) {
                    err!(format!("cannot write channel {id}"));
                }
            }
            Instr::CloseAll => {
                let ids: Vec<i64> = chans.keys().cloned().collect();
                for id in ids {
                    if !flush_chan(host, &mut chans, id) {
                        err!(format!("cannot write channel {id}"));
                    }
                }
            }
            Instr::DeleteChan => {
                let id = fround(pop_num!()) as i64;
                // Still open: drop the buffer unwritten, then
                // delete the file itself. Closed: chan_names
                // remembers which file the channel was.
                let name = match chans.remove(&id) {
                    Some(ch) => ch.name,
                    None => match chan_names.get(&id) {
                        Some(n) => n.clone(),
                        None => err!(format!(
                            "DELETE {id}: channel {id} has no file (OPEN or CREATE it first, or DELETE \"name\")"
                        )),
                    },
                };
                chan_names.remove(&id);
                eof_handlers.remove(&id);
                if !host.delete_file(&name) {
                    err!(format!("cannot delete {name} (not found?)"));
                }
            }
            Instr::DeleteName => {
                let name = pop!().string();
                if name.trim().is_empty() {
                    err!("DELETE has no file name");
                }
                // An open channel on that file is dropped first
                // so its buffer cannot write the file back.
                let open_ids: Vec<i64> = chans
                    .iter()
                    .filter(|(_, c)| c.name == name)
                    .map(|(id, _)| *id)
                    .collect();
                for id in open_ids {
                    chans.remove(&id);
                    chan_names.remove(&id);
                    eof_handlers.remove(&id);
                }
                if !host.delete_file(&name) {
                    err!(format!("cannot delete {name} (not found?)"));
                }
            }
            Instr::Read(var) => {
                if data_pos >= bc.data.len() {
                    err!("out of DATA");
                }
                let v = bc.data[data_pos].clone();
                data_pos += 1;
                match coerce(&bc.names[var as usize], v) {
                    Ok(v) => vars[var as usize] = v,
                    Err(e) => err!(e),
                }
            }
            Instr::ReadArr(var, ndims) => {
                if data_pos >= bc.data.len() {
                    err!("out of DATA");
                }
                let v = bc.data[data_pos].clone();
                data_pos += 1;
                let mut idx = Vec::new();
                for _ in 0..ndims {
                    idx.push(pop_num!() as i64);
                }
                idx.reverse();
                match array_offset(&arrays, var, &idx) {
                    Ok(off) => match coerce(&bc.names[var as usize], v) {
                        Ok(v) => arrays[var as usize].as_mut().unwrap().1[off] = v,
                        Err(e) => err!(e),
                    },
                    Err(e) => err!(e),
                }
            }
            Instr::Restore => data_pos = 0,
            Instr::Color(has_bg) => {
                let bg = if has_bg { Some(pop!().string()) } else { None };
                let fg = pop!().string();
                if !host.color(&fg, bg.as_deref()) {
                    err!(format!("unknown colour {fg}"));
                }
            }
            Instr::Font => {
                let n = pop_num!() as i64;
                if !host.font(n) {
                    err!("font size must be 1 to 4");
                }
            }
            Instr::Cls => {
                host.cls();
                column = 0;
            }
            Instr::Randomize(has_seed) => {
                if has_seed {
                    rng = (pop_num!() as i64 as u64) | 1;
                } else {
                    rng ^= 0x9E3779B97F4A7C15;
                }
            }
            Instr::Pop => {
                let _ = pop!();
            }
            Instr::End => break,
        }
    }
    // Flush any output channels left open.
    let ids: Vec<i64> = chans.keys().cloned().collect();
    for id in ids {
        if !flush_chan(host, &mut chans, id) {
            return Err(format!("line {line}: cannot write channel {id}"));
        }
    }
    Ok(())
}

fn array_offset(
    arrays: &[Option<(Vec<usize>, Vec<Value>)>],
    var: u32,
    idx: &[i64],
) -> Result<usize, String> {
    let (sizes, _) = arrays[var as usize]
        .as_ref()
        .ok_or("array used before DIM")?;
    if idx.len() != sizes.len() {
        return Err(format!(
            "array takes {} index(es), got {}",
            sizes.len(),
            idx.len()
        ));
    }
    let mut off = 0usize;
    for (k, &i) in idx.iter().enumerate() {
        if i < 0 || i as usize >= sizes[k] {
            return Err(format!("array index {i} out of range"));
        }
        off = off * sizes[k] + i as usize;
    }
    Ok(off)
}

/// Print to the console honouring the classic 72-column print
/// buffer: long output wraps, column tracks the position.
fn print_wrapped(host: &mut dyn Host, text: &str, column: &mut usize) {
    let mut rest = text;
    loop {
        if rest.is_empty() {
            return;
        }
        if let Some(nl) = rest.find('\n') {
            let (head, tail) = rest.split_at(nl + 1);
            let head = head.trim_end_matches(['\r', '\n']);
            print_wrapped(host, head, column);
            host.print("\r\n");
            *column = 0;
            rest = tail;
            continue;
        }
        let room = 72usize.saturating_sub(*column);
        if room == 0 {
            host.print("\r\n");
            *column = 0;
            continue;
        }
        let take = rest.chars().take(room).map(|c| c.len_utf8()).sum::<usize>();
        host.print(&rest[..take]);
        *column += rest[..take].chars().count();
        rest = &rest[take..];
        if !rest.is_empty() {
            host.print("\r\n");
            *column = 0;
        }
    }
}

/// Split console INPUT fields: commas or blanks separate, quoted
/// strings keep their spaces.
fn split_fields(text: &str) -> Vec<String> {
    let b = text.as_bytes();
    let mut fields = Vec::new();
    let mut i = 0;
    while i < b.len() {
        while i < b.len() && matches!(b[i], b' ' | b'\t' | b',') {
            i += 1;
        }
        if i >= b.len() {
            break;
        }
        if b[i] == b'"' {
            i += 1;
            let mut f = String::new();
            while i < b.len() && b[i] != b'"' {
                f.push(b[i] as char);
                i += 1;
            }
            i += 1; // closing quote
            fields.push(f);
        } else {
            let start = i;
            while i < b.len() && !matches!(b[i], b' ' | b'\t' | b',') {
                i += 1;
            }
            fields.push(String::from(&text[start..i]));
        }
    }
    fields
}

/// Read one line from a channel (INPUT #), bounded by a record
/// end when random access is in use. None at end of file.
fn read_line_from(ch: &mut Chan, record_end: Option<usize>) -> Option<String> {
    let limit = record_end.unwrap_or(ch.data.len()).min(ch.data.len());
    if ch.pos >= limit {
        return None;
    }
    let start = ch.pos;
    let mut end = start;
    while end < limit && ch.data[end] != b'\n' {
        end += 1;
    }
    let mut text = String::from_utf8_lossy(&ch.data[start..end]).into_owned();
    while text.ends_with('\r') || text.ends_with(' ') && record_end.is_some() {
        text.pop();
    }
    ch.pos = if end < limit { end + 1 } else { end };
    Some(text)
}

/// Read one comma-separated field from a channel (INPUT # with
/// a variable list): spaces inside an unquoted string are kept
/// ("RECORD NUMBER,1" reads as RECORD NUMBER and 1), strings may
/// be quoted, line ends separate fields too. None at end of file.
fn read_input_field(ch: &mut Chan, record_end: Option<usize>) -> Option<String> {
    let limit = record_end.unwrap_or(ch.data.len()).min(ch.data.len());
    while ch.pos < limit && matches!(ch.data[ch.pos], b' ' | b'\t' | b'\r' | b'\n') {
        ch.pos += 1;
    }
    if ch.pos >= limit {
        return None;
    }
    let text = if ch.data[ch.pos] == b'"' {
        ch.pos += 1;
        let start = ch.pos;
        while ch.pos < limit && ch.data[ch.pos] != b'"' {
            ch.pos += 1;
        }
        let t = String::from_utf8_lossy(&ch.data[start..ch.pos]).into_owned();
        if ch.pos < limit {
            ch.pos += 1; // closing quote
        }
        // Skip to the delimiter after the closing quote.
        while ch.pos < limit && !matches!(ch.data[ch.pos], b',' | b'\r' | b'\n') {
            ch.pos += 1;
        }
        t
    } else {
        let start = ch.pos;
        while ch.pos < limit && !matches!(ch.data[ch.pos], b',' | b'\r' | b'\n') {
            ch.pos += 1;
        }
        String::from_utf8_lossy(&ch.data[start..ch.pos])
            .trim_end()
            .into()
    };
    // Consume one delimiter: a comma, or a CR LF / LF line end.
    if ch.pos < limit {
        if ch.data[ch.pos] == b'\r' && ch.pos + 1 < limit && ch.data[ch.pos + 1] == b'\n' {
            ch.pos += 2;
        } else {
            ch.pos += 1;
        }
    }
    Some(text)
}

enum ReadOutcome {
    Value(String),
    Jump(usize),
    Error(String),
}

/// Read one field from a channel (READ #): fields are delimited
/// by commas, blanks or line ends; strings may be quoted. End of
/// file goes to the IF END handler when one is registered.
fn read_field(
    chans: &mut BTreeMap<i64, Chan>,
    ctx: &Option<ReadCtx>,
    eof_handlers: &BTreeMap<i64, u32>,
    bc: &Bytecode,
) -> ReadOutcome {
    let ctx = match ctx {
        Some(c) => c,
        None => return ReadOutcome::Error(String::from("internal read error")),
    };
    let id = ctx.chan;
    let ch = match chans.get_mut(&id) {
        Some(ch) => ch,
        None => return ReadOutcome::Error(format!("channel {id} is not open")),
    };
    let limit = ctx.record_end.unwrap_or(ch.data.len()).min(ch.data.len());
    // Skip delimiters (and record padding blanks).
    while ch.pos < limit && matches!(ch.data[ch.pos], b' ' | b'\t' | b',' | b'\r' | b'\n') {
        ch.pos += 1;
    }
    if ch.pos >= limit {
        if let Some(target) = eof_handlers.get(&id) {
            if let Some((_, p)) = bc.line_pc.iter().find(|(n, _)| n == target) {
                return ReadOutcome::Jump(*p as usize);
            }
            return ReadOutcome::Error(format!("no such line {target}"));
        }
        return ReadOutcome::Error(format!("end of file on channel {id}"));
    }
    if ch.data[ch.pos] == b'"' {
        ch.pos += 1;
        let start = ch.pos;
        while ch.pos < limit && ch.data[ch.pos] != b'"' {
            ch.pos += 1;
        }
        let text = String::from_utf8_lossy(&ch.data[start..ch.pos]).into_owned();
        if ch.pos < limit {
            ch.pos += 1; // closing quote
        }
        return ReadOutcome::Value(text);
    }
    let start = ch.pos;
    while ch.pos < limit
        && !matches!(ch.data[ch.pos], b' ' | b'\t' | b',' | b'\r' | b'\n')
    {
        ch.pos += 1;
    }
    ReadOutcome::Value(String::from_utf8_lossy(&ch.data[start..ch.pos]).into_owned())
}

fn field_value(name: &str, text: &str) -> Result<Value, String> {
    if name.ends_with('$') {
        Ok(Value::Str(String::from(text)))
    } else {
        parse_number(text)
            .map(Value::Num)
            .ok_or_else(|| format!("expected a number in file, got \"{text}\""))
    }
}

/// After a blocked READ #/INPUT # statement, the next sequential
/// access starts at the next record.
fn advance_past_record(chans: &mut BTreeMap<i64, Chan>, ctx: &ReadCtx) {
    if let Some(ch) = chans.get_mut(&ctx.chan) {
        if let Some(reclen) = ch.record_len {
            let stride = reclen + 2;
            let next = (ch.pos / stride + 1) * stride;
            if ctx.record.is_some() || ch.pos % stride != 0 {
                ch.pos = next.min(ch.data.len().max(next));
            }
        }
    }
}

/// FRE: approximate free bytes in the program heap.
fn free_estimate(
    bc: &Bytecode,
    vars: &[Value],
    arrays: &[Option<(Vec<usize>, Vec<Value>)>],
    chans: &BTreeMap<i64, Chan>,
) -> f64 {
    let mut used = bc.code.len() * 16
        + bc.strings.iter().map(|s| s.len() + 24).sum::<usize>()
        + bc.names.iter().map(|s| s.len() + 24).sum::<usize>();
    for v in vars {
        used += 32 + if let Value::Str(s) = v { s.len() } else { 0 };
    }
    for a in arrays.iter().flatten() {
        used += a.1.len() * 32;
        for v in &a.1 {
            if let Value::Str(s) = v {
                used += s.len();
            }
        }
    }
    for ch in chans.values() {
        used += ch.data.len() + 64;
    }
    (512 * 1024usize).saturating_sub(used) as f64
}

fn eval_bin(op: u8, l: Value, r: Value) -> Result<Value, String> {
    // String concatenation and comparison. True is -1, as in
    // classic BASIC-E (so NOT and AND/OR work bitwise).
    if op == OP_ADD {
        if let (Value::Str(_), _) | (_, Value::Str(_)) = (&l, &r) {
            return Ok(Value::Str(format!("{}{}", l.string(), r.string())));
        }
    }
    if matches!(op, OP_EQ | OP_NE | OP_LT | OP_GT | OP_LE | OP_GE) {
        if let (Value::Str(a), Value::Str(b)) = (&l, &r) {
            let c = a.cmp(b);
            let t = match op {
                OP_EQ => c == core::cmp::Ordering::Equal,
                OP_NE => c != core::cmp::Ordering::Equal,
                OP_LT => c == core::cmp::Ordering::Less,
                OP_GT => c == core::cmp::Ordering::Greater,
                OP_LE => c != core::cmp::Ordering::Greater,
                _ => c != core::cmp::Ordering::Less,
            };
            return Ok(Value::Num(if t { -1.0 } else { 0.0 }));
        }
    }
    let a = l.num()?;
    let b = r.num()?;
    let truth = |t: bool| if t { -1.0 } else { 0.0 };
    let v = match op {
        OP_ADD => a + b,
        OP_SUB => a - b,
        OP_MUL => a * b,
        OP_DIV => {
            if b == 0.0 {
                return Err(String::from("division by zero"));
            }
            a / b
        }
        OP_MOD => {
            if b == 0.0 {
                return Err(String::from("division by zero"));
            }
            a - ftrunc(a / b) * b
        }
        OP_POW => {
            if a == 0.0 && b < 0.0 {
                return Err(String::from("zero cannot be raised to a negative power"));
            }
            let v = powf(a, b);
            if v != v {
                return Err(String::from("that power has no real answer"));
            }
            v
        }
        OP_EQ => truth(a == b),
        OP_NE => truth(a != b),
        OP_LT => truth(a < b),
        OP_GT => truth(a > b),
        OP_LE => truth(a <= b),
        OP_GE => truth(a >= b),
        // Bitwise on the integer part, classic style.
        OP_AND => ((a as i32) & (b as i32)) as f64,
        OP_XOR => ((a as i32) ^ (b as i32)) as f64,
        _ => ((a as i32) | (b as i32)) as f64,
    };
    Ok(Value::Num(v))
}

fn powf(a: f64, b: f64) -> f64 {
    if b == ftrunc(b) && fabs(b) < 1000.0 {
        let mut result = 1.0;
        let mut n = b as i64;
        let mut base = a;
        if n < 0 {
            base = 1.0 / a;
            n = -n;
        }
        while n > 0 {
            if n & 1 == 1 {
                result *= base;
            }
            base *= base;
            n >>= 1;
        }
        result
    } else if a > 0.0 {
        expf(b * lnf(a))
    } else {
        f64::NAN
    }
}

/// exp via range reduction + Taylor (no libm in no_std).
fn expf(x: f64) -> f64 {
    let k = fround(x / core::f64::consts::LN_2);
    let r = x - k * core::f64::consts::LN_2;
    let mut sum = 1.0;
    let mut term = 1.0;
    for i in 1..20 {
        term *= r / i as f64;
        sum += term;
    }
    let mut mult = 1.0f64;
    let mut n = k as i64;
    let mut base = 2.0f64;
    if n < 0 {
        base = 0.5;
        n = -n;
    }
    while n > 0 {
        if n & 1 == 1 {
            mult *= base;
        }
        base *= base;
        n >>= 1;
    }
    sum * mult
}

/// ln via atanh series after extracting the exponent.
fn lnf(x: f64) -> f64 {
    if x <= 0.0 {
        return f64::NAN;
    }
    let bits = x.to_bits();
    let exp = ((bits >> 52) & 0x7ff) as i64 - 1023;
    let mant = f64::from_bits((bits & !(0x7ffu64 << 52)) | (1023u64 << 52));
    // mant in [1,2); use atanh((m-1)/(m+1)) * 2
    let t = (mant - 1.0) / (mant + 1.0);
    let t2 = t * t;
    let mut sum = 0.0;
    let mut term = t;
    for i in (1..40).step_by(2) {
        sum += term / i as f64;
        term *= t2;
    }
    exp as f64 * core::f64::consts::LN_2 + 2.0 * sum
}

fn sinf(x: f64) -> f64 {
    let mut x = x % (2.0 * core::f64::consts::PI);
    if x > core::f64::consts::PI {
        x -= 2.0 * core::f64::consts::PI;
    }
    if x < -core::f64::consts::PI {
        x += 2.0 * core::f64::consts::PI;
    }
    let mut sum = x;
    let mut term = x;
    for i in 1..12 {
        term *= -x * x / ((2 * i) as f64 * (2 * i + 1) as f64);
        sum += term;
    }
    sum
}

fn eval_func(
    id: u8,
    args: &[Value],
    host: &mut dyn Host,
    chans: &BTreeMap<i64, Chan>,
    rng: &mut u64,
    column: &mut usize,
    fre: f64,
    in_file_print: bool,
) -> Result<Value, String> {
    let num = |i: usize| -> Result<f64, String> {
        args.get(i)
            .ok_or_else(|| String::from("missing argument"))?
            .num()
    };
    let string = |i: usize| -> Result<String, String> {
        Ok(args
            .get(i)
            .ok_or_else(|| String::from("missing argument"))?
            .string())
    };
    Ok(match id {
        0 => Value::Num(fabs(num(0)?)),
        1 => Value::Num(ffloor(num(0)?)),
        2 => {
            let n = num(0)?;
            Value::Num(if n > 0.0 { 1.0 } else if n < 0.0 { -1.0 } else { 0.0 })
        }
        3 => {
            // Classic SQR takes the absolute value.
            let n = fabs(num(0)?);
            // Newton iterations.
            let mut g = if n > 1.0 { n / 2.0 } else { 1.0 };
            for _ in 0..60 {
                g = 0.5 * (g + n / g);
            }
            Value::Num(if n == 0.0 { 0.0 } else { g })
        }
        4 => {
            // xorshift64*; RND or RND(n) -> 0..n-1 integer-ish
            let mut x = *rng;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            *rng = x;
            let r = (x.wrapping_mul(0x2545F4914F6CDD1D) >> 11) as f64
                / (1u64 << 53) as f64;
            if args.is_empty() {
                Value::Num(r)
            } else {
                let n = num(0)?;
                Value::Num(ffloor(r * n))
            }
        }
        5 => Value::Num(string(0)?.chars().count() as f64),
        6 => Value::Num(parse_number(&string(0)?).unwrap_or(0.0)),
        7 => Value::Str(format_number(num(0)?)),
        8 => {
            // Classic CHR$ is modulo 128.
            let c = (num(0)? as i64).rem_euclid(128);
            Value::Str(String::from(c as u8 as char))
        }
        9 => {
            let s = string(0)?;
            match s.bytes().next() {
                Some(b) => Value::Num(b as f64),
                None => return Err(String::from("ASC of an empty string")),
            }
        }
        10 => {
            let s = string(0)?;
            let n = num(1)? as i64;
            if n < 0 {
                return Err(String::from("LEFT$ count cannot be negative"));
            }
            Value::Str(s.chars().take(n as usize).collect())
        }
        11 => {
            let s = string(0)?;
            let n = num(1)? as i64;
            if n < 0 {
                return Err(String::from("RIGHT$ count cannot be negative"));
            }
            let total = s.chars().count();
            Value::Str(
                s.chars()
                    .skip(total.saturating_sub(n as usize))
                    .collect(),
            )
        }
        12 => {
            let s = string(0)?;
            let start = num(1)? as i64;
            if start < 0 {
                return Err(String::from("MID$ start cannot be negative"));
            }
            let start = start.max(1);
            let take = if args.len() > 2 {
                let n = num(2)? as i64;
                if n < 0 {
                    return Err(String::from("MID$ count cannot be negative"));
                }
                n as usize
            } else {
                usize::MAX
            };
            Value::Str(
                s.chars()
                    .skip(start as usize - 1)
                    .take(take)
                    .collect(),
            )
        }
        13 => {
            let hay = string(0)?;
            let needle = string(1)?;
            Value::Num(match hay.find(&needle) {
                Some(p) => (p + 1) as f64,
                None => 0.0,
            })
        }
        14 => Value::Str(string(0)?.to_ascii_uppercase()),
        15 => Value::Str(string(0)?.to_ascii_lowercase()),
        16 => {
            let id = num(0)? as i64;
            match chans.get(&id) {
                Some(ch) if ch.readable => {
                    // -1 true, classic style, so NOT EOF(n) works.
                    Value::Num(if ch.pos >= ch.data.len() { -1.0 } else { 0.0 })
                }
                Some(_) => return Err(format!("channel {id} is open for output")),
                None => return Err(format!("channel {id} is not open")),
            }
        }
        17 => {
            let func = num(0)? as i64;
            let arg = if args.len() > 1 { num(1)? as i64 } else { 0 };
            Value::Num(host.bdos(func, arg) as f64)
        }
        18 => Value::Num(sinf(num(0)?)),
        19 => Value::Num(sinf(num(0)? + core::f64::consts::FRAC_PI_2)),
        20 => {
            let x = num(0)?;
            // atan via identity + series on reduced range.
            let (sign, x) = if x < 0.0 { (-1.0, -x) } else { (1.0, x) };
            let (base, x) = if x > 1.0 {
                (core::f64::consts::FRAC_PI_2, 1.0 / x)
            } else {
                (0.0, x)
            };
            let mut sum = 0.0;
            let mut term = x;
            for i in (1..60).step_by(2) {
                sum += term / i as f64;
                term *= -x * x;
            }
            Value::Num(sign * if base > 0.0 { base - sum } else { sum })
        }
        21 => Value::Num(expf(num(0)?)),
        22 => {
            // Classic LOG is the log of the absolute value.
            let n = fabs(num(0)?);
            if n == 0.0 {
                return Err(String::from("LOG of zero"));
            }
            Value::Num(lnf(n))
        }
        23 => {
            let x = num(0)?;
            let c = sinf(x + core::f64::consts::FRAC_PI_2);
            if fabs(c) < 1e-12 {
                return Err(String::from("TAN is undefined at odd multiples of pi/2"));
            }
            Value::Num(sinf(x) / c)
        }
        24 => {
            let x = num(0)?;
            Value::Num((expf(x) + expf(-x)) / 2.0)
        }
        25 => {
            let x = num(0)?;
            Value::Num((expf(x) - expf(-x)) / 2.0)
        }
        26 => Value::Num(fre),
        27 => Value::Num(*column as f64 + 1.0),
        28 => {
            // TAB(n): move the print position to column n
            // (1-based, modulo 73); backwards means a new line.
            let n = fround(num(0)?) as i64;
            let mut target = n.rem_euclid(73);
            if target == 0 {
                target = 1;
            }
            if in_file_print {
                // TAB belongs to console PRINT; in a file it just
                // pads with spaces and touches nothing else.
                let spaces = (target - 1).max(0) as usize;
                return Ok(Value::Str(" ".repeat(spaces)));
            }
            let pos = *column as i64 + 1;
            if target < pos {
                host.print("\r\n");
                *column = 0;
            }
            let spaces = (target - 1 - *column as i64).max(0) as usize;
            for _ in 0..spaces {
                host.print(" ");
            }
            *column += spaces;
            Value::Str(String::new())
        }
        _ => {
            return Err(String::from(
                "INP port access is not part of CPM64 BASIC; use BDOS(fn, arg) or DEVICE",
            ))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Program;
    use alloc::vec;

    #[derive(Default)]
    struct Mock {
        out: String,
        input: Vec<String>,
        files: BTreeMap<String, Vec<u8>>,
        bdos_calls: Vec<(i64, i64)>,
        colors: Vec<String>,
        fonts: Vec<i64>,
    }
    impl Host for Mock {
        fn print(&mut self, s: &str) {
            self.out.push_str(s);
        }
        fn read_line(&mut self) -> String {
            if self.input.is_empty() {
                String::new()
            } else {
                self.input.remove(0)
            }
        }
        fn read_file(&mut self, name: &str) -> Option<Vec<u8>> {
            self.files.get(name).cloned()
        }
        fn write_file(&mut self, name: &str, data: &[u8]) -> bool {
            self.files.insert(String::from(name), data.to_vec());
            true
        }
        fn delete_file(&mut self, name: &str) -> bool {
            self.files.remove(name).is_some()
        }
        fn bdos(&mut self, func: i64, arg: i64) -> i64 {
            self.bdos_calls.push((func, arg));
            42
        }
        fn color(&mut self, fg: &str, bg: Option<&str>) -> bool {
            self.colors.push(format!("{fg}/{:?}", bg));
            fg != "PLAID"
        }
        fn font(&mut self, n: i64) -> bool {
            self.fonts.push(n);
            (1..=4).contains(&n)
        }
        fn cls(&mut self) {
            self.out.push_str("<CLS>");
        }
    }

    fn run(src: &str) -> Mock {
        let mut m = Mock::default();
        run_source(&mut m, src).unwrap();
        m
    }

    #[test]
    fn hello_and_math() {
        let m = run("10 PRINT \"HELLO\"; 2+3*4\n20 PRINT 10/4, 2^10, 17 MOD 5\n");
        assert_eq!(m.out, "HELLO14\r\n2.5           1024          2\r\n");
    }

    #[test]
    fn for_next_and_if() {
        let m = run(
            "10 S=0\n20 FOR I=1 TO 5\n30 S=S+I\n40 NEXT I\n50 IF S=15 THEN PRINT \"OK\" ELSE PRINT \"BAD\"\n",
        );
        assert_eq!(m.out, "OK\r\n");
    }

    #[test]
    fn while_gosub_strings() {
        let m = run(
            "10 A$=\"CPM\"\n20 I=0\n30 WHILE I<3\n40 I=I+1\n50 WEND\n60 GOSUB 100\n70 PRINT A$+STR$(I); LEFT$(\"BASIC\",2); MID$(\"BASIC\",3,2)\n80 STOP\n100 A$=A$+\"64 \"\n110 RETURN\n",
        );
        assert_eq!(m.out, "CPM64 3BASI\r\n");
    }

    #[test]
    fn arrays_data_read() {
        let m = run(
            "10 DIM A(3)\n20 FOR I=0 TO 3: READ A(I): NEXT I\n30 PRINT A(0)+A(3)\n40 DATA 10,20,30,40\n",
        );
        assert_eq!(m.out, "50\r\n");
    }

    #[test]
    fn input_and_files() {
        let mut m = Mock::default();
        m.input = vec![String::from("BRETT"), String::from("7")];
        run_source(
            &mut m,
            "10 INPUT \"NAME? \"; N$\n20 INPUT X\n30 OPEN \"OUT.TXT\" FOR OUTPUT AS #1\n40 PRINT #1; N$; X*2\n50 CLOSE #1\n60 OPEN \"OUT.TXT\" FOR INPUT AS #2\n70 INPUT #2, L$\n80 PRINT L$; EOF(2)\n90 CLOSE #2\n",
        )
        .unwrap();
        assert!(m.out.contains("BRETT14"));
        assert!(m.out.contains("BRETT14-1"));
    }

    #[test]
    fn compiled_round_trip() {
        let src = "10 FOR I=1 TO 3: PRINT I*I;: NEXT I\n20 PRINT \" DONE\"\n";
        let bc = compile_program(src).unwrap();
        let bytes = bc.to_bytes();
        let bc2 = Bytecode::from_bytes(&bytes).unwrap();
        let mut m = Mock::default();
        run_bytecode(&mut m, &bc2).unwrap();
        assert_eq!(m.out, "149 DONE\r\n");
    }

    #[test]
    fn no_peek_poke() {
        let mut m = Mock::default();
        let e = run_source(&mut m, "10 PRINT PEEK(0)\n").unwrap_err();
        assert!(e.contains("PEEK/POKE"), "{e}");
        let e = run_source(&mut m, "10 POKE 0,1\n").unwrap_err();
        assert!(e.contains("POKE"), "{e}");
    }

    #[test]
    fn errors_have_lines() {
        let mut m = Mock::default();
        let e = run_source(&mut m, "10 PRINT 1\n20 PRINT 1/0\n").unwrap_err();
        assert!(e.contains("line 20"), "{e}");
        assert!(e.contains("division by zero"), "{e}");
        let e = run_source(&mut m, "10 GOTO 999\n").unwrap_err();
        assert!(e.contains("no such line 999"), "{e}");
    }

    #[test]
    fn bdos_color_font() {
        let m = run("10 PRINT BDOS(12,0)\n20 COLOR \"GREEN\",\"BLACK\"\n30 FONT 2\n40 CLS\n");
        assert_eq!(m.out, "42\r\n<CLS>");
        assert_eq!(m.bdos_calls, vec![(12, 0)]);
        assert_eq!(m.fonts, vec![2]);
    }

    #[test]
    fn functions() {
        let m = run(
            "10 PRINT ABS(-3); INT(2.9); LEN(\"HELLO\"); VAL(\"12.5\")+1\n20 PRINT CHR$(65); ASC(\"B\"); UPPER$(\"cpm\"); INSTR(\"BASIC\",\"SI\")\n30 PRINT SQR(144); SGN(-9)\n",
        );
        assert_eq!(m.out, "32513.5\r\nA66CPM3\r\n12-1\r\n");
    }


    #[test]
    fn classic_def_fn_and_dotted_names() {
        let m = run(
            "10 DEF FNA(X,Y)=X+Y-A\n20 DEF FN.COMPUTE(A,B)=A+B-FNA(A,B)+D\n30 DEF FNB$(A$,B$)=A$+B$+C$\n40 A=1: D=10: C$=\"!\"\n50 PAY.RECORD.FILE.NUMBER.76=FN.COMPUTE(5,7)\n60 PRINT PAY.RECORD.FILE.NUMBER.76; FNB$(\"CP\",\"M\")\n",
        );
        assert_eq!(m.out, "15CPM!\r\n");
    }

    #[test]
    fn classic_on_go_to_and_word_ops() {
        let m = run(
            "10 I=2\n20 ON I GO TO 100,200,300\n100 PRINT \"ONE\": STOP\n200 PRINT \"TWO\"; (3 GT 2); (2 EQ 2); (5 AND 3); (5 XOR 3)\n210 GO SUB 400\n220 STOP\n300 PRINT \"THREE\": STOP\n400 PRINT \"SUB\"\n410 RETURN\n",
        );
        assert_eq!(m.out, "TWO-1-11 6\r\nSUB\r\n".replace("1 6", "16"));
    }

    #[test]
    fn classic_functions() {
        let m = run(
            "10 PRINT TAN(0); COSH(0); SINH(0); SQR(-144); LOG(-2.718281828)\n20 PRINT CHR$(128+65); POS; FRE>0\n30 PRINT TAB(10); \"X\"; TAB(POS+3); \"Y\"\n40 PRINT RND>=0 AND RND<1\n",
        );
        assert!(m.out.starts_with("010120.999999\r\nA2-1\r\n"), "{}", m.out);
        assert!(m.out.contains("         X   Y\r\n"), "{:?}", m.out);
        assert!(m.out.ends_with("-1\r\n"), "{}", m.out);
    }

    #[test]
    fn classic_source_format() {
        // $ option line, continuation, REMARK after a statement,
        // unnumbered lines, labels out of order, ** power.
        let m = run(
            "$B D\nREMARK OLD STYLE PROGRAM\nPRINT \"A\"; \\\n 2**3 REMARK POWER\nGO TO 300\n100 PRINT \"SKIPPED\"\n300 PRINT \"DONE\"\n",
        );
        assert_eq!(m.out, "A8\r\nDONE\r\n");
    }

    #[test]
    fn classic_data_unquoted() {
        let m = run(
            "10 READ A,B$,C$\n20 PRINT A; \" \"; B$; \" \"; C$\n30 DATA 42, THIS IS A STRING, \"QUOTED, TOO\"\n",
        );
        assert_eq!(m.out, "42 THIS IS A STRING QUOTED, TOO\r\n");
    }

    #[test]
    fn classic_for_step_zero_and_reeval() {
        let m = run(
            "10 N=3\n20 FOR I=1 TO N\n30 N=5\n40 NEXT I\n50 PRINT I\n60 FOR J=1 TO 1 STEP 0\n70 J=J+1\n80 IF J>3 THEN 100\n90 NEXT J\n100 PRINT J\n",
        );
        assert_eq!(m.out, "6\r\n4\r\n");
    }

    #[test]
    fn classic_next_list_and_dim_list() {
        let m = run(
            "10 DIM A(2), B$(2,2), C(3)\n20 S=0\n30 FOR I=1 TO 2\n40 FOR J=1 TO 2\n50 S=S+I*J\n60 NEXT J, I\n70 B$(2,2)=\"OK\"\n80 PRINT S; B$(2,2)\n",
        );
        assert_eq!(m.out, "9OK\r\n");
    }

    #[test]
    fn classic_input_list_one_line() {
        let mut m = Mock::default();
        m.input = vec![
            String::from("1"),
            String::from("10, \"BRETT B\", 2.5"),
        ];
        run_source(
            &mut m,
            "10 INPUT \"A,B,C?\"; A,B$,C\n20 PRINT A; B$; C\n",
        )
        .unwrap();
        assert!(m.out.contains("Please enter 3 value(s)"), "{}", m.out);
        assert!(m.out.contains("10BRETT B2.5"), "{}", m.out);
    }

    #[test]
    fn classic_file_sequential_and_if_end() {
        let mut m = Mock::default();
        m.files.insert(
            String::from("IN.TXT"),
            b"ALPHA,1\nBETA,2\nGAMMA,3\n".to_vec(),
        );
        run_source(
            &mut m,
            "10 IN$=\"IN.TXT\": OUT$=\"OUT.TXT\"\n20 IF END #1 THEN 100\n30 FILE IN$, OUT$\n40 FOR INDEX=1 TO 1 STEP 0\n50 READ #1; NAME$, VALUE\n60 PRINT #2; NAME$, VALUE*10\n70 NEXT INDEX\n100 PRINT \"DONE\"\n110 CLOSE 1,2\n",
        )
        .unwrap();
        assert_eq!(m.out, "DONE\r\n");
        assert_eq!(
            String::from_utf8_lossy(&m.files["OUT.TXT"]),
            "ALPHA,10\r\nBETA,20\r\nGAMMA,30\r\n"
        );
    }

    #[test]
    fn classic_file_random_access() {
        let mut m = Mock::default();
        run_source(
            &mut m,
            "10 F$=\"REC.TXT\"\n20 FILE F$(20)\n30 PRINT #1,2; \"SECOND\", 22\n40 PRINT #1,1; \"FIRST\", 11\n50 READ #1,2; NAME$, VALUE\n60 PRINT NAME$; VALUE\n70 READ #1,1; NAME$, VALUE\n80 PRINT NAME$; VALUE\n90 CLOSE 1\n",
        )
        .unwrap();
        assert_eq!(m.out, "SECOND22\r\nFIRST11\r\n");
        let text = String::from_utf8_lossy(&m.files["REC.TXT"]).into_owned();
        assert!(text.starts_with("FIRST,11"), "{text:?}");
        assert_eq!(text.len(), 44); // two 20-char records + CRLF each
    }

    #[test]
    fn classic_blocked_sequential() {
        let mut m = Mock::default();
        m.files.insert(
            String::from("LABELS.TXT"),
            format!("{:<100}\r\n{:<100}\r\n", "FIRST,LAST", "SECOND,NAME").into_bytes(),
        );
        run_source(
            &mut m,
            "10 SOURCE.FILE$=\"LABELS.TXT\"\n20 IF END #1 THEN 100\n30 FILE SOURCE.FILE$(100)\n40 FOR INDEX=1 TO 1 STEP 0\n50 READ #1; FIRST$, LAST$\n60 PRINT FIRST$; \" \"; LAST$\n70 NEXT INDEX\n100 PRINT \"JOB COMPLETE\"\n",
        )
        .unwrap();
        assert_eq!(m.out, "FIRST LAST\r\nSECOND NAME\r\nJOB COMPLETE\r\n");
    }

    #[test]
    fn classic_inp_out_friendly() {
        let mut m = Mock::default();
        let e = run_source(&mut m, "10 PRINT INP(2)\n").unwrap_err();
        assert!(e.contains("INP port access is not part"), "{e}");
        let e = run_source(&mut m, "10 OUT 3,10\n").unwrap_err();
        assert!(e.contains("OUT port access is not part"), "{e}");
    }

    #[test]
    fn classic_compiled_round_trip() {
        let src = "10 DEF FND(X)=X*2\n20 F$=\"R.TXT\"\n30 FILE F$(10)\n40 PRINT #1,1; FND(21)\n50 READ #1,1; V\n60 PRINT V; TAB(6); \"OK\"\n70 CLOSE 1\n";
        let bc = compile_program(src).unwrap();
        let bc2 = Bytecode::from_bytes(&bc.to_bytes()).unwrap();
        let mut m = Mock::default();
        run_bytecode(&mut m, &bc2).unwrap();
        assert_eq!(m.out, "42   OK\r\n");
    }

    #[test]
    fn list_dollar_lines_exact() {
        // Brett's Dell program, 2026-12-27: LIST merged lines
        // 20/30/40 because console output stopped at `$` (BDOS 9
        // terminator; fixed in cpm64-sys print_str). Storage and
        // LIST content must be exact, `$` and quotes included.
        let entered = [
            (10, "def fnd(x)=x*2"),
            (20, "f$=\"r.txt\""),
            (30, "file f$(10)"),
            (40, "print #1,1; fnd(21)"),
            (50, "read #1,1; v"),
            (60, "print v; tab(6); \"OK\""),
            (70, "close 1"),
        ];
        let mut p = Program::new();
        for (n, text) in entered {
            p.set_line(n, text);
        }
        let listing = "10 def fnd(x)=x*2\n20 f$=\"r.txt\"\n30 file f$(10)\n\
                       40 print #1,1; fnd(21)\n50 read #1,1; v\n\
                       60 print v; tab(6); \"OK\"\n70 close 1\n";
        assert_eq!(p.source(), listing);
        // RUN prints 42 then OK at TAB(6).
        let mut m = Mock::default();
        run_source(&mut m, &p.source()).unwrap();
        assert_eq!(m.out, "42   OK\r\n");
        // SAVE/LOAD round-trip: source written out and loaded
        // back lists identically.
        let mut p2 = Program::new();
        p2.load_source(&p.source());
        assert_eq!(p2.source(), listing);
        // PRINT of a `$` in a string literal/variable is exact.
        let m = run("10 A$=\"COST $5\"\n20 PRINT A$; \" / $9\"\n");
        assert_eq!(m.out, "COST $5 / $9\r\n");
    }

    #[test]
    fn program_editing() {
        let mut p = Program::new();
        p.load_source("PRINT \"A\"\nPRINT \"B\"\n");
        assert_eq!(p.source(), "10 PRINT \"A\"\n20 PRINT \"B\"\n");
        p.set_line(15, "PRINT \"M\"");
        p.set_line(10, "");
        assert_eq!(p.source(), "15 PRINT \"M\"\n20 PRINT \"B\"\n");
    }


    /// Brett's TEST4.BAS exactly as photographed on the Dell
    /// 2027-01-01: FILE "TEST.DAT"(1) errored "expected a
    /// variable". The whole CBASIC-style sequence must run:
    /// FILE literal(channel), CREATE AS, PRINT #, CLOSE,
    /// OPEN AS, IF END, INPUT # list, DELETE channel.
    const TEST4: &str = "10 REM TEST 3: SEQUENTIAL DISK FILE I/O\n20 PRINT \"=== SEQUENTIAL FILE I/O TEST ===\"\n30 FILE \"TEST.DAT\"(1)\n40 REM CREATE AND WRITE RECORDS\n50 CREATE \"TEST.DAT\" AS 1\n60 FOR I = 1 TO 3\n70 PRINT #1; \"RECORD NUMBER\", I\n80 NEXT I\n90 CLOSE 1\n100 PRINT \"WROTE 3 RECORDS TO TEST.DAT\"\n110 REM OPEN AND READ RECORDS BACK\n120 OPEN \"TEST.DAT\" AS 1\n130 IF END #1 THEN 300\n200 INPUT #1; LINE$; NUM\n140 PRINT \"READ -> \"; LINE$; \": \"; NUM\n150 GOTO 200\n300 CLOSE 1\n160 DELETE 1\n170 PRINT \"EOF REACHED & TEST.DAT DELETED.\"\n180 PRINT \"TEST 3 COMPLETE.\"\n190 END\n";

    #[test]
    fn brett_test4_file_create_open_delete() {
        let mut m = Mock::default();
        run_source(&mut m, TEST4).unwrap();
        assert_eq!(
            m.out,
            "=== SEQUENTIAL FILE I/O TEST ===\r\n\
             WROTE 3 RECORDS TO TEST.DAT\r\n\
             READ -> RECORD NUMBER: 1\r\n\
             READ -> RECORD NUMBER: 2\r\n\
             READ -> RECORD NUMBER: 3\r\n\
             EOF REACHED & TEST.DAT DELETED.\r\n\
             TEST 3 COMPLETE.\r\n"
        );
        assert!(!m.files.contains_key("TEST.DAT"), "DELETE 1 removed it");
        // Compiled form behaves identically.
        let bc = compile_program(TEST4).unwrap();
        let bc2 = Bytecode::from_bytes(&bc.to_bytes()).unwrap();
        let mut m = Mock::default();
        run_bytecode(&mut m, &bc2).unwrap();
        assert!(m.out.contains("TEST 3 COMPLETE."), "{}", m.out);
        assert!(!m.files.contains_key("TEST.DAT"));
    }

    #[test]
    fn file_syntax_variants() {
        // FILE literal alone, OPEN AS read/write, DELETE by name,
        // bare CLOSE, CREATE channel-first, IF END GOTO form.
        let mut m = Mock::default();
        run_source(
            &mut m,
            "10 CREATE #2, \"V.TXT\"\n20 PRINT #2; \"ONE\", 1\n30 CLOSE\n\
             40 OPEN \"V.TXT\" AS #2\n50 IF END #2 GOTO 90\n\
             60 INPUT #2; A$; N\n70 PRINT A$; N\n80 GOTO 60\n\
             90 CLOSE #2\n100 DELETE \"V.TXT\"\n110 PRINT \"GONE\"\n",
        )
        .unwrap();
        assert_eq!(m.out, "ONE1\r\nGONE\r\n");
        assert!(!m.files.contains_key("V.TXT"));
        // FILE "name"(chan) opens read/write on that channel;
        // FILE name$ AS chan too; single INPUT # reads a line.
        let mut m = Mock::default();
        m.files.insert(String::from("L.TXT"), b"HELLO WORLD\n".to_vec());
        run_source(
            &mut m,
            "10 FILE \"L.TXT\"(3)\n20 INPUT #3, L$\n30 PRINT L$\n40 CLOSE 3\n\
             50 F$=\"L.TXT\"\n60 FILE F$ AS 4\n70 INPUT #4; L$\n80 PRINT L$\n90 CLOSE 4\n",
        )
        .unwrap();
        assert_eq!(m.out, "HELLO WORLD\r\nHELLO WORLD\r\n");
    }

    #[test]
    fn file_syntax_friendly_errors() {
        let mut m = Mock::default();
        let e = run_source(&mut m, "10 FILE 123\n").unwrap_err();
        assert!(e.contains("FILE takes a file name"), "{e}");
        let e = run_source(&mut m, "10 CREATE \"X.TXT\"\n").unwrap_err();
        assert!(e.contains("CREATE name AS channel"), "{e}");
        let e = run_source(&mut m, "10 OPEN \"NOPE.TXT\" AS 1\n").unwrap_err();
        assert!(e.contains("CREATE it first"), "{e}");
        let e = run_source(&mut m, "10 DELETE 7\n").unwrap_err();
        assert!(e.contains("channel 7 has no file"), "{e}");
        let e = run_source(&mut m, "10 DELETE \"NOPE.TXT\"\n").unwrap_err();
        assert!(e.contains("cannot delete NOPE.TXT"), "{e}");
    }

    #[test]
    fn brett_test1_compile_and_listing() {
        // Brett's Dell photos 2027-01-01: IMPORT TEST1.BAS,
        // LOAD/LIST/RUN 12 worked, bare COMPILE looked locked
        // (filesystem record-write cost, fixed in cpmfs).
        // Source order has 90 END after 200.
        let src = "10 REM BASIC-E TEST PROGRAM (CP/M)\n20 PRINT \"BASIC-E COMPILER TEST\"\n30 INPUT \"ENTER A NUMBER: \"; N\n40 IF N <= 0 THEN GOTO 100\n50 FOR I = 1 TO N\n60 PRINT \"COUNT: \"; I; \"  SQUARE: \"; I * I\n70 NEXT I\n80 GOTO 200\n100 PRINT \"PLEASE ENTER A POSITIVE NUMBER.\"\n200 PRINT \"TEST COMPLETE.\"\n90 END\n";
        let mut p = Program::new();
        p.load_source(src);
        assert_eq!(p.lines.len(), 11);
        // LIST sorted, source order preserved.
        let listed: Vec<u32> = p.listing().iter().map(|(n, _)| *n).collect();
        assert_eq!(listed, vec![10,20,30,40,50,60,70,80,90,100,200]);
        assert!(p.source().ends_with("90 END\n"));
        // Compile + run compiled bytecode, input 12.
        let bc = compile_program(&p.source()).unwrap();
        let bc2 = Bytecode::from_bytes(&bc.to_bytes()).unwrap();
        let mut m = Mock::default();
        m.input = vec![String::from("12")];
        run_bytecode(&mut m, &bc2).unwrap();
        assert!(m.out.contains("COUNT: 12"), "{}", m.out);
        assert!(m.out.contains("144"), "{}", m.out);
        assert!(m.out.contains("TEST COMPLETE."), "{}", m.out);
    }
}
