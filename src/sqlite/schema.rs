//! The schema: `sqlite_schema` rows and a recogniser for `CREATE TABLE`.
//!
//! SQLite "Database File Format" §2.6 "Storage Of The SQL Database Schema": page 1 is the root of the table
//! `sqlite_schema(type, name, tbl_name, rootpage, sql)`. The column list comes from the `sql` text as
//! SQLite's "CREATE TABLE" page (`lang_createtable.html`) defines it: column definitions (name, declared type, constraints such as
//! `PRIMARY KEY`, `DEFAULT`, `GENERATED ALWAYS AS`) and table constraints (`PRIMARY KEY (…)`, `UNIQUE`,
//! `CHECK`, `FOREIGN KEY`), then `WITHOUT ROWID` and `STRICT`. Section "ROWID and the INTEGER PRIMARY KEY": a
//! column of declared type `INTEGER` that is the sole primary key aliases the rowid, unless declared
//! `INTEGER PRIMARY KEY DESC` in the column definition.
//!
//! This is a recogniser, not a SQL parser: one pass over the tokens with a nesting counter, no recursion, so
//! its time is linear in the text. Anything it does not recognise makes the table unreadable with a reason;
//! the schema itself still opens.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use super::record::Affinity;
use crate::value::OwnedValue;

/// What a schema entry is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableKind {
    /// An ordinary table with a B-tree.
    Table,
    /// A virtual table (an R-tree index among them); its rows live in shadow tables.
    Virtual,
    /// A view.
    View,
}

/// A column default, as far as geopkg can evaluate it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Default {
    Literal(OwnedValue),
    /// An expression or a time function: rows that need it cannot be completed.
    Unsupported,
}

/// How a column compares text (`lang_datatype3` §7.1): the built-in collating sequences.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Collation {
    /// Byte-wise.
    Binary,
    /// Byte-wise after folding ASCII upper case to lower case.
    NoCase,
    /// Byte-wise, ignoring trailing spaces.
    RTrim,
    /// A collating sequence an application registered: compared byte-wise when reading, never written to an
    /// index.
    Other,
}

impl Collation {
    fn named(name: &str) -> Self {
        if name.eq_ignore_ascii_case("BINARY") {
            Self::Binary
        } else if name.eq_ignore_ascii_case("NOCASE") {
            Self::NoCase
        } else if name.eq_ignore_ascii_case("RTRIM") {
            Self::RTrim
        } else {
            Self::Other
        }
    }
}

/// One column of an index or key constraint: the column, its collation when one is named there, and
/// whether it sorts descending.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct KeyPart {
    pub(crate) column: usize,
    pub(crate) collation: Option<Collation>,
    pub(crate) desc: bool,
}

/// A PRIMARY KEY or UNIQUE constraint of a table: each one that is not the rowid has an automatic index
/// (`lang_createtable` "The PRIMARY KEY", "UNIQUE constraints").
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Unique {
    pub(crate) parts: Vec<KeyPart>,
    pub(crate) primary: bool,
}

/// A FOREIGN KEY constraint (`foreignkeys.html` §3): child columns of this table naming a parent table's key;
/// no parent columns means the parent's primary key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ForeignKey {
    pub(crate) columns: Vec<usize>,
    pub(crate) parent: String,
    pub(crate) parent_columns: Vec<String>,
}

/// A column of a table.
#[derive(Clone, Debug, PartialEq)]
pub struct Column {
    pub(crate) name: String,
    pub(crate) declared: String,
    pub(crate) affinity: Affinity,
    pub(crate) default: Default,
    pub(crate) generated: bool,
    pub(crate) not_null: bool,
    pub(crate) collation: Collation,
}

impl Column {
    /// The column name as declared.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The declared type, as written (`""` when none).
    pub fn declared_type(&self) -> &str {
        &self.declared
    }

    /// The affinity the declared type gives ("Datatypes In SQLite" §3.1).
    pub fn affinity(&self) -> Affinity {
        self.affinity
    }
}

