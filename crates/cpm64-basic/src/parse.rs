//! Lexer and parser: source lines -> AST. Errors carry the BASIC
//! line number so the interpreter can point at the problem.
//!
//! The grammar is classic BASIC-E first (DEF FN, FILE, READ # /
//! PRINT # with optional record number, IF END, ON GOTO/GOSUB,
//! GO TO / GO SUB, REMARK, dotted identifiers, word relational
//! operators, `**` for power), with CPM64 extensions (WHILE/WEND,
//! OPEN ... AS #n, COLOR/FONT/CLS, BDOS) alongside.

use crate::{logical_lines, parse_number, Value};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

#[derive(Clone, Debug, PartialEq)]
pub enum Tok {
    Num(f64),
    Str(String),
    Ident(String), // uppercased, $/% suffix kept, dots kept
    Sym(char),     // + - * / ^ ( ) , ; : # = < > ?
    Le,
    Ge,
    Ne,
}

pub fn lex(line: &str) -> Result<Vec<Tok>, String> {
    let b = line.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while i < b.len() {
        let c = b[i] as char;
        match c {
            ' ' | '\t' | '\r' => i += 1,
            '"' => {
                i += 1;
                let mut s = String::new();
                loop {
                    if i >= b.len() {
                        return Err(String::from("unterminated string"));
                    }
                    if b[i] == b'"' {
                        if i + 1 < b.len() && b[i + 1] == b'"' {
                            s.push('"');
                            i += 2;
                        } else {
                            i += 1;
                            break;
                        }
                    } else {
                        s.push(b[i] as char);
                        i += 1;
                    }
                }
                out.push(Tok::Str(s));
            }
            '0'..='9' | '.' if c.is_ascii_digit() || (i + 1 < b.len() && b[i + 1].is_ascii_digit()) => {
                let start = i;
                let mut seen_dot = false;
                while i < b.len() && (b[i].is_ascii_digit() || (b[i] == b'.' && !seen_dot)) {
                    if b[i] == b'.' {
                        seen_dot = true;
                    }
                    i += 1;
                }
                if i < b.len() && (b[i] == b'E' || b[i] == b'e') {
                    let mut j = i + 1;
                    if j < b.len() && (b[j] == b'-' || b[j] == b'+') {
                        j += 1;
                    }
                    if j < b.len() && b[j].is_ascii_digit() {
                        i = j;
                        while i < b.len() && b[i].is_ascii_digit() {
                            i += 1;
                        }
                    }
                }
                let text = &line[start..i];
                out.push(Tok::Num(parse_number(text).ok_or("bad number")?));
            }
            'A'..='Z' | 'a'..='z' => {
                // Classic identifiers: letters, digits and periods,
                // up to 31 significant characters, $ for strings.
                // PAY.RECORD.FILE.NUMBER.76 and FN.COMPUTE are one name.
                let start = i;
                while i < b.len()
                    && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'.')
                {
                    // A trailing period before a space/operator is
                    // not part of the name unless a $ follows it
                    // (FN.BIGGER.$).
                    if b[i] == b'.'
                        && !(i + 1 < b.len()
                            && (b[i + 1].is_ascii_alphanumeric() || b[i + 1] == b'$'))
                    {
                        break;
                    }
                    i += 1;
                }
                let mut name: String = line[start..i].to_ascii_uppercase();
                if name.len() > 31 {
                    name.truncate(31);
                }
                if i < b.len() && (b[i] == b'$' || b[i] == b'%') {
                    name.push(b[i] as char);
                    i += 1;
                }
                out.push(Tok::Ident(name));
            }
            '<' => {
                if i + 1 < b.len() && b[i + 1] == b'=' {
                    out.push(Tok::Le);
                    i += 2;
                } else if i + 1 < b.len() && b[i + 1] == b'>' {
                    out.push(Tok::Ne);
                    i += 2;
                } else {
                    out.push(Tok::Sym('<'));
                    i += 1;
                }
            }
            '>' => {
                if i + 1 < b.len() && b[i + 1] == b'=' {
                    out.push(Tok::Ge);
                    i += 2;
                } else {
                    out.push(Tok::Sym('>'));
                    i += 1;
                }
            }
            '*' if i + 1 < b.len() && b[i + 1] == b'*' => {
                // Classic ** is power, same as ^.
                out.push(Tok::Sym('^'));
                i += 2;
            }
            '+' | '-' | '*' | '/' | '^' | '(' | ')' | ',' | ';' | ':' | '#' | '=' | '?' => {
                out.push(Tok::Sym(c));
                i += 1;
            }
            '\'' => break, // comment to end of line
            _ => return Err(format!("unexpected character '{c}'")),
        }
    }
    Ok(out)
}