/// What the recogniser found in a `CREATE TABLE` statement.
#[derive(Debug, Default)]
#[allow(clippy::struct_excessive_bools)] // independent facts about one statement
pub(crate) struct Parsed {
    pub(crate) columns: Vec<Column>,
    pub(crate) primary_key: Vec<usize>,
    pub(crate) rowid_alias: Option<usize>,
    pub(crate) without_rowid: bool,
    pub(crate) virtual_module: Option<String>,
    /// The arguments of a virtual table's module, as written (`USING rtree(id, minx, …)`).
    pub(crate) virtual_args: Vec<String>,
    pub(crate) foreign_keys: Vec<ForeignKey>,
    /// A CHECK constraint is declared: SQLite evaluates it on every write.
    pub(crate) check: bool,
    /// `PRIMARY KEY` and `UNIQUE` constraints in the order they appear, which is the order of their
    /// automatic indexes `sqlite_autoindex_<table>_<n>` (observed).
    pub(crate) uniques: Vec<Unique>,
    /// `AUTOINCREMENT`: new rowids also pass the largest in `sqlite_sequence` (autoinc.html §3).
    pub(crate) autoincrement: bool,
    /// An `ON CONFLICT` clause other than `ABORT` or `FAIL`: a write that breaks the constraint does something
    /// else than fail (SQL "ON CONFLICT clause").
    pub(crate) on_conflict: bool,
}

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Word(String),
    Quoted(String),
    Str(String),
    Blob(String),
    Num(String),
    Punct(char),
}

impl Tok {
    fn is(&self, kw: &str) -> bool {
        matches!(self, Tok::Word(w) if w.eq_ignore_ascii_case(kw))
    }

    fn name(&self) -> Option<String> {
        match self {
            Tok::Word(w) | Tok::Quoted(w) | Tok::Str(w) => Some(w.clone()),
            _ => None,
        }
    }
}

/// Splits SQL text into tokens; comments are dropped. As SQLite reads SQL, only ASCII whitespace separates
/// tokens, every non-ASCII character belongs to a word, and any other character outside the operators and
/// punctuation of SQL ("SQL Language Expressions", `lang_expr.html`) is an unrecognized token: `None`.
fn tokens(sql: &str) -> Option<Vec<Tok>> {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '$' || !c.is_ascii();
    let mut out = Vec::new();
    let mut it = sql.char_indices().peekable();
    while let Some((i, c)) = it.next() {
        match c {
            c if c.is_ascii_whitespace() => {}
            '-' if it.peek().is_some_and(|&(_, n)| n == '-') => {
                for (_, n) in it.by_ref() {
                    if n == '\n' {
                        break;
                    }
                }
            }
            '/' if it.peek().is_some_and(|&(_, n)| n == '*') => {
                it.next();
                let mut star = false;
                for (_, n) in it.by_ref() {
                    if star && n == '/' {
                        break;
                    }
                    star = n == '*';
                }
            }
            '"' | '`' | '[' | '\'' => {
                let close = if c == '[' { ']' } else { c };
                let mut s = String::new();
                while let Some((_, n)) = it.next() {
                    if n == close {
                        // A doubled quote is a quote, except for [ ].
                        if close != ']' && it.peek().is_some_and(|&(_, m)| m == close) {
                            it.next();
                            s.push(close);
                            continue;
                        }
                        break;
                    }
                    s.push(n);
                }
                out.push(if c == '\'' { Tok::Str(s) } else { Tok::Quoted(s) });
            }
            'x' | 'X' if it.peek().is_some_and(|&(_, n)| n == '\'') => {
                it.next();
                let mut s = String::new();
                for (_, n) in it.by_ref() {
                    if n == '\'' {
                        break;
                    }
                    s.push(n);
                }
                out.push(Tok::Blob(s));
            }
            c if c.is_ascii_digit() || (c == '.' && it.peek().is_some_and(|&(_, n)| n.is_ascii_digit())) => {
                let mut end = i + c.len_utf8();
                while let Some(&(j, n)) = it.peek() {
                    let exp_sign = (n == '+' || n == '-')
                        && sql.get(..j).is_some_and(|p| p.ends_with('e') || p.ends_with('E'));
                    if n.is_ascii_alphanumeric() || n == '.' || exp_sign {
                        end = j + n.len_utf8();
                        it.next();
                    } else {
                        break;
                    }
                }
                out.push(Tok::Num(sql.get(i..end).unwrap_or_default().to_string()));
            }
            c if word(c) => {
                let mut end = i + c.len_utf8();
                while let Some(&(j, n)) = it.peek() {
                    if word(n) {
                        end = j + n.len_utf8();
                        it.next();
                    } else {
                        break;
                    }
                }
                out.push(Tok::Word(sql.get(i..end).unwrap_or_default().to_string()));
            }
            c if "-()+*/%=<>!,&~|.;?:@#".contains(c) => out.push(Tok::Punct(c)),
            _ => return None,
        }
    }
    Some(out)
}

/// Keywords that end a column's type and start its constraints.
const CONSTRAINTS: &[&str] = &[
    "CONSTRAINT",
    "PRIMARY",
    "NOT",
    "NULL",
    "UNIQUE",
    "CHECK",
    "DEFAULT",
    "COLLATE",
    "REFERENCES",
    "GENERATED",
    "AS",
];

/// Keywords that start a table constraint.
const TABLE_CONSTRAINTS: &[&str] = &["CONSTRAINT", "PRIMARY", "UNIQUE", "CHECK", "FOREIGN"];

struct Toks {
    t: Vec<Tok>,
    i: usize,
}

impl Toks {
    fn peek(&self) -> Option<&Tok> {
        self.t.get(self.i)
    }

    fn next(&mut self) -> Option<Tok> {
        let t = self.t.get(self.i).cloned();
        self.i += 1;
        t
    }

    fn eat(&mut self, kw: &str) -> bool {
        if self.peek().is_some_and(|t| t.is(kw)) {
            self.i += 1;
            true
        } else {
            false
        }
    }

    fn eat_punct(&mut self, c: char) -> bool {
        if self.peek() == Some(&Tok::Punct(c)) {
            self.i += 1;
            true
        } else {
            false
        }
    }

    /// Skips to the next `,` or `)` at nesting depth 0 (not consumed); `(…)` groups are skipped with a counter.
    fn skip_to_separator(&mut self) {
        let mut depth = 0usize;
        while let Some(t) = self.peek() {
            match t {
                Tok::Punct('(') => depth += 1,
                Tok::Punct(')' | ',') if depth == 0 => return,
                Tok::Punct(')') => depth -= 1,
                _ => {}
            }
            self.i += 1;
        }
    }

    /// Consumes the keyword `k`; `None` when the next token is another.
    fn expect(&mut self, k: &str) -> Option<()> {
        self.eat(k).then_some(())
    }

    /// Consumes a parenthesised group; `None` when none starts here.
    fn group(&mut self) -> Option<()> {
        if !self.peek().is_some_and(|t| matches!(t, Tok::Punct('('))) {
            return None;
        }
        self.skip_group();
        Some(())
    }

    /// Skips a balanced `(…)` group if one starts here.
    fn skip_group(&mut self) {
        if !self.eat_punct('(') {
            return;
        }
        let mut depth = 1usize;
        while let Some(t) = self.next() {
            match t {
                Tok::Punct('(') => depth += 1,
                Tok::Punct(')') => {
                    depth -= 1;
                    if depth == 0 {
                        return;
                    }
                }
                _ => {}
            }
        }
    }
}

/// A literal default, or `Unsupported`.
fn default(t: &mut Toks) -> Default {
    let negative = t.eat_punct('-');
    if !negative {
        t.eat_punct('+');
    }
    let lit = match t.next() {
        Some(Tok::Num(n)) => number(&n, negative),
        Some(Tok::Str(s)) if !negative => Some(OwnedValue::Text(s.into_bytes())),
        Some(Tok::Blob(h)) if !negative => hex(&h).map(OwnedValue::Blob),
        Some(Tok::Word(w)) if !negative && w.eq_ignore_ascii_case("NULL") => Some(OwnedValue::Null),
        Some(Tok::Word(w)) if !negative && w.eq_ignore_ascii_case("TRUE") => Some(OwnedValue::Integer(1)),
        Some(Tok::Word(w)) if !negative && w.eq_ignore_ascii_case("FALSE") => Some(OwnedValue::Integer(0)),
        Some(Tok::Punct('(')) => {
            t.i -= 1;
            t.skip_group();
            None
        }
        _ => None,
    };
    lit.map_or(Default::Unsupported, Default::Literal)
}