#[derive(Clone, Debug)]
pub enum Expr {
    Num(f64),
    Str(String),
    Var(String),
    Arr(String, Vec<Expr>),
    Bin(&'static str, alloc::boxed::Box<Expr>, alloc::boxed::Box<Expr>),
    Un(&'static str, alloc::boxed::Box<Expr>),
    Func(String, Vec<Expr>),
}

#[derive(Clone, Debug)]
pub struct VarRef {
    pub name: String,
    pub indices: Vec<Expr>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Sep {
    Semi,
    Comma,
    End,
}

#[derive(Clone, Debug)]
pub enum Stmt {
    Print { chan: Option<Expr>, record: Option<Expr>, items: Vec<(Expr, Sep)> },
    Input { chan: Option<Expr>, record: Option<Expr>, prompt: Option<String>, vars: Vec<VarRef> },
    Let(VarRef, Expr),
    If { cond: Expr, then: Vec<Stmt>, els: Vec<Stmt> },
    IfEnd { chan: Expr, target: u32 },
    For { var: String, start: Expr, end: Expr, step: Option<Expr> },
    Next(Vec<String>),
    While(Expr),
    Wend,
    Goto(Expr),
    Gosub(Expr),
    On { expr: Expr, gosub: bool, targets: Vec<u32> },
    Return,
    Dim(Vec<(String, Vec<Expr>)>),
    Def { name: String, params: Vec<String>, body: Expr },
    File(Vec<FileSpec>),
    // 0 in, 1 out, 2 append, 3 create/truncate, 4 open existing
    // read/write (the CBASIC-style OPEN name AS n / CREATE forms).
    Open { chan: Expr, mode: u8, name: Expr },
    Close(Vec<Expr>), // empty: close all channels
    Delete(Vec<DeleteTarget>),
    Data(Vec<Value>),
    Read { chan: Option<Expr>, record: Option<Expr>, vars: Vec<VarRef> },
    Restore,
    Color(Expr, Option<Expr>),
    Font(Expr),
    Cls,
    Randomize(Option<Expr>),
    Out(Expr, Expr),
    End,
    Rem,
}

/// One FILE item: classic `FILE name$` / `FILE name$(reclen)`
/// (name in a string variable, channel assigned in order) and
/// the literal form `FILE "TEST.DAT"(1)` / `FILE "TEST.DAT" AS 1`
/// (name expression, channel in parentheses or after AS; a
/// second parenthesised value is the record length).
#[derive(Clone, Debug)]
pub struct FileSpec {
    pub var: Option<String>, // string variable holding the name
    pub name: Option<Expr>,  // or a name expression
    pub reclen: Option<Expr>,
    pub chan: Option<Expr>,
}

#[derive(Clone, Debug)]
pub enum DeleteTarget {
    Chan(Expr), // DELETE 1 / DELETE #1: that channel's file
    Name(Expr), // DELETE "TEST.DAT" / DELETE F$
}

pub struct LineAst {
    pub number: u32,
    pub stmts: Vec<Stmt>,
}

struct P {
    toks: Vec<Tok>,
    pos: usize,
}

impl P {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }
    fn peek_at(&self, off: usize) -> Option<&Tok> {
        self.toks.get(self.pos + off)
    }
    fn next(&mut self) -> Option<Tok> {
        let t = self.toks.get(self.pos).cloned();
        if t.is_some() {
            self.pos += 1;
        }
        t
    }
    fn sym(&mut self, c: char) -> bool {
        if self.peek() == Some(&Tok::Sym(c)) {
            self.pos += 1;
            true
        } else {
            false
        }
    }
    fn expect_sym(&mut self, c: char) -> Result<(), String> {
        if self.sym(c) {
            Ok(())
        } else {
            Err(format!("expected '{c}'"))
        }
    }
    fn ident(&self) -> Option<&str> {
        match self.peek() {
            Some(Tok::Ident(s)) => Some(s),
            _ => None,
        }
    }
    fn keyword(&mut self, kw: &str) -> bool {
        if self.ident() == Some(kw) {
            self.pos += 1;
            true
        } else {
            false
        }
    }
    fn expect_keyword(&mut self, kw: &str) -> Result<(), String> {
        if self.keyword(kw) {
            Ok(())
        } else {
            Err(format!("expected {kw}"))
        }
    }

    // Expression precedence, classic order:
    //   OR/XOR  <  AND  <  NOT  <  relational  <  + -  <  * / MOD
    //   <  unary -  <  ^/**  <  atoms
    // (so -2^2 is -(2^2), and NOT A=B is NOT (A=B)).
    fn expr(&mut self) -> Result<Expr, String> {
        self.or_expr()
    }
    fn or_expr(&mut self) -> Result<Expr, String> {
        let mut e = self.and_expr()?;
        loop {
            let op = if self.keyword("OR") {
                "OR"
            } else if self.keyword("XOR") {
                "XOR"
            } else {
                break;
            };
            let r = self.and_expr()?;
            e = Expr::Bin(op, alloc::boxed::Box::new(e), alloc::boxed::Box::new(r));
        }
        Ok(e)
    }
    fn and_expr(&mut self) -> Result<Expr, String> {
        let mut e = self.not_expr()?;
        while self.keyword("AND") {
            let r = self.not_expr()?;
            e = Expr::Bin("AND", alloc::boxed::Box::new(e), alloc::boxed::Box::new(r));
        }
        Ok(e)
    }
    fn not_expr(&mut self) -> Result<Expr, String> {
        if self.keyword("NOT") {
            return Ok(Expr::Un("NOT", alloc::boxed::Box::new(self.not_expr()?)));
        }
        self.cmp_expr()
    }
    fn cmp_expr(&mut self) -> Result<Expr, String> {
        let e = self.add_expr()?;
        let op = match self.peek() {
            Some(Tok::Sym('=')) => Some("="),
            Some(Tok::Ne) => Some("<>"),
            Some(Tok::Le) => Some("<="),
            Some(Tok::Ge) => Some(">="),
            Some(Tok::Sym('<')) => Some("<"),
            Some(Tok::Sym('>')) => Some(">"),
            Some(Tok::Ident(k)) => match k.as_str() {
                "EQ" => Some("="),
                "NE" => Some("<>"),
                "LT" => Some("<"),
                "LE" => Some("<="),
                "GT" => Some(">"),
                "GE" => Some(">="),
                _ => None,
            },
            _ => None,
        };
        if let Some(op) = op {
            self.pos += 1;
            let r = self.add_expr()?;
            return Ok(Expr::Bin(op, alloc::boxed::Box::new(e), alloc::boxed::Box::new(r)));
        }
        Ok(e)
    }
    fn add_expr(&mut self) -> Result<Expr, String> {
        let mut e = self.mul_expr()?;
        loop {
            if self.sym('+') {
                let r = self.mul_expr()?;
                e = Expr::Bin("+", alloc::boxed::Box::new(e), alloc::boxed::Box::new(r));
            } else if self.sym('-') {
                let r = self.mul_expr()?;
                e = Expr::Bin("-", alloc::boxed::Box::new(e), alloc::boxed::Box::new(r));
            } else {
                break;
            }
        }
        Ok(e)
    }
    fn mul_expr(&mut self) -> Result<Expr, String> {
        let mut e = self.unary_expr()?;
        loop {
            if self.sym('*') {
                let r = self.unary_expr()?;
                e = Expr::Bin("*", alloc::boxed::Box::new(e), alloc::boxed::Box::new(r));
            } else if self.sym('/') {
                let r = self.unary_expr()?;
                e = Expr::Bin("/", alloc::boxed::Box::new(e), alloc::boxed::Box::new(r));
            } else if self.keyword("MOD") {
                let r = self.unary_expr()?;
                e = Expr::Bin("MOD", alloc::boxed::Box::new(e), alloc::boxed::Box::new(r));
            } else {
                break;
            }
        }
        Ok(e)
    }
    fn unary_expr(&mut self) -> Result<Expr, String> {
        if self.sym('-') {
            return Ok(Expr::Un("-", alloc::boxed::Box::new(self.unary_expr()?)));
        }
        if self.sym('+') {
            return self.unary_expr();
        }
        self.pow_expr()
    }
    fn pow_expr(&mut self) -> Result<Expr, String> {
        let e = self.atom()?;
        if self.sym('^') {
            let r = self.unary_expr()?;
            return Ok(Expr::Bin("^", alloc::boxed::Box::new(e), alloc::boxed::Box::new(r)));
        }
        Ok(e)
    }
    fn atom(&mut self) -> Result<Expr, String> {
        match self.next() {
            Some(Tok::Num(n)) => Ok(Expr::Num(n)),
            Some(Tok::Str(s)) => Ok(Expr::Str(s)),
            Some(Tok::Sym('(')) => {
                let e = self.expr()?;
                self.expect_sym(')')?;
                Ok(e)
            }
            Some(Tok::Ident(name)) => {
                if name == "PEEK" || name == "POKE" {
                    return Err(String::from(
                        "PEEK/POKE are not part of CPM64 BASIC; use BDOS(fn, arg)",
                    ));
                }
                if self.sym('(') {
                    let mut args = Vec::new();
                    if !self.sym(')') {
                        loop {
                            args.push(self.expr()?);
                            if self.sym(',') {
                                continue;
                            }
                            self.expect_sym(')')?;
                            break;
                        }
                    }
                    // Known functions (and DEF FN names) vs array
                    // element: decided by name.
                    if is_function(&name) || name.starts_with("FN") {
                        Ok(Expr::Func(name, args))
                    } else {
                        Ok(Expr::Arr(name, args))
                    }
                } else if is_bare_function(&name) || name.starts_with("FN") {
                    // RND, FRE and POS take no parentheses in
                    // classic BASIC-E; a DEF FN may too.
                    Ok(Expr::Func(name, Vec::new()))
                } else {
                    Ok(Expr::Var(name))
                }
            }
            other => Err(format!("expected a value, got {other:?}")),
        }
    }

    fn var_ref(&mut self) -> Result<VarRef, String> {
        match self.next() {
            Some(Tok::Ident(name)) => {
                let mut indices = Vec::new();
                if self.sym('(') {
                    loop {
                        indices.push(self.expr()?);
                        if self.sym(',') {
                            continue;
                        }
                        self.expect_sym(')')?;
                        break;
                    }
                }
                Ok(VarRef { name, indices })
            }
            _ => Err(String::from("expected a variable")),
        }
    }

    fn var_list(&mut self) -> Result<Vec<VarRef>, String> {
        let mut vars = alloc::vec![self.var_ref()?];
        // Commas or semicolons: INPUT #1; LINE$; NUM is the
        // classic CBASIC-style list.
        while self.sym(',') || self.sym(';') {
            vars.push(self.var_ref()?);
        }
        Ok(vars)
    }

    /// Channel after AS: `#1` or plain `1`.
    fn as_channel(&mut self) -> Result<Expr, String> {
        self.expect_keyword("AS")?;
        let _ = self.sym('#');
        self.expr()
    }

    /// After `#`: channel expression, then either `;` (sequential)
    /// or `, record ;` (random access). The CPM64 extension form
    /// `#n, items` (comma, no semicolon) is recognised by rewinding
    /// when no `;` follows the would-be record expression, unless
    /// that expression is plainly a string (then it is an item).
    /// Returns (channel, record, items_follow_with_comma_form).
    fn file_head(&mut self) -> Result<(Expr, Option<Expr>, bool), String> {
        let chan = self.expr()?;
        if self.sym(';') {
            return Ok((chan, None, false));
        }
        if self.sym(',') {
            let save = self.pos;
            if let Ok(rec) = self.expr() {
                if self.sym(';') && !is_string_expr(&rec) {
                    return Ok((chan, Some(rec), false));
                }
            }
            self.pos = save;
            return Ok((chan, None, true));
        }
        Ok((chan, None, false))
    }

    fn print_items(&mut self) -> Result<Vec<(Expr, Sep)>, String> {
        let mut items = Vec::new();
        loop {
            match self.peek() {
                None | Some(Tok::Sym(':')) => break,
                Some(Tok::Ident(k)) if k == "ELSE" => break,
                _ => {}
            }
            let e = self.expr()?;
            if self.sym(';') {
                items.push((e, Sep::Semi));
            } else if self.sym(',') {
                items.push((e, Sep::Comma));
            } else {
                items.push((e, Sep::End));
                break;
            }
        }
        Ok(items)
    }

    fn line_number(&mut self) -> Result<u32, String> {
        match self.next() {
            Some(Tok::Num(n)) if n >= 0.0 => Ok(n as u32),
            _ => Err(String::from("expected a line number")),
        }
    }

    /// One FILE item, all the spellings old programs use:
    /// `FILE F$`, `FILE F$(128)` (record length), `FILE F$ AS 1`,
    /// `FILE "TEST.DAT"(1)` (channel), `FILE "TEST.DAT"(1,128)`,
    /// `FILE "TEST.DAT" AS 1`, `FILE "TEST.DAT"`.
    fn file_spec(&mut self) -> Result<FileSpec, String> {
        // String literal / string expression form.
        if matches!(self.peek(), Some(&Tok::Str(_)))
            || (self.ident().map_or(false, |n| n.ends_with('$'))
                && self.peek_at(1) == Some(&Tok::Sym('+')))
        {
            let name = self.expr()?;
            let mut chan = None;
            let mut reclen = None;
            if self.sym('(') {
                chan = Some(self.expr()?);
                if self.sym(',') {
                    reclen = Some(self.expr()?);
                }
                self.expect_sym(')')?;
            } else if self.ident() == Some("AS") {
                chan = Some(self.as_channel()?);
            }
            return Ok(FileSpec { var: None, name: Some(name), reclen, chan });
        }
        // Classic variable form.
        if self.ident().is_some() {
            let v = self.var_ref()?;
            if v.indices.len() > 1 {
                return Err(String::from(
                    "FILE name$(record-length) takes one length",
                ));
            }
            let reclen = v.indices.into_iter().next();
            let chan = if self.ident() == Some("AS") {
                Some(self.as_channel()?)
            } else {
                None
            };
            return Ok(FileSpec { var: Some(v.name), name: None, reclen, chan });
        }
        Err(String::from(
            "FILE takes a file name: FILE F$, FILE F$(128), or FILE \"TEST.DAT\"(1)",
        ))
    }

    fn stmt(&mut self) -> Result<Stmt, String> {
        let kw = self.ident().map(String::from);
        match kw.as_deref() {
            Some("REM") | Some("REMARK") => {
                self.pos = self.toks.len();
                Ok(Stmt::Rem)
            }
            Some("PRINT") => {
                self.pos += 1;
                if self.sym('#') {
                    let (chan, record, _comma_form) = self.file_head()?;
                    let items = self.print_items()?;
                    return Ok(Stmt::Print { chan: Some(chan), record, items });
                }
                Ok(Stmt::Print { chan: None, record: None, items: self.print_items()? })
            }
            Some("INPUT") => {
                self.pos += 1;
                if self.sym('#') {
                    let (chan, record, _comma_form) = self.file_head()?;
                    let vars = self.var_list()?;
                    return Ok(Stmt::Input {
                        chan: Some(chan),
                        record,
                        prompt: None,
                        vars,
                    });
                }
                let mut prompt = None;
                if let Some(Tok::Str(s)) = self.peek().cloned() {
                    self.pos += 1;
                    prompt = Some(s);
                    let _ = self.sym(';') || self.sym(',');
                }
                let vars = self.var_list()?;
                Ok(Stmt::Input { chan: None, record: None, prompt, vars })
            }
            Some("LET") => {
                self.pos += 1;
                let v = self.var_ref()?;
                self.expect_sym('=')?;
                Ok(Stmt::Let(v, self.expr()?))
            }
            Some("IF") => {
                self.pos += 1;
                // IF END #chan THEN line -- classic end-of-file trap.
                if self.ident() == Some("END")
                    && matches!(
                        self.peek_at(1),
                        Some(&Tok::Sym('#')) | Some(&Tok::Num(_))
                    )
                {
                    self.pos += 1; // END
                    let _ = self.sym('#');
                    let chan = self.expr()?;
                    // IF END #1 THEN 300 / THEN GOTO 300 / GOTO 300
                    if !self.keyword("THEN") && !self.keyword("GOTO") {
                        return Err(String::from(
                            "IF END #channel THEN line, e.g. IF END #1 THEN 300",
                        ));
                    }
                    let _ = self.keyword("GOTO");
                    let target = self.line_number()?;
                    return Ok(Stmt::IfEnd { chan, target });
                }
                let cond = self.expr()?;
                self.expect_keyword("THEN")?;
                // THEN <number> is a GOTO.
                let then = if let Some(Tok::Num(n)) = self.peek().cloned() {
                    self.pos += 1;
                    alloc::vec![Stmt::Goto(Expr::Num(n))]
                } else {
                    self.stmt_list_until_else()?
                };
                let els = if self.keyword("ELSE") {
                    if let Some(Tok::Num(n)) = self.peek().cloned() {
                        self.pos += 1;
                        alloc::vec![Stmt::Goto(Expr::Num(n))]
                    } else {
                        self.stmt_list_until_else()?
                    }
                } else {
                    Vec::new()
                };
                Ok(Stmt::If { cond, then, els })
            }
            Some("FOR") => {
                self.pos += 1;
                let v = self.var_ref()?;
                if !v.indices.is_empty() {
                    return Err(String::from("FOR variable cannot be an array"));
                }
                self.expect_sym('=')?;
                let start = self.expr()?;
                self.expect_keyword("TO")?;
                let end = self.expr()?;
                let step = if self.keyword("STEP") {
                    Some(self.expr()?)
                } else {
                    None
                };
                Ok(Stmt::For { var: v.name, start, end, step })
            }
            Some("NEXT") => {
                self.pos += 1;
                let mut vars = Vec::new();
                if let Some(name) = self.ident().map(String::from) {
                    if name != "ELSE" {
                        self.pos += 1;
                        vars.push(name);
                        while self.sym(',') {
                            match self.next() {
                                Some(Tok::Ident(n)) => vars.push(n),
                                _ => return Err(String::from("NEXT takes variable names")),
                            }
                        }
                    }
                }
                Ok(Stmt::Next(vars))
            }
            Some("WHILE") => {
                self.pos += 1;
                Ok(Stmt::While(self.expr()?))
            }
            Some("WEND") => {
                self.pos += 1;
                Ok(Stmt::Wend)
            }
            Some("GOTO") => {
                self.pos += 1;
                Ok(Stmt::Goto(self.expr()?))
            }
            Some("GOSUB") => {
                self.pos += 1;
                Ok(Stmt::Gosub(self.expr()?))
            }
            Some("GO") => {
                self.pos += 1;
                if self.keyword("TO") {
                    Ok(Stmt::Goto(self.expr()?))
                } else if self.keyword("SUB") {
                    Ok(Stmt::Gosub(self.expr()?))
                } else {
                    Err(String::from("expected GO TO or GO SUB"))
                }
            }
            Some("ON") => {
                self.pos += 1;
                let expr = self.expr()?;
                let gosub = if self.keyword("GOTO") {
                    false
                } else if self.keyword("GOSUB") {
                    true
                } else if self.keyword("GO") {
                    if self.keyword("TO") {
                        false
                    } else if self.keyword("SUB") {
                        true
                    } else {
                        return Err(String::from("ON ... GOTO or ON ... GOSUB"));
                    }
                } else {
                    return Err(String::from("ON ... GOTO or ON ... GOSUB"));
                };
                let mut targets = alloc::vec![self.line_number()?];
                while self.sym(',') {
                    targets.push(self.line_number()?);
                }
                Ok(Stmt::On { expr, gosub, targets })
            }
            Some("RETURN") => {
                self.pos += 1;
                Ok(Stmt::Return)
            }
            Some("DIM") => {
                self.pos += 1;
                let mut dims = Vec::new();
                loop {
                    let v = self.var_ref()?;
                    if v.indices.is_empty() {
                        return Err(String::from("DIM needs sizes, e.g. DIM A(10)"));
                    }
                    dims.push((v.name, v.indices));
                    if !self.sym(',') {
                        break;
                    }
                }
                Ok(Stmt::Dim(dims))
            }
            Some("DEF") => {
                self.pos += 1;
                let name = match self.next() {
                    Some(Tok::Ident(n)) if n.starts_with("FN") => n,
                    _ => {
                        return Err(String::from(
                            "DEF takes an FN name, e.g. DEF FNA(X)=X+1",
                        ))
                    }
                };
                let mut params = Vec::new();
                if self.sym('(') {
                    if !self.sym(')') {
                        loop {
                            match self.next() {
                                Some(Tok::Ident(n)) => params.push(n),
                                _ => return Err(String::from("DEF parameter must be a name")),
                            }
                            if self.sym(',') {
                                continue;
                            }
                            self.expect_sym(')')?;
                            break;
                        }
                    }
                }
                self.expect_sym('=')?;
                let body = self.expr()?;
                Ok(Stmt::Def { name, params, body })
            }
            Some("FILE") => {
                self.pos += 1;
                let mut files = Vec::new();
                loop {
                    files.push(self.file_spec()?);
                    if !self.sym(',') {
                        break;
                    }
                }
                Ok(Stmt::File(files))
            }
            Some("OPEN") => {
                self.pos += 1;
                // OPEN #n, name  (channel first)
                if self.sym('#') {
                    let chan = self.expr()?;
                    if !(self.sym(',') || self.sym(';')) {
                        return Err(String::from(
                            "OPEN #channel, name, e.g. OPEN #1, \"TEST.DAT\"",
                        ));
                    }
                    let name = self.expr()?;
                    return Ok(Stmt::Open { chan, mode: 4, name });
                }
                let name = self.expr()?;
                if self.keyword("FOR") {
                    let mode = if self.keyword("INPUT") {
                        0
                    } else if self.keyword("OUTPUT") {
                        1
                    } else if self.keyword("APPEND") {
                        2
                    } else {
                        return Err(String::from(
                            "OPEN name FOR INPUT, OUTPUT or APPEND AS #channel",
                        ));
                    };
                    let chan = self.as_channel()?;
                    return Ok(Stmt::Open { chan, mode, name });
                }
                if self.ident() == Some("AS") {
                    // OPEN name AS n: existing file, read/write.
                    let chan = self.as_channel()?;
                    return Ok(Stmt::Open { chan, mode: 4, name });
                }
                Err(String::from(
                    "OPEN name AS channel, or OPEN name FOR INPUT AS #channel",
                ))
            }
            Some("CREATE") => {
                self.pos += 1;
                // CREATE #n, name  (channel first)
                if self.sym('#') {
                    let chan = self.expr()?;
                    if !(self.sym(',') || self.sym(';')) {
                        return Err(String::from(
                            "CREATE #channel, name, e.g. CREATE #1, \"TEST.DAT\"",
                        ));
                    }
                    let name = self.expr()?;
                    return Ok(Stmt::Open { chan, mode: 3, name });
                }
                let name = self.expr()?;
                if self.ident() == Some("AS") {
                    let chan = self.as_channel()?;
                    return Ok(Stmt::Open { chan, mode: 3, name });
                }
                Err(String::from(
                    "CREATE name AS channel, e.g. CREATE \"TEST.DAT\" AS 1",
                ))
            }
            Some("CLOSE") => {
                self.pos += 1;
                let mut chans = Vec::new();
                // Bare CLOSE closes every channel.
                if matches!(self.peek(), None | Some(&Tok::Sym(':')))
                    || self.ident() == Some("ELSE")
                {
                    return Ok(Stmt::Close(chans));
                }
                loop {
                    let _ = self.sym('#');
                    chans.push(self.expr()?);
                    if !self.sym(',') {
                        break;
                    }
                }
                Ok(Stmt::Close(chans))
            }
            Some("DELETE") => {
                self.pos += 1;
                let mut targets = Vec::new();
                loop {
                    if self.sym('#') {
                        targets.push(DeleteTarget::Chan(self.expr()?));
                    } else {
                        let e = self.expr()?;
                        if is_string_expr(&e) {
                            targets.push(DeleteTarget::Name(e));
                        } else {
                            targets.push(DeleteTarget::Chan(e));
                        }
                    }
                    if !self.sym(',') {
                        break;
                    }
                }
                Ok(Stmt::Delete(targets))
            }
            Some("DATA") => {
                // Normally handled raw in parse_program (unquoted
                // strings); this token form covers direct mode.
                self.pos += 1;
                let mut vals = Vec::new();
                loop {
                    match self.next() {
                        Some(Tok::Num(n)) => vals.push(Value::Num(n)),
                        Some(Tok::Str(s)) => vals.push(Value::Str(s)),
                        Some(Tok::Sym('-')) => match self.next() {
                            Some(Tok::Num(n)) => vals.push(Value::Num(-n)),
                            _ => return Err(String::from("bad DATA value")),
                        },
                        Some(Tok::Ident(s)) => vals.push(Value::Str(s)),
                        _ => return Err(String::from("bad DATA value")),
                    }
                    if !self.sym(',') {
                        break;
                    }
                }
                Ok(Stmt::Data(vals))
            }
            Some("READ") => {
                self.pos += 1;
                if self.sym('#') {
                    let (chan, record, _comma_form) = self.file_head()?;
                    let vars = self.var_list()?;
                    return Ok(Stmt::Read { chan: Some(chan), record, vars });
                }
                let vars = self.var_list()?;
                Ok(Stmt::Read { chan: None, record: None, vars })
            }
            Some("RESTORE") => {
                self.pos += 1;
                Ok(Stmt::Restore)
            }
            Some("COLOR") => {
                self.pos += 1;
                let fg = self.expr()?;
                let bg = if self.sym(',') { Some(self.expr()?) } else { None };
                Ok(Stmt::Color(fg, bg))
            }
            Some("FONT") => {
                self.pos += 1;
                Ok(Stmt::Font(self.expr()?))
            }
            Some("CLS") => {
                self.pos += 1;
                Ok(Stmt::Cls)
            }
            Some("RANDOMIZE") => {
                self.pos += 1;
                let seed = match self.peek() {
                    None | Some(Tok::Sym(':')) => None,
                    Some(Tok::Ident(k)) if k == "ELSE" => None,
                    _ => Some(self.expr()?),
                };
                Ok(Stmt::Randomize(seed))
            }
            Some("OUT") => {
                self.pos += 1;
                let port = self.expr()?;
                self.expect_sym(',')?;
                let data = self.expr()?;
                Ok(Stmt::Out(port, data))
            }
            Some("END") | Some("STOP") | Some("SYSTEM") => {
                self.pos += 1;
                Ok(Stmt::End)
            }
            Some("POKE") => Err(String::from(
                "POKE is not part of CPM64 BASIC; use BDOS(fn, arg)",
            )),
            _ => {
                if self.peek() == Some(&Tok::Sym('?')) {
                    // ? is the old PRINT abbreviation.
                    self.pos += 1;
                    if self.sym('#') {
                        let (chan, record, _comma_form) = self.file_head()?;
                        let items = self.print_items()?;
                        return Ok(Stmt::Print { chan: Some(chan), record, items });
                    }
                    return Ok(Stmt::Print {
                        chan: None,
                        record: None,
                        items: self.print_items()?,
                    });
                }
                // Assignment without LET.
                let v = self.var_ref()?;
                self.expect_sym('=')?;
                Ok(Stmt::Let(v, self.expr()?))
            }
        }
    }

    fn stmt_list_until_else(&mut self) -> Result<Vec<Stmt>, String> {
        let mut out = Vec::new();
        loop {
            match self.peek() {
                None => break,
                Some(Tok::Ident(k)) if k == "ELSE" => break,
                Some(Tok::Sym(':')) => {
                    self.pos += 1;
                    continue;
                }
                _ => out.push(self.stmt()?),
            }
        }
        Ok(out)
    }
}

fn is_string_expr(e: &Expr) -> bool {
    match e {
        Expr::Str(_) => true,
        Expr::Var(n) | Expr::Arr(n, _) => n.ends_with('$'),
        Expr::Func(n, _) => n.ends_with('$'),
        Expr::Bin("+", l, r) => is_string_expr(l) || is_string_expr(r),
        _ => false,
    }
}

pub fn is_function(name: &str) -> bool {
    matches!(
        name,
        "ABS" | "INT" | "SGN" | "SQR" | "RND" | "LEN" | "VAL" | "STR$" | "CHR$"
            | "ASC" | "LEFT$" | "RIGHT$" | "MID$" | "INSTR" | "UPPER$" | "LOWER$"
            | "EOF" | "BDOS" | "SIN" | "COS" | "ATN" | "EXP" | "LOG" | "TAN"
            | "COSH" | "SINH" | "FRE" | "POS" | "TAB" | "INP"
    )
}

/// Functions written without parentheses in classic BASIC-E.
fn is_bare_function(name: &str) -> bool {
    matches!(name, "RND" | "FRE" | "POS")
}

/// Find a word (REM, REMARK, DATA) outside string constants, at a
/// statement boundary. Returns the byte index where it starts.
fn find_word(body: &str, words: &[&str]) -> Option<usize> {
    let b = body.as_bytes();
    let mut i = 0;
    let mut in_string = false;
    while i < b.len() {
        match b[i] {
            b'"' => {
                if in_string && i + 1 < b.len() && b[i + 1] == b'"' {
                    i += 1;
                } else {
                    in_string = !in_string;
                }
            }
            _ if !in_string => {
                let boundary_before = i == 0
                    || matches!(b[i - 1], b' ' | b'\t' | b':' | b';');
                if boundary_before {
                    for w in words {
                        let end = i + w.len();
                        if end <= b.len()
                            && body[i..end].eq_ignore_ascii_case(w)
                            && (end == b.len()
                                || matches!(b[end], b' ' | b'\t' | b':' | b';'))
                        {
                            return Some(i);
                        }
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Parse the raw tail of a DATA statement. Classic DATA constants
/// are not syntax-checked: strings may be quoted or bare (bare
/// strings run to the next comma, spaces and all).
fn parse_data_tail(tail: &str) -> Vec<Value> {
    let mut vals = Vec::new();
    let b = tail.as_bytes();
    let mut i = 0;
    loop {
        // One field, respecting quotes.
        let start = i;
        let mut in_string = false;
        while i < b.len() {
            match b[i] {
                b'"' => {
                    if in_string && i + 1 < b.len() && b[i + 1] == b'"' {
                        i += 1;
                    } else {
                        in_string = !in_string;
                    }
                }
                b',' if !in_string => break,
                _ => {}
            }
            i += 1;
        }
        let field = tail[start..i].trim();
        if field.len() >= 2 && field.starts_with('"') && field.ends_with('"') {
            vals.push(Value::Str(field[1..field.len() - 1].replace("\"\"", "\"")));
        } else if let Some(n) = parse_number(field) {
            // A number only if the whole field is numeric.
            let numeric = field
                .chars()
                .all(|c| c.is_ascii_digit() || matches!(c, '.' | 'E' | 'e' | '+' | '-'));
            if numeric {
                vals.push(Value::Num(n));
            } else {
                vals.push(Value::Str(String::from(field)));
            }
        } else {
            vals.push(Value::Str(String::from(field)));
        }
        if i >= b.len() {
            break;
        }
        i += 1; // the comma
        if i >= b.len() {
            vals.push(Value::Str(String::new()));
            break;
        }
    }
    vals
}

/// Parse a whole program. Numbered lines keep their numbers as
/// labels; execution order is the written order (classic BASIC-E
/// numbers need not ascend). Unnumbered lines are given unused
/// numbers. Errors name the line.
pub fn parse_program(source: &str) -> Result<Vec<LineAst>, String> {
    let logical = logical_lines(source);
    // Labels the program itself uses, so synthetic numbers for
    // unnumbered lines never collide with them.
    let mut used: Vec<u32> = Vec::new();
    for raw in &logical {
        let t = raw.trim();
        let digits: usize = t.chars().take_while(|c| c.is_ascii_digit()).count();
        if digits > 0 {
            if let Ok(n) = t[..digits].parse::<u32>() {
                used.push(n);
            }
        }
    }
    let mut lines = Vec::new();
    let mut next = 10u32;
    for raw in &logical {
        let text = raw.trim();
        if text.is_empty() {
            continue;
        }
        let digits: usize = text.chars().take_while(|c| c.is_ascii_digit()).count();
        let (number, body) = if digits > 0 {
            let n: u32 = text[..digits]
                .parse()
                .map_err(|_| format!("line number too large: {}", &text[..digits]))?;
            (n, text[digits..].trim())
        } else {
            while used.contains(&next) {
                next += 10;
            }
            let n = next;
            used.push(n);
            next += 10;
            (n, text)
        };
        if body.is_empty() {
            continue;
        }
        if lines.iter().any(|l: &LineAst| l.number == number) && digits > 0 {
            return Err(format!("line {number}: duplicate line number"));
        }
        // REM / REMARK: the rest of the line is a remark, any text
        // at all, with or without a colon before it.
        let mut body_owned;
        let mut body = body;
        if let Some(at) = find_word(body, &["REMARK", "REM"]) {
            // Not when REM is a variable being assigned (REM=...):
            // find_word requires a boundary after the word, and =
            // is not one, so that case never reaches here.
            body_owned = String::from(body[..at].trim_end());
            if !body_owned.is_empty() && !body_owned.ends_with(':') {
                body_owned.push(':');
            }
            body_owned.push_str("REM");
            body = &body_owned;
        }
        // DATA: raw tail, unquoted strings and all.
        let mut data_stmt: Option<Stmt> = None;
        let mut body_owned2;
        if let Some(at) = find_word(body, &["DATA"]) {
            let tail = body[at + 4..].trim();
            data_stmt = Some(Stmt::Data(parse_data_tail(tail)));
            body_owned2 = String::from(body[..at].trim_end());
            if body_owned2.ends_with(':') {
                body_owned2.pop();
            }
            body = &body_owned2;
        }
        let mut stmts = if body.trim().is_empty() {
            Vec::new()
        } else {
            let toks = lex(body).map_err(|e| format!("line {number}: {e}"))?;
            let mut p = P { toks, pos: 0 };
            let stmts = p
                .stmt_list_until_else()
                .map_err(|e| format!("line {number}: {e}"))?;
            if p.pos < p.toks.len() {
                return Err(format!("line {number}: unexpected extra text"));
            }
            stmts
        };
        if let Some(d) = data_stmt {
            stmts.push(d);
        }
        lines.push(LineAst { number, stmts });
    }
    Ok(lines)
}