fn number(n: &str, negative: bool) -> Option<OwnedValue> {
    let hexa = n.strip_prefix("0x").or_else(|| n.strip_prefix("0X"));
    if let Some(h) = hexa {
        let v = u64::from_str_radix(h, 16).ok()?;
        #[allow(clippy::cast_possible_wrap)] // SQLite reads hex literals as 64-bit two's complement
        let v = v as i64;
        return Some(OwnedValue::Integer(if negative { v.wrapping_neg() } else { v }));
    }
    if let Ok(v) = n.parse::<i64>() {
        return Some(OwnedValue::Integer(if negative { v.wrapping_neg() } else { v }));
    }
    let v = n.parse::<f64>().ok()?;
    Some(OwnedValue::Real(if negative { -v } else { v }))
}

fn hex(h: &str) -> Option<Vec<u8>> {
    if h.len() % 2 != 0 {
        return None;
    }
    (0..h.len()).step_by(2).map(|i| u8::from_str_radix(h.get(i..i + 2)?, 16).ok()).collect()
}

/// Recognises a `CREATE TABLE` or `CREATE VIRTUAL TABLE` statement; `None` when it is neither or is cut off.
pub(crate) fn parse(sql: &str) -> Option<Parsed> {
    let mut t = Toks { t: tokens(sql)?, i: 0 };
    if !t.eat("CREATE") {
        return None;
    }
    let _ = t.eat("TEMP") || t.eat("TEMPORARY");
    if t.eat("VIRTUAL") {
        return virtual_table(&mut t);
    }
    if !t.eat("TABLE") {
        return None;
    }
    skip_name(&mut t);
    if !t.eat_punct('(') {
        return None; // CREATE TABLE … AS SELECT: columns are not declared
    }
    let mut p = Parsed::default();
    let mut desc_alias = false;
    let mut column_pk: Option<usize> = None;
    loop {
        let first = t.peek()?.clone();
        if TABLE_CONSTRAINTS.iter().any(|k| first.is(k)) {
            table_constraint(&mut t, &mut p)?;
        } else {
            let name = t.next()?.name()?;
            // The type: names, then at most one size such as VARCHAR(80), which is part of the type text
            // (lang_createtable.html, "type-name").
            let mut declared: Vec<String> = Vec::new();
            while let Some(tok) = t.peek() {
                if matches!(tok, Tok::Punct(',' | ')'))
                    || CONSTRAINTS.iter().chain(TABLE_CONSTRAINTS).any(|k| tok.is(k))
                {
                    break;
                }
                match t.next()? {
                    Tok::Word(w) | Tok::Quoted(w) | Tok::Str(w) => declared.push(w),
                    Tok::Punct('(') if !declared.is_empty() => {
                        t.i -= 1;
                        let start = t.i;
                        t.skip_group();
                        let inner: Vec<String> =
                            t.t.get(start..t.i).unwrap_or_default().iter().map(text).collect();
                        if let Some(last) = declared.last_mut() {
                            last.push_str(&inner.concat());
                        }
                        break;
                    }
                    _ => return None,
                }
            }
            let declared = declared.join(" ");
            let index = p.columns.len();
            let mut col = Column {
                affinity: Affinity::of(&declared),
                declared,
                name,
                default: Default::Literal(OwnedValue::Null),
                generated: false,
                not_null: false,
                collation: Collation::Binary,
            };
            column_constraints(&mut t, &mut col, &mut p, index, &mut column_pk, &mut desc_alias)?;
            p.columns.push(col);
        }
        match t.next()? {
            Tok::Punct(',') => {}
            Tok::Punct(')') => break,
            _ => return None,
        }
    }
    let words: Vec<&Tok> = t.t.iter().collect();
    p.autoincrement = words.iter().any(|w| w.is("AUTOINCREMENT"));
    p.on_conflict = words.windows(2).any(|w| match w {
        [a, b] => a.is("CONFLICT") && !b.is("ABORT") && !b.is("FAIL"),
        _ => false,
    });
    // Table options: WITHOUT ROWID, STRICT.
    while let Some(tok) = t.next() {
        if tok.is("WITHOUT") && t.eat("ROWID") {
            p.without_rowid = true;
        }
    }
    let alias = match p.primary_key.as_slice() {
        [c] => p.columns.get(*c).filter(|col| col.declared.eq_ignore_ascii_case("INTEGER")).map(|_| *c),
        _ => None,
    };
    let desc_in_column = desc_alias && column_pk.is_some() && column_pk == alias;
    p.rowid_alias = alias.filter(|_| !p.without_rowid && !desc_in_column);
    if p.rowid_alias.is_some() {
        // The rowid is the key: no automatic index for it.
        p.uniques.retain(|u| !u.primary);
    }
    Some(p)
}

/// The constraints of a column, as the `column-constraint` syntax of SQL "CREATE TABLE" (`lang_createtable.html`)
/// has them; `None` when a word fits none of them, which SQLite refuses as a syntax error.
fn column_constraints(
    t: &mut Toks,
    col: &mut Column,
    p: &mut Parsed,
    index: usize,
    column_pk: &mut Option<usize>,
    desc_alias: &mut bool,
) -> Option<()> {
    while let Some(tok) = t.peek() {
        if matches!(tok, Tok::Punct(',' | ')')) {
            break;
        }
        if t.eat("CONSTRAINT") {
            t.next()?.name()?;
        } else if t.eat("PRIMARY") {
            t.expect("KEY")?;
            let desc = t.eat("DESC");
            t.eat("ASC");
            conflict(t)?;
            t.eat("AUTOINCREMENT");
            *column_pk = Some(index);
            p.primary_key = alloc::vec![index];
            p.uniques.push(Unique {
                parts: alloc::vec![KeyPart { column: index, collation: None, desc: false }],
                primary: true,
            });
            *desc_alias = desc;
        } else if t.eat("UNIQUE") {
            conflict(t)?;
            p.uniques.push(Unique {
                parts: alloc::vec![KeyPart { column: index, collation: None, desc: false }],
                primary: false,
            });
        } else if t.eat("CHECK") {
            t.group()?;
            p.check = true;
        } else if t.eat("DEFAULT") {
            col.default = default(t);
        } else if t.eat("NOT") {
            t.expect("NULL")?;
            conflict(t)?;
            col.not_null = true;
        } else if t.eat("NULL") {
            conflict(t)?;
        } else if t.eat("COLLATE") {
            col.collation = Collation::named(&t.next()?.name()?);
        } else if t.eat("REFERENCES") {
            let (parent, parent_columns) = references(t)?;
            p.foreign_keys.push(ForeignKey { columns: alloc::vec![index], parent, parent_columns });
        } else if t.eat("GENERATED") || t.peek().is_some_and(|k| k.is("AS")) {
            t.eat("ALWAYS");
            t.expect("AS")?;
            t.group()?;
            let _ = t.eat("STORED") || t.eat("VIRTUAL");
            col.generated = true;
        } else {
            return None;
        }
    }
    Some(())
}

/// `[ON CONFLICT ROLLBACK | ABORT | FAIL | IGNORE | REPLACE]`
fn conflict(t: &mut Toks) -> Option<()> {
    if t.eat("ON") {
        t.expect("CONFLICT")?;
        ["ROLLBACK", "ABORT", "FAIL", "IGNORE", "REPLACE"].iter().any(|k| t.eat(k)).then_some(())?;
    }
    Some(())
}

fn text(t: &Tok) -> String {
    match t {
        Tok::Word(s) | Tok::Quoted(s) | Tok::Num(s) => s.clone(),
        Tok::Str(s) => alloc::format!("'{s}'"),
        Tok::Blob(s) => alloc::format!("x'{s}'"),
        Tok::Punct(c) => c.to_string(),
    }
}

/// What a `CREATE TABLE`, `INDEX`, `VIEW` or `TRIGGER` statement creates (`"table"`, `"index"`, `"view"` or
/// `"trigger"`, the `sqlite_schema.type` values of the SQLite file format, section 2.6) and the name it gives,
/// without a schema prefix; `None` when the statement does not start as one.
pub(crate) fn created(sql: &str) -> Option<(&'static str, String)> {
    let mut t = Toks { t: tokens(sql)?, i: 0 };
    t.expect("CREATE")?;
    let _ = t.eat("TEMP") || t.eat("TEMPORARY");
    let _ = t.eat("UNIQUE") || t.eat("VIRTUAL");
    let kind = [("TABLE", "table"), ("INDEX", "index"), ("VIEW", "view"), ("TRIGGER", "trigger")]
        .into_iter()
        .find_map(|(k, kind)| t.eat(k).then_some(kind))?;
    if t.eat("IF") {
        t.expect("NOT")?;
        t.expect("EXISTS")?;
    }
    let mut name = t.next()?.name()?;
    if t.eat_punct('.') {
        name = t.next()?.name()?;
    }
    Some((kind, name))
}

/// The table a `CREATE TRIGGER` statement's `ON` clause names, without a schema prefix ("CREATE TRIGGER",
/// `lang_createtrigger.html`); `None` when the statement has none. `ON` is a keyword, so its first appearance
/// as a word is the clause.
pub(crate) fn trigger_table(sql: &str) -> Option<String> {
    let mut t = Toks { t: tokens(sql)?, i: 0 };
    while !t.eat("ON") {
        t.next()?;
    }
    let mut name = t.next()?.name()?;
    if t.eat_punct('.') {
        name = t.next()?.name()?;
    }
    Some(name)
}

/// Skips `[IF NOT EXISTS] [schema.]name`.
fn skip_name(t: &mut Toks) {
    if t.eat("IF") {
        t.eat("NOT");
        t.eat("EXISTS");
    }
    t.next();
    if t.eat_punct('.') {
        t.next();
    }
}

/// A table constraint, as the `table-constraint` syntax of SQL "CREATE TABLE" has it; `None` when it does not
/// fit, or names a column the table does not have, which SQLite refuses.
fn table_constraint(t: &mut Toks, p: &mut Parsed) -> Option<()> {
    if t.eat("CONSTRAINT") {
        t.next()?.name()?;
    }
    if t.eat("PRIMARY") {
        t.expect("KEY")?;
        let parts = key_list(t, &p.columns)?;
        conflict(t)?;
        p.primary_key = parts.iter().map(|k| k.column).collect();
        p.uniques.push(Unique { parts, primary: true });
    } else if t.eat("UNIQUE") {
        let parts = key_list(t, &p.columns)?;
        conflict(t)?;
        p.uniques.push(Unique { parts, primary: false });
    } else if t.eat("CHECK") {
        t.group()?;
        p.check = true;
    } else if t.eat("FOREIGN") {
        t.expect("KEY")?;
        let columns = key_list(t, &p.columns)?.iter().map(|k| k.column).collect();
        t.expect("REFERENCES")?;
        let (parent, parent_columns) = references(t)?;
        p.foreign_keys.push(ForeignKey { columns, parent, parent_columns });
    } else {
        return None;
    }
    t.peek().is_some_and(|k| matches!(k, Tok::Punct(',' | ')'))).then_some(())
}

/// `CREATE VIRTUAL TABLE name USING module(args)`: the module and its arguments, each as its tokens joined by
/// spaces (SQL "CREATE VIRTUAL TABLE", `lang_createvtab.html`).
fn virtual_table(t: &mut Toks) -> Option<Parsed> {
    t.expect("TABLE")?;
    skip_name(t);
    t.expect("USING")?;
    let module = t.next()?.name()?;
    let mut args = Vec::new();
    if t.eat_punct('(') {
        let mut arg = String::new();
        let mut depth = 0usize;
        loop {
            let tok = t.next()?;
            match tok {
                Tok::Punct(')') if depth == 0 => break,
                Tok::Punct(',') if depth == 0 => {
                    args.push(core::mem::take(&mut arg));
                    continue;
                }
                Tok::Punct('(') => depth += 1,
                Tok::Punct(')') => depth -= 1,
                _ => {}
            }
            if !arg.is_empty() {
                arg.push(' ');
            }
            arg.push_str(&text(&tok));
        }
        if !arg.is_empty() {
            args.push(arg);
        }
    }
    // The statement ends here ("CREATE VIRTUAL TABLE", lang_createvtab.html).
    if t.peek().is_some_and(|x| *x != Tok::Punct(';')) {
        return None;
    }
    Some(Parsed { virtual_module: Some(module), virtual_args: args, ..Parsed::default() })
}

/// `parent [(column, …)]` after REFERENCES, then the clauses of the `foreign-key-clause` syntax (ON DELETE or
/// UPDATE and an action, MATCH, [NOT] DEFERRABLE [INITIALLY DEFERRED | IMMEDIATE]), which are read and dropped.
fn references(t: &mut Toks) -> Option<(String, Vec<String>)> {
    let parent = t.next()?.name()?;
    let mut columns = Vec::new();
    if t.eat_punct('(') {
        loop {
            columns.push(t.next()?.name()?);
            match t.next()? {
                Tok::Punct(',') => {}
                Tok::Punct(')') => break,
                _ => return None,
            }
        }
    }
    loop {
        if t.eat("ON") {
            if !t.eat("DELETE") {
                t.expect("UPDATE")?;
            }
            if t.eat("SET") {
                if !t.eat("NULL") {
                    t.expect("DEFAULT")?;
                }
            } else if t.eat("NO") {
                t.expect("ACTION")?;
            } else if !(t.eat("CASCADE") || t.eat("RESTRICT")) {
                return None;
            }
        } else if t.eat("MATCH") {
            t.next()?.name()?;
        } else if t.peek().is_some_and(|k| k.is("DEFERRABLE"))
            || t.peek().is_some_and(|k| k.is("NOT")) && t.t.get(t.i + 1).is_some_and(|k| k.is("DEFERRABLE"))
        {
            t.eat("NOT");
            t.eat("DEFERRABLE");
            if t.eat("INITIALLY") && !t.eat("DEFERRED") {
                t.expect("IMMEDIATE")?;
            }
        } else {
            return Some((parent, columns));
        }
    }
}

/// `( name [COLLATE c] [ASC|DESC], … )` naming columns of `columns`; `None` when an entry is an expression or
/// names no column. The closing parenthesis is consumed.
fn key_list(t: &mut Toks, columns: &[Column]) -> Option<Vec<KeyPart>> {
    if !t.eat_punct('(') {
        return None;
    }
    let mut parts = Vec::new();
    let mut ok = true;
    loop {
        let name = t.next()?.name();
        let column = name.and_then(|n| columns.iter().position(|c| c.name.eq_ignore_ascii_case(&n)));
        let mut part = KeyPart { column: column.unwrap_or(0), collation: None, desc: false };
        ok &= column.is_some();
        loop {
            match t.peek()? {
                Tok::Punct(',' | ')') => break,
                tok if tok.is("COLLATE") => {
                    t.next();
                    part.collation = Some(Collation::named(&t.next()?.name().unwrap_or_default()));
                }
                tok if tok.is("DESC") => {
                    t.next();
                    part.desc = true;
                }
                tok if tok.is("ASC") => {
                    t.next();
                }
                _ => {
                    ok = false;
                    t.skip_to_separator();
                }
            }
        }
        parts.push(part);
        if t.next()? == Tok::Punct(')') {
            break;
        }
    }
    ok.then_some(parts)
}

/// What the recogniser found in a `CREATE INDEX` statement (`lang_createindex`).
#[derive(Debug)]
pub(crate) struct ParsedIndex {
    pub(crate) unique: bool,
    /// Column names with their collation and order; `None` when an entry is an expression.
    pub(crate) parts: Option<Vec<(String, Option<Collation>, bool)>>,
    /// A WHERE clause: a partial index.
    pub(crate) partial: bool,
}

/// Recognises `CREATE [UNIQUE] INDEX [IF NOT EXISTS] [schema.]name ON table (…) [WHERE …]`.
pub(crate) fn parse_index(sql: &str) -> Option<ParsedIndex> {
    let mut t = Toks { t: tokens(sql)?, i: 0 };
    if !t.eat("CREATE") {
        return None;
    }
    let unique = t.eat("UNIQUE");
    if !t.eat("INDEX") {
        return None;
    }
    skip_name(&mut t);
    if !t.eat("ON") {
        return None;
    }
    // The table comes from `tbl_name` in sqlite_schema (fileformat2 §2.6).
    t.next()?.name()?;
    if !t.eat_punct('(') {
        return None;
    }
    let mut parts = Some(Vec::new());
    loop {
        let name = t.next()?.name();
        let mut entry = (name.clone().unwrap_or_default(), None, false);
        let mut plain = name.is_some();
        loop {
            match t.peek()? {
                Tok::Punct(',' | ')') => break,
                tok if tok.is("COLLATE") => {
                    t.next();
                    entry.1 = Some(Collation::named(&t.next()?.name().unwrap_or_default()));
                }
                tok if tok.is("DESC") => {
                    t.next();
                    entry.2 = true;
                }
                tok if tok.is("ASC") => {
                    t.next();
                }
                _ => {
                    plain = false;
                    t.skip_to_separator();
                }
            }
        }
        match (&mut parts, plain) {
            (Some(list), true) => list.push(entry),
            _ => parts = None,
        }
        if t.next()? == Tok::Punct(')') {
            break;
        }
    }
    let partial = t.eat("WHERE");
    Some(ParsedIndex { unique, parts, partial })
}
