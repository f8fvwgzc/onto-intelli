//! The schema language (`.onto`): a text form of the typed core, that is
//! interfaces, object types and link types (docs/design/TYPED.md section 8).
//!
//! [`parse`] reads one extend layer with a hand-written lexer and a
//! recursive-descent parser. It reports every error it can, each at a line
//! and column, and recovers by skipping to the next declaration.
//! [`render`] prints a schema back: byte-stable, in full (an editable layer)
//! or pruned and compact for agents (marked, and never editable).
//!
//! ```text
//! type ticket implements work_item @closed @unique(tracker, number)
//!   @instruction("Create one per reported problem.")
//! {
//!   tracker: string!
//!   number: int! @range(1..)
//!   labels: [string]
//! }
//!
//! link assigned_to: ticket | task -> person @card(0..1) @inverse(assignee_of)
//! ```

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::{self, Write as _};

use serde::{Deserialize, Serialize};

pub use crate::schema::Layer;
use crate::schema::{
    Card, Cardinality, Category, Dir, InterfaceType, LinkType, ObjectType, PropType, PropertyDef, Schema,
};
use crate::{Error, Result};

/// Largest input [`parse`] reads, in bytes (1 MiB).
pub const MAX_INPUT_BYTES: usize = 1 << 20;

/// Diagnostics [`parse`] reports before it stops with an overflow note.
pub const MAX_DIAGNOSTICS: usize = 100;

/// The start of the line a compact or pruned rendering begins with
/// (`// onto render: compact kinds=issue`). [`parse`] refuses a text that
/// starts with it, also below leading comments: such a rendering is for
/// reading, not an editable layer.
pub const RENDER_MARKER: &str = "// onto render:";

/// Why [`parse`] refuses a text that starts with [`RENDER_MARKER`].
const MARKER_REFUSAL: &str =
    "this is a compact or pruned rendering, not an editable layer: render with format full and no kinds to edit";

// ── diagnostics ──────────────────────────────────────────────────────────

/// One problem [`parse`] found, at a 1-based line and column (columns count
/// characters).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Diagnostic {
    /// The line, from 1 (a line ends at `\n`, `\r\n` or a lone `\r`).
    pub line: usize,
    /// The column, from 1, in characters.
    pub column: usize,
    /// What is wrong, and how to write it instead where that helps.
    pub message: String,
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}: {}", self.line, self.column, self.message)
    }
}

/// Diagnostics as one line for an error message:
/// `origin: 3:7: message; 9:1: message`.
pub fn describe(diags: &[Diagnostic], origin: &str) -> String {
    let all: Vec<String> = diags.iter().map(Diagnostic::to_string).collect();
    format!("{origin}: {}", all.join("; "))
}

/// The diagnostics of one parse: at most [`MAX_DIAGNOSTICS`], then one
/// overflow note, after which nothing more is recorded.
#[derive(Default)]
struct Diags {
    list: Vec<Diagnostic>,
    overflow: bool,
}

impl Diags {
    fn push(&mut self, line: usize, column: usize, message: impl Into<String>) {
        if self.overflow {
            return;
        }
        if self.list.len() >= MAX_DIAGNOSTICS {
            self.overflow = true;
            let message = format!("too many errors: stopped after {MAX_DIAGNOSTICS}");
            self.list.push(Diagnostic { line, column, message });
            return;
        }
        self.list.push(Diagnostic { line, column, message: message.into() });
    }

    /// Has the overflow note been recorded (the parser stops)?
    fn full(&self) -> bool {
        self.overflow
    }

    /// The diagnostics in input order, the overflow note last.
    fn finish(mut self) -> Vec<Diagnostic> {
        let n = self.list.len().min(MAX_DIAGNOSTICS);
        self.list[..n].sort_by_key(|d| (d.line, d.column));
        self.list
    }
}

// ── lexer ────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    /// A bare word: a name, or a keyword where the grammar expects one.
    Ident(String),
    /// A quoted string, its escapes resolved.
    Str(String),
    /// A number as written (`-1.5e3`).
    Num(String),
    /// `@name`.
    Annot(String),
    LBrace,
    RBrace,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Colon,
    Comma,
    Pipe,
    Star,
    Bang,
    DotDot,
    Arrow,
    /// A lexical error, already reported.
    Bad,
    Eof,
}

impl Tok {
    /// The token in an "expected ..., found ..." message.
    fn describe(&self) -> String {
        let fixed = match self {
            Tok::Ident(s) => return format!("'{}'", short(s)),
            Tok::Str(s) => return format!("string {:?}", short(s)),
            Tok::Num(n) => return format!("number {}", short(n)),
            Tok::Annot(a) => return format!("annotation @{}", short(a)),
            Tok::LBrace => "'{'",
            Tok::RBrace => "'}'",
            Tok::LParen => "'('",
            Tok::RParen => "')'",
            Tok::LBracket => "'['",
            Tok::RBracket => "']'",
            Tok::Colon => "':'",
            Tok::Comma => "','",
            Tok::Pipe => "'|'",
            Tok::Star => "'*'",
            Tok::Bang => "'!'",
            Tok::DotDot => "'..'",
            Tok::Arrow => "'->'",
            Tok::Bad => "an invalid token",
            Tok::Eof => "the end of the input",
        };
        fixed.to_string()
    }
}

/// At most 40 characters of `s`, for messages.
fn short(s: &str) -> String {
    match s.char_indices().nth(40) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

/// Text from the input as a message names it: bare when it is a plain name,
/// else quoted with its control characters escaped (as the printer writes
/// names), at most 40 characters. A diagnostic stays on one line whatever
/// the input holds.
fn shown(s: &str) -> String {
    let cut = short(s);
    if is_plain(s) {
        return cut;
    }
    let mut out = String::new();
    push_quoted(&mut out, &cut);
    out
}

#[derive(Clone, Debug)]
struct Token {
    tok: Tok,
    line: usize,
    col: usize,
}

fn is_ident_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}

fn is_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn is_control(c: char) -> bool {
    (c as u32) < 0x20 || c == '\u{7f}'
}

/// Turns the input into tokens one at a time, reporting lexical errors as
/// it goes (each becomes a [`Tok::Bad`]).
struct Lexer<'a> {
    src: &'a str,
    pos: usize,
    line: usize,
    col: usize,
}

impl<'a> Lexer<'a> {
    fn new(src: &'a str) -> Self {
        let pos = if src.starts_with('\u{feff}') { '\u{feff}'.len_utf8() } else { 0 };
        Lexer { src, pos, line: 1, col: 1 }
    }

    fn peek(&self) -> Option<char> {
        self.src[self.pos..].chars().next()
    }

    fn peek_at(&self, n: usize) -> Option<char> {
        self.src[self.pos..].chars().nth(n)
    }

    /// Consume one character. A line ends at `\n`, at `\r\n` (counted at
    /// its `\n`) or at a lone `\r` (classic Mac line breaks).
    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        if c == '\n' || (c == '\r' && self.peek() != Some('\n')) {
            self.line += 1;
            self.col = 1;
        } else {
            self.col += 1;
        }
        Some(c)
    }

    /// Skip whitespace and `//` comments (which end at any line break).
    fn skip_trivia(&mut self) {
        loop {
            match self.peek() {
                Some(' ' | '\t' | '\r' | '\n') => {
                    self.bump();
                }
                Some('/') if self.peek_at(1) == Some('/') => {
                    while self.peek().is_some_and(|c| c != '\n' && c != '\r') {
                        self.bump();
                    }
                }
                _ => return,
            }
        }
    }

    fn next(&mut self, diags: &mut Diags) -> Token {
        self.skip_trivia();
        let (line, col) = (self.line, self.col);
        let tok = match self.peek() {
            None => Tok::Eof,
            Some(c) => self.token(c, line, col, diags),
        };
        Token { tok, line, col }
    }

    fn token(&mut self, c: char, line: usize, col: usize, diags: &mut Diags) -> Tok {
        let single = match c {
            '{' => Some(Tok::LBrace),
            '}' => Some(Tok::RBrace),
            '(' => Some(Tok::LParen),
            ')' => Some(Tok::RParen),
            '[' => Some(Tok::LBracket),
            ']' => Some(Tok::RBracket),
            ':' => Some(Tok::Colon),
            ',' => Some(Tok::Comma),
            '|' => Some(Tok::Pipe),
            '*' => Some(Tok::Star),
            '!' => Some(Tok::Bang),
            _ => None,
        };
        if let Some(tok) = single {
            self.bump();
            return tok;
        }
        let next = self.peek_at(1);
        match c {
            '.' if next == Some('.') => {
                self.bump();
                self.bump();
                Tok::DotDot
            }
            '-' if next == Some('>') => {
                self.bump();
                self.bump();
                Tok::Arrow
            }
            '-' if next.is_some_and(|d| d.is_ascii_digit()) => self.number(line, col, diags),
            '0'..='9' => self.number(line, col, diags),
            '"' => self.string(line, col, diags),
            '\'' => self.literal(line, col, diags),
            '@' => self.annotation(line, col, diags),
            c if is_ident_start(c) => Tok::Ident(self.ident()),
            c => {
                self.bump();
                diags.push(line, col, unexpected_char(c));
                Tok::Bad
            }
        }
    }

    /// `( letter | "_" ) { letter | digit | "_" | "-" }`, where `-`
    /// continues the word only when a letter or digit follows it.
    fn ident(&mut self) -> String {
        let start = self.pos;
        self.bump();
        loop {
            match self.peek() {
                Some(c) if is_ident_char(c) => {
                    self.bump();
                }
                Some('-') if self.peek_at(1).is_some_and(|d| d.is_ascii_alphanumeric()) => {
                    self.bump();
                }
                _ => break,
            }
        }
        self.src[start..self.pos].to_string()
    }

    fn digits(&mut self) {
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.bump();
        }
    }

    /// `[ "-" ] ( "0" | digit19 { digit } ) [ "." digit { digit } ]
    /// [ ( "e" | "E" ) [ "+" | "-" ] digit { digit } ]`. A fraction needs a
    /// digit after the point, so `1..5` is `1`, `..`, `5`. A number may not
    /// run straight into a word character.
    fn number(&mut self, line: usize, col: usize, diags: &mut Diags) -> Tok {
        let start = self.pos;
        if self.peek() == Some('-') {
            self.bump();
        }
        if self.peek() == Some('0') {
            self.bump();
        } else {
            self.digits();
        }
        if self.peek() == Some('.') && self.peek_at(1).is_some_and(|d| d.is_ascii_digit()) {
            self.bump();
            self.digits();
        }
        if matches!(self.peek(), Some('e' | 'E')) {
            let signed = matches!(self.peek_at(1), Some('+' | '-'));
            if self.peek_at(if signed { 2 } else { 1 }).is_some_and(|d| d.is_ascii_digit()) {
                self.bump();
                if signed {
                    self.bump();
                }
                self.digits();
            }
        }
        let text = self.src[start..self.pos].to_string();
        if let Some(c) = self.peek().filter(|c| is_ident_char(*c)) {
            while self.peek().is_some_and(is_ident_char) {
                self.bump();
            }
            diags.push(
                line,
                col,
                format!(
                    "number {text} runs straight into {c:?}: separate them, or quote a name that starts with a digit"
                ),
            );
            return Tok::Bad;
        }
        Tok::Num(text)
    }

    /// A double-quoted string with the escapes `\" \\ \n \r \t \u{X…}`. A
    /// raw line break inside it is an error.
    fn string(&mut self, line: usize, col: usize, diags: &mut Diags) -> Tok {
        self.bump();
        let mut out = String::new();
        let mut ok = true;
        loop {
            let (l, c) = (self.line, self.col);
            match self.peek() {
                None => {
                    diags.push(line, col, "unterminated string: it needs a closing \"");
                    return Tok::Bad;
                }
                Some('\n' | '\r') => {
                    diags.push(l, c, "a string may not span lines: write \\n for a line break");
                    return Tok::Bad;
                }
                Some('"') => {
                    self.bump();
                    break;
                }
                Some('\\') => {
                    self.bump();
                    match self.escape() {
                        Ok(ch) => out.push(ch),
                        Err(m) => {
                            ok = false;
                            diags.push(l, c, m);
                        }
                    }
                }
                Some(ch) => {
                    self.bump();
                    out.push(ch);
                }
            }
        }
        if ok { Tok::Str(out) } else { Tok::Bad }
    }

    /// The character a backslash escapes, or why it escapes none. A line
    /// break or the end of the input is left for the caller to report.
    fn escape(&mut self) -> std::result::Result<char, String> {
        let simple = match self.peek() {
            Some('"') => Some('"'),
            Some('\\') => Some('\\'),
            Some('n') => Some('\n'),
            Some('r') => Some('\r'),
            Some('t') => Some('\t'),
            _ => None,
        };
        if let Some(ch) = simple {
            self.bump();
            return Ok(ch);
        }
        match self.peek() {
            Some('u') => {
                self.bump();
                self.unicode_escape()
            }
            Some(c) if c != '\n' && c != '\r' => {
                self.bump();
                Err(format!("unknown escape \\{c}: write \\\" \\\\ \\n \\r \\t or \\u{{X}}, or use a '…' string"))
            }
            _ => Err("a backslash at the end of a line escapes nothing".into()),
        }
    }

    /// `\u{X…}` after the `u`: 1 to 6 hex digits naming a Unicode scalar
    /// value.
    fn unicode_escape(&mut self) -> std::result::Result<char, String> {
        const FORM: &str = "\\u needs 1 to 6 hex digits in braces, like \\u{1F600}";
        if self.peek() != Some('{') {
            return Err(FORM.into());
        }
        self.bump();
        let start = self.pos;
        while self.peek().is_some_and(|c| c.is_ascii_hexdigit()) {
            self.bump();
        }
        let hex = &self.src[start..self.pos];
        if self.peek() != Some('}') || hex.is_empty() || hex.len() > 6 {
            return Err(FORM.into());
        }
        self.bump();
        u32::from_str_radix(hex, 16)
            .ok()
            .and_then(char::from_u32)
            .ok_or_else(|| format!("\\u{{{hex}}} is not a Unicode scalar value"))
    }

    /// A single-quoted literal string: no escapes (for regular
    /// expressions), no raw line break.
    fn literal(&mut self, line: usize, col: usize, diags: &mut Diags) -> Tok {
        self.bump();
        let start = self.pos;
        loop {
            match self.peek() {
                None => {
                    diags.push(line, col, "unterminated string: it needs a closing '");
                    return Tok::Bad;
                }
                Some('\n' | '\r') => {
                    diags.push(self.line, self.col, "a string may not span lines");
                    return Tok::Bad;
                }
                Some('\'') => {
                    let text = self.src[start..self.pos].to_string();
                    self.bump();
                    return Tok::Str(text);
                }
                Some(_) => {
                    self.bump();
                }
            }
        }
    }

    fn annotation(&mut self, line: usize, col: usize, diags: &mut Diags) -> Tok {
        self.bump();
        match self.peek() {
            Some(c) if is_ident_start(c) => Tok::Annot(self.ident()),
            _ => {
                diags.push(line, col, "expected an annotation name after @");
                Tok::Bad
            }
        }
    }
}

fn unexpected_char(c: char) -> String {
    match c {
        '#' | '/' => format!("unexpected '{c}': comments start with //"),
        '.' => "unexpected '.': a range is written a..b, and a fraction needs a digit after the point".into(),
        '-' => "unexpected '-': it continues a name only before a letter or digit".into(),
        c => format!("unexpected character {c:?}"),
    }
}

// ── parser ───────────────────────────────────────────────────────────────

/// Read one schema-language layer (docs/design/TYPED.md section 8.1).
/// Every error found is reported, each at its line and column: recovery
/// skips to the next declaration keyword at brace depth 0. An input over
/// [`MAX_INPUT_BYTES`] is refused whole, and after [`MAX_DIAGNOSTICS`]
/// errors the parser stops with an overflow note. A text with a
/// [`RENDER_MARKER`] comment before its first token is refused: it is a
/// rendering for reading.
pub fn parse(text: &str) -> std::result::Result<Layer, Vec<Diagnostic>> {
    if text.len() > MAX_INPUT_BYTES {
        let message = format!(
            "the input is {} bytes, more than the {MAX_INPUT_BYTES} (1 MiB) a schema-language text may hold",
            text.len()
        );
        return Err(vec![Diagnostic { line: 1, column: 1, message }]);
    }
    if let Some((line, column)) = marker_position(text) {
        return Err(vec![Diagnostic { line, column, message: MARKER_REFUSAL.into() }]);
    }
    let mut p = Parser::new(text);
    p.file();
    if p.diags.list.is_empty() { Ok(p.layer) } else { Err(p.diags.finish()) }
}

/// Where the render marker starts, when it comes before the first token:
/// past a byte-order mark, the whitespace the lexer skips and any leading
/// `//` comments, one of which is the marker. A note written above a
/// rendering's marker must not turn it into an editable layer. Lines count
/// as the lexer counts them.
fn marker_position(text: &str) -> Option<(usize, usize)> {
    let mut lexer = Lexer::new(text);
    loop {
        match lexer.peek()? {
            ' ' | '\t' | '\r' | '\n' => {
                lexer.bump();
            }
            '/' if lexer.peek_at(1) == Some('/') => {
                if lexer.src[lexer.pos..].starts_with(RENDER_MARKER) {
                    return Some((lexer.line, lexer.col));
                }
                while lexer.peek().is_some_and(|c| c != '\n' && c != '\r') {
                    lexer.bump();
                }
            }
            _ => return None,
        }
    }
}

/// A syntax error was reported; the caller skips to the next declaration.
struct Halt;

type Step<T> = std::result::Result<T, Halt>;

/// The three declaration keywords.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Decl {
    Interface,
    Type,
    Link,
}

/// What a body belongs to, which decides what its members may carry.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Owner {
    Type,
    Interface,
    Link,
}

/// What an annotation is attached to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    Property,
    Type,
    Interface,
    Link,
    InterfaceLink,
}

/// Annotations each target takes (docs/design/TYPED.md section 8.2).
const PROPERTY_ANNOTATIONS: &[&str] =
    &["unique", "searchable", "description", "pattern", "max_length", "range", "values"];
const TYPE_ANNOTATIONS: &[&str] = &[
    "unique",
    "closed",
    "states",
    "terminal",
    "alert",
    "description",
    "instruction",
    "label",
    "category",
    "color",
    "icon",
];
const INTERFACE_ANNOTATIONS: &[&str] = &["description"];
const LINK_ANNOTATIONS: &[&str] = &[
    "card",
    "inverse_card",
    "one",
    "inverse",
    "symmetric",
    "transitive",
    "dependency",
    "provenance",
    "weight",
    "closed",
    "description",
    "instruction",
    "label",
];

/// Why annotation `name` is refused on `target`: unknown, or known but
/// placed where it does not belong.
fn misplaced(name: &str, target: Target) -> String {
    let lists = [PROPERTY_ANNOTATIONS, TYPE_ANNOTATIONS, INTERFACE_ANNOTATIONS, LINK_ANNOTATIONS];
    if !lists.iter().any(|l| l.contains(&name)) {
        return format!("unknown annotation @{name}");
    }
    let on = match target {
        Target::Property => "a property",
        Target::Type => "an object type",
        Target::Interface => "an interface",
        Target::Link => "a link type",
        Target::InterfaceLink => "an interface link",
    };
    let container = TYPE_ANNOTATIONS.contains(&name) || LINK_ANNOTATIONS.contains(&name);
    let hint = if container && matches!(target, Target::Property | Target::InterfaceLink) {
        " (type and link annotations go in the header, before '{')"
    } else {
        ""
    };
    format!("@{name} is not allowed on {on}{hint}")
}

/// A name with where it was written.
struct Named {
    text: String,
    line: usize,
    col: usize,
}

/// An annotation argument.
#[derive(Clone, Debug)]
enum Arg {
    Word(String),
    Str(String),
    Num(String),
    /// `a..b`, `a..` or `..b`: at least one bound.
    Range(Option<String>, Option<String>),
}

/// A parsed annotation, before it is applied to its target.
struct Ann {
    name: String,
    args: Option<Vec<Arg>>,
    line: usize,
    col: usize,
    /// Its error was already reported (empty parentheses).
    broken: bool,
}

type Applied = std::result::Result<(), String>;

impl Ann {
    fn flag(&self) -> Applied {
        match self.args {
            None => Ok(()),
            Some(_) => Err(format!("@{} takes no arguments", self.name)),
        }
    }

    fn args(&self) -> std::result::Result<&[Arg], String> {
        self.args.as_deref().ok_or_else(|| format!("@{} needs an argument in parentheses", self.name))
    }

    fn one(&self) -> std::result::Result<&Arg, String> {
        match self.args()? {
            [a] => Ok(a),
            _ => Err(format!("@{} takes one argument", self.name)),
        }
    }

    fn text(&self) -> std::result::Result<String, String> {
        match self.one()? {
            Arg::Str(s) | Arg::Word(s) => Ok(s.clone()),
            _ => Err(format!("@{} takes a string", self.name)),
        }
    }

    fn words(&self) -> std::result::Result<Vec<String>, String> {
        self.args()?
            .iter()
            .map(|a| match a {
                Arg::Str(s) | Arg::Word(s) => Ok(s.clone()),
                _ => Err(format!("@{} takes names or quoted strings", self.name)),
            })
            .collect()
    }

    fn number(&self) -> std::result::Result<&str, String> {
        match self.one()? {
            Arg::Num(n) => Ok(n),
            _ => Err(format!("@{} takes a number", self.name)),
        }
    }

    /// A whole number of digits only (no sign, point or exponent).
    fn count<T: std::str::FromStr>(&self, text: &str, max: &str) -> std::result::Result<T, String> {
        let digits = !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
        digits
            .then(|| text.parse::<T>().ok())
            .flatten()
            .ok_or_else(|| format!("@{} takes whole numbers from 0 to {max}, not {text}", self.name))
    }

    /// `@card` or `@inverse_card`: `N` (exactly N), `a..b`, `a..` or `..b`
    /// (`0..b`).
    fn card(&self) -> std::result::Result<Card, String> {
        let max = u32::MAX.to_string();
        match self.one()? {
            Arg::Num(n) => {
                let n = self.count(n, &max)?;
                Ok(Card { min: n, max: Some(n) })
            }
            Arg::Range(lo, hi) => Ok(Card {
                min: lo.as_deref().map(|t| self.count(t, &max)).transpose()?.unwrap_or(0),
                max: hi.as_deref().map(|t| self.count(t, &max)).transpose()?,
            }),
            _ => Err(format!("@{} takes a count or a range, like 1, 0..1, 1.. or ..5", self.name)),
        }
    }

    /// `@range(a..b)`: the bounds as finite `f64`s.
    fn range(&self) -> std::result::Result<(Option<f64>, Option<f64>), String> {
        let Arg::Range(lo, hi) = self.one()? else {
            return Err("@range needs '..' and at least one bound, like 0..10, 1.. or ..5".into());
        };
        let bound = |t: &Option<String>| -> std::result::Result<Option<f64>, String> {
            let Some(t) = t else { return Ok(None) };
            match t.parse::<f64>() {
                Ok(f) if f.is_finite() => Ok(Some(f)),
                _ => Err(format!("@range bound {t} is not a finite number")),
            }
        };
        Ok((bound(lo)?, bound(hi)?))
    }
}

/// The parts of a declaration body.
#[derive(Default)]
struct Body {
    properties: BTreeMap<String, PropertyDef>,
    /// One-member tuples from `@unique` on properties, in order.
    unique: Vec<Vec<String>>,
    /// Interface links (`link name`), in order.
    links: Vec<String>,
}

/// The parser: tokens come from the lexer on demand, with a small
/// lookahead.
struct Parser<'a> {
    lexer: Lexer<'a>,
    ahead: VecDeque<Token>,
    diags: Diags,
    /// Brace depth of the tokens consumed so far.
    depth: usize,
    layer: Layer,
    /// (declaration keyword, name) → the line it was first declared on.
    declared: BTreeMap<(&'static str, String), usize>,
}

impl<'a> Parser<'a> {
    fn new(text: &'a str) -> Self {
        Parser {
            lexer: Lexer::new(text),
            ahead: VecDeque::new(),
            diags: Diags::default(),
            depth: 0,
            layer: Layer::default(),
            declared: BTreeMap::new(),
        }
    }

    fn peek_at(&mut self, n: usize) -> &Token {
        while self.ahead.len() <= n {
            let t = self.lexer.next(&mut self.diags);
            self.ahead.push_back(t);
        }
        &self.ahead[n]
    }

    fn peek(&mut self) -> &Tok {
        &self.peek_at(0).tok
    }

    fn at_word(&mut self, word: &str) -> bool {
        matches!(self.peek(), Tok::Ident(s) if s == word)
    }

    fn bump(&mut self) -> Token {
        self.peek_at(0);
        let eof = Token { tok: Tok::Eof, line: self.lexer.line, col: self.lexer.col };
        let t = self.ahead.pop_front().unwrap_or(eof);
        match t.tok {
            Tok::LBrace => self.depth += 1,
            Tok::RBrace => self.depth = self.depth.saturating_sub(1),
            _ => {}
        }
        t
    }

    fn error(&mut self, line: usize, col: usize, message: impl Into<String>) {
        self.diags.push(line, col, message);
    }

    /// Report that `what` was expected at the next token (unless it is an
    /// invalid token, which the lexer already reported).
    fn expected(&mut self, what: &str) -> Halt {
        let t = self.peek_at(0).clone();
        if t.tok != Tok::Bad {
            self.error(t.line, t.col, format!("expected {what}, found {}", t.tok.describe()));
        }
        Halt
    }

    fn expect(&mut self, tok: Tok, what: &str) -> Step<Token> {
        if *self.peek() == tok { Ok(self.bump()) } else { Err(self.expected(what)) }
    }

    /// `ident | string`.
    fn name(&mut self, what: &str) -> Step<Named> {
        if matches!(self.peek(), Tok::Ident(_) | Tok::Str(_)) {
            let t = self.bump();
            if let Tok::Ident(text) | Tok::Str(text) = t.tok {
                return Ok(Named { text, line: t.line, col: t.col });
            }
        }
        Err(self.expected(what))
    }

    /// `name { sep name }`.
    fn names(&mut self, what: &str, sep: &Tok) -> Step<Vec<String>> {
        let mut out = vec![self.name(what)?.text];
        while self.peek() == sep {
            self.bump();
            out.push(self.name(what)?.text);
        }
        Ok(out)
    }

    /// The declaration keyword of the `n`-th token ahead, if it is one.
    fn decl_keyword(&mut self, n: usize) -> Option<Decl> {
        match &self.peek_at(n).tok {
            Tok::Ident(s) if s == "interface" => Some(Decl::Interface),
            Tok::Ident(s) if s == "type" => Some(Decl::Type),
            Tok::Ident(s) if s == "link" => Some(Decl::Link),
            _ => None,
        }
    }

    /// Skip to the next declaration keyword at brace depth 0.
    fn recover(&mut self) {
        while !self.diags.full() {
            let at_decl = self.depth == 0 && self.decl_keyword(0).is_some();
            if at_decl || *self.peek() == Tok::Eof {
                return;
            }
            self.bump();
        }
    }

    /// `file = { decl }`.
    fn file(&mut self) {
        while !self.diags.full() {
            let step = match self.decl_keyword(0) {
                Some(Decl::Interface) => self.interface_decl(),
                Some(Decl::Type) => self.type_decl(),
                Some(Decl::Link) => self.link_decl(),
                None if *self.peek() == Tok::Eof => return,
                None => Err(self.expected("a declaration (interface, type or link)")),
            };
            if step.is_err() {
                self.recover();
            }
        }
    }

    /// Record a declaration's name: false (and an error) when this layer
    /// already declares it.
    fn declare(&mut self, keyword: &'static str, name: &Named) -> bool {
        let key = (keyword, name.text.clone());
        if let Some(first) = self.declared.get(&key) {
            let message = format!("{keyword} {} is declared twice (first at line {first})", shown(&name.text));
            self.error(name.line, name.col, message);
            return false;
        }
        self.declared.insert(key, name.line);
        true
    }

    /// `"interface" name { annotation } [ "{" { prop_decl | "link" name } "}" ]`.
    fn interface_decl(&mut self) -> Step<()> {
        self.bump();
        let name = self.name("an interface name")?;
        let mut iface = InterfaceType { name: name.text.clone(), ..InterfaceType::default() };
        let mut seen = BTreeSet::new();
        for a in self.annotations()? {
            let r = match a.name.as_str() {
                "description" => a.text().map(|s| iface.description = s),
                other => Err(misplaced(other, Target::Interface)),
            };
            self.applied(&a, r, &mut seen, false);
        }
        if *self.peek() == Tok::LBrace {
            let body = self.body(Owner::Interface, &format!("interface {}", shown(&name.text)))?;
            iface.properties = body.properties;
            iface.links = body.links;
        }
        if self.declare("interface", &name) {
            self.layer.interfaces.insert(name.text, iface);
        }
        Ok(())
    }

    /// `"type" name [ "extends" name ] [ "implements" name { "," name } ]
    /// { annotation } [ "{" { prop_decl } "}" ]`.
    fn type_decl(&mut self) -> Step<()> {
        self.bump();
        let name = self.name("a type name")?;
        let mut ty = ObjectType { name: name.text.clone(), ..ObjectType::default() };
        if self.at_word("extends") {
            self.bump();
            ty.extends = Some(self.name("the parent type after extends")?.text);
        }
        if self.at_word("implements") {
            self.bump();
            ty.implements = self.names("an interface name", &Tok::Comma)?;
        }
        if self.at_word("extends") {
            let t = self.bump();
            self.error(t.line, t.col, "extends goes once, right after the type name and before implements");
            return Err(Halt);
        }
        let mut seen = BTreeSet::new();
        for a in self.annotations()? {
            let r = type_annotation(&mut ty, &a);
            self.applied(&a, r, &mut seen, a.name == "unique");
        }
        if *self.peek() == Tok::LBrace {
            let body = self.body(Owner::Type, &format!("type {}", shown(&name.text)))?;
            ty.properties = body.properties;
            add_property_tuples(&mut ty.unique, body.unique);
        }
        if self.declare("type", &name) {
            self.layer.object_types.insert(name.text, ty);
        }
        Ok(())
    }

    /// `"link" name ":" endpoints "->" endpoints { annotation }
    /// [ "{" { prop_decl } "}" ]`.
    fn link_decl(&mut self) -> Step<()> {
        self.bump();
        let name = self.name("a link type name")?;
        self.expect(Tok::Colon, "':' after the link type name")?;
        let from = self.endpoints("the source kinds (names joined by |, or *)")?;
        self.expect(Tok::Arrow, "'->' between the source and target kinds")?;
        let to = self.endpoints("the target kinds (names joined by |, or *)")?;
        let mut lt = LinkType { name: name.text.clone(), from, to, ..LinkType::default() };
        let mut seen = BTreeSet::new();
        for a in self.annotations()? {
            let r = link_annotation(&mut lt, &a);
            self.applied(&a, r, &mut seen, false);
        }
        if *self.peek() == Tok::LBrace {
            lt.properties = self.body(Owner::Link, &format!("link {}", shown(&name.text)))?.properties;
        }
        if self.declare("link", &name) {
            self.layer.link_types.insert(name.text, lt);
        }
        Ok(())
    }

    /// `"*" | name { "|" name }`; `*` (any kind) is an empty list.
    fn endpoints(&mut self, what: &str) -> Step<Vec<String>> {
        if *self.peek() != Tok::Star {
            return self.names(what, &Tok::Pipe);
        }
        let star = self.bump();
        if *self.peek() == Tok::Pipe {
            self.error(star.line, star.col, "* means any kind and stands alone: it is not joined with |");
            return Err(Halt);
        }
        Ok(Vec::new())
    }

    /// Report an applied annotation's error, or a repeat (unless the
    /// annotation is `repeatable`). An annotation whose error was reported
    /// when it was read is skipped.
    fn applied(&mut self, a: &Ann, r: Applied, seen: &mut BTreeSet<String>, repeatable: bool) {
        if a.broken {
            return;
        }
        match r {
            Err(m) => self.error(a.line, a.col, m),
            Ok(()) if !repeatable && !seen.insert(a.name.clone()) => {
                self.error(a.line, a.col, format!("@{} is given twice", a.name));
            }
            Ok(()) => {}
        }
    }

    /// A body: `{`, members, `}`. Every annotation belongs to the member
    /// before it.
    fn body(&mut self, owner: Owner, decl: &str) -> Step<Body> {
        self.bump();
        let mut body = Body::default();
        let mut lines: BTreeMap<String, usize> = BTreeMap::new();
        loop {
            if self.diags.full() {
                return Err(Halt);
            }
            match self.peek() {
                Tok::RBrace => {
                    self.bump();
                    return Ok(body);
                }
                Tok::Eof => return Err(self.expected(&format!("'}}' to close {decl}"))),
                Tok::Annot(_) => {
                    let a = self.annotation()?;
                    if !a.broken {
                        let message = format!(
                            "@{} has no member before it: a member's annotations follow it, and those of {decl} \
                             go in its header, before '{{'",
                            a.name
                        );
                        self.error(a.line, a.col, message);
                    }
                    continue;
                }
                _ => {}
            }
            if self.body_ends_early(owner) {
                let t = self.peek_at(0).clone();
                self.error(t.line, t.col, format!("expected '}}' to close {decl} before this declaration"));
                self.depth = self.depth.saturating_sub(1);
                return Ok(body);
            }
            if owner == Owner::Interface && self.at_word("link") && self.peek_at(1).tok != Tok::Colon {
                self.bump();
                body.links.push(self.name("the relation after link")?.text);
                for a in self.annotations()? {
                    if !a.broken {
                        self.error(a.line, a.col, misplaced(&a.name, Target::InterfaceLink));
                    }
                }
                continue;
            }
            let (name, def, unique) = self.prop_decl(owner)?;
            if let Some(first) = lines.get(&name.text) {
                let message =
                    format!("property {} is declared twice in {decl} (first at line {first})", shown(&name.text));
                self.error(name.line, name.col, message);
                continue;
            }
            lines.insert(name.text.clone(), name.line);
            if unique {
                body.unique.push(vec![name.text.clone()]);
            }
            body.properties.insert(name.text, def);
        }
    }

    /// Does the next token start a declaration rather than a member (a
    /// missing `}`)? A keyword followed by `:` is a property named like it,
    /// and in an interface `link r` is an interface link unless `:` follows.
    fn body_ends_early(&mut self, owner: Owner) -> bool {
        let Some(keyword) = self.decl_keyword(0) else { return false };
        if self.peek_at(1).tok == Tok::Colon {
            return false;
        }
        if owner == Owner::Interface && keyword == Decl::Link {
            return self.peek_at(2).tok == Tok::Colon;
        }
        true
    }

    /// `name ":" type_ref [ "!" ] { annotation }`; also says whether the
    /// property carries `@unique`.
    fn prop_decl(&mut self, owner: Owner) -> Step<(Named, PropertyDef, bool)> {
        let name = self.name("a property name or '}'")?;
        self.expect(Tok::Colon, "':' after the property name")?;
        let mut def = self.type_ref()?;
        if *self.peek() == Tok::Bang {
            self.bump();
            def.required = true;
        }
        let mut unique = false;
        let mut seen = BTreeSet::new();
        for a in self.annotations()? {
            let r = property_annotation(&mut def, &a, owner, &mut unique);
            self.applied(&a, r, &mut seen, false);
        }
        Ok((name, def, unique))
    }

    /// `"[" elem "]" | scalar`.
    fn type_ref(&mut self) -> Step<PropertyDef> {
        if *self.peek() != Tok::LBracket {
            let (ty, values) = self.elem("a type")?;
            return Ok(PropertyDef { ty, values, ..PropertyDef::default() });
        }
        let open = self.bump();
        // `[enum]` parses, but a list of enum takes its values in the type
        // (`@values` is refused there), and compile refuses one without
        // them (TYPED.md section 3.2): say so here, where it is written.
        let bare_enum = matches!(self.peek(), Tok::Ident(w) if w == "enum") && self.peek_at(1).tok != Tok::LParen;
        let (items, values) = self.elem("an element type")?;
        if bare_enum {
            self.error(open.line, open.col, "a list of enum needs its values: [enum(a, b)]");
        }
        self.expect(Tok::RBracket, "']' to close the list type")?;
        if matches!(items, PropType::List | PropType::Json) {
            let message =
                format!("a list holds scalar elements, so [{}] is not a type: write list or json", items.name());
            self.error(open.line, open.col, message);
        }
        Ok(PropertyDef { ty: PropType::List, items: Some(items), values, ..PropertyDef::default() })
    }

    /// A type word, with an enum's values: `enum(a, b)`. An unknown word is
    /// reported and read as `string`, so the rest of the body is checked.
    fn elem(&mut self, what: &str) -> Step<(PropType, Vec<String>)> {
        let found = match self.peek() {
            Tok::Ident(word) => scalar_type(word).ok_or_else(|| short(word)),
            _ => return Err(self.expected(what)),
        };
        let t = self.bump();
        let ty = match found {
            Ok(ty) => ty,
            Err(word) => {
                let message = format!(
                    "unknown type {word}: expected string, text, int, float, bool, timestamp, date, enum(…), \
                     json, list or [element]"
                );
                self.error(t.line, t.col, message);
                PropType::String
            }
        };
        let values = if ty == PropType::Enum && *self.peek() == Tok::LParen {
            self.words_in_parens("an enum value (a name or a quoted string)")?
        } else {
            Vec::new()
        };
        Ok((ty, values))
    }

    /// `"(" word { "," word } ")"`.
    fn words_in_parens(&mut self, what: &str) -> Step<Vec<String>> {
        let open = self.bump();
        if *self.peek() == Tok::RParen {
            self.bump();
            self.error(open.line, open.col, "empty parentheses: list at least one value");
            return Ok(Vec::new());
        }
        let out = self.names(what, &Tok::Comma)?;
        self.expect(Tok::RParen, "',' or ')'")?;
        Ok(out)
    }

    fn annotations(&mut self) -> Step<Vec<Ann>> {
        let mut out = Vec::new();
        while matches!(self.peek(), Tok::Annot(_)) {
            out.push(self.annotation()?);
        }
        Ok(out)
    }

    /// `"@" ident [ "(" arg { "," arg } ")" ]`. Empty parentheses are an
    /// error.
    fn annotation(&mut self) -> Step<Ann> {
        let t = self.bump();
        let Tok::Annot(name) = t.tok else { return Err(self.expected("an annotation")) };
        let mut ann = Ann { name, args: None, line: t.line, col: t.col, broken: false };
        if *self.peek() != Tok::LParen {
            return Ok(ann);
        }
        let open = self.bump();
        if *self.peek() == Tok::RParen {
            self.bump();
            let message = format!("empty parentheses after @{}: give an argument or drop them", ann.name);
            self.error(open.line, open.col, message);
            ann.broken = true;
            return Ok(ann);
        }
        let mut args = vec![self.arg()?];
        while *self.peek() == Tok::Comma {
            self.bump();
            args.push(self.arg()?);
        }
        self.expect(Tok::RParen, "',' or ')'")?;
        ann.args = Some(args);
        Ok(ann)
    }

    /// `string | number | range | word`, where `range = [ number ] ".."
    /// [ number ]` with at least one bound.
    fn arg(&mut self) -> Step<Arg> {
        match self.peek() {
            Tok::Str(_) | Tok::Ident(_) => {
                let t = self.bump();
                Ok(match t.tok {
                    Tok::Str(s) => Arg::Str(s),
                    Tok::Ident(s) => Arg::Word(s),
                    _ => return Err(Halt),
                })
            }
            Tok::Num(_) => {
                let lo = self.number_text();
                if *self.peek() != Tok::DotDot {
                    return Ok(Arg::Num(lo));
                }
                self.bump();
                let hi = matches!(self.peek(), Tok::Num(_)).then(|| self.number_text());
                Ok(Arg::Range(Some(lo), hi))
            }
            Tok::DotDot => {
                self.bump();
                if !matches!(self.peek(), Tok::Num(_)) {
                    return Err(self.expected("a bound after '..' (a range needs at least one)"));
                }
                Ok(Arg::Range(None, Some(self.number_text())))
            }
            _ => Err(self.expected("an annotation argument (a name, string, number or range)")),
        }
    }

    /// Consume a number token (the caller checked it is one).
    fn number_text(&mut self) -> String {
        match self.bump().tok {
            Tok::Num(n) => n,
            _ => String::new(),
        }
    }
}

/// The type a word names (`enum` without its values).
fn scalar_type(word: &str) -> Option<PropType> {
    Some(match word {
        "string" => PropType::String,
        "text" => PropType::Text,
        "int" => PropType::Int,
        "float" => PropType::Float,
        "bool" => PropType::Bool,
        "timestamp" => PropType::Timestamp,
        "date" => PropType::Date,
        "enum" => PropType::Enum,
        "json" => PropType::Json,
        "list" => PropType::List,
        _ => return None,
    })
}

/// Append the one-member tuples of properties marked `@unique` after the
/// header's tuples, skipping one the header already lists. Header tuples
/// stay as written, a repeat included: compile accepts a repeated tuple, so
/// a stored schema may hold one, and it must round-trip. The lookup is a
/// set, so many annotations cost linear time.
fn add_property_tuples(unique: &mut Vec<Vec<String>>, tuples: Vec<Vec<String>>) {
    if tuples.is_empty() {
        return;
    }
    let header: BTreeSet<Vec<String>> = unique.iter().cloned().collect();
    unique.extend(tuples.into_iter().filter(|t| !header.contains(t)));
}

fn category(word: &str) -> std::result::Result<Category, String> {
    Ok(match word {
        "thing" => Category::Thing,
        "actor" => Category::Actor,
        "container" => Category::Container,
        "artifact" => Category::Artifact,
        "knowledge" => Category::Knowledge,
        other => {
            return Err(format!(
                "@category takes one of thing, actor, container, artifact or knowledge, not {}",
                shown(other)
            ));
        }
    })
}

fn category_name(c: Category) -> &'static str {
    match c {
        Category::Thing => "thing",
        Category::Actor => "actor",
        Category::Container => "container",
        Category::Artifact => "artifact",
        Category::Knowledge => "knowledge",
    }
}

/// Does the property hold enum values in its type (`enum(…)` or
/// `[enum(…)]`)? Otherwise its `values` print as `@values(…)`.
fn holds_enum(def: &PropertyDef) -> bool {
    def.ty == PropType::Enum || def.element_type() == Some(PropType::Enum)
}

fn type_annotation(ty: &mut ObjectType, a: &Ann) -> Applied {
    match a.name.as_str() {
        "unique" => a.words().map(|t| ty.unique.push(t)),
        "closed" => a.flag().map(|()| ty.closed = true),
        "states" => a.words().map(|w| ty.states = w),
        "terminal" => a.words().map(|w| ty.terminal_states = w),
        "alert" => a.words().map(|w| ty.alert_states = w),
        "description" => a.text().map(|s| ty.description = s),
        "instruction" => a.text().map(|s| ty.instruction = s),
        "label" => a.text().map(|s| ty.label = s),
        "color" => a.text().map(|s| ty.color = s),
        "icon" => a.text().map(|s| ty.icon = s),
        "category" => a.text().and_then(|w| category(&w)).map(|c| ty.category = c),
        other => Err(misplaced(other, Target::Type)),
    }
}

fn link_annotation(lt: &mut LinkType, a: &Ann) -> Applied {
    match a.name.as_str() {
        "card" => a.card().map(|c| lt.card = Some(c)),
        "inverse_card" => a.card().map(|c| lt.inverse_card = Some(c)),
        "one" => a.flag().map(|()| lt.cardinality = Cardinality::One),
        "inverse" => a.text().map(|s| lt.inverse = Some(s)),
        "symmetric" => a.flag().map(|()| lt.symmetric = true),
        "transitive" => a.flag().map(|()| lt.transitive = true),
        "dependency" => a.flag().map(|()| lt.dependency = true),
        "provenance" => a.flag().map(|()| lt.provenance = true),
        "closed" => a.flag().map(|()| lt.closed = true),
        "weight" => a
            .number()
            .and_then(|n| match n.parse::<f32>() {
                Ok(w) if w.is_finite() => Ok(w),
                Ok(_) => Err(format!("@weight {n} is not a finite number")),
                Err(_) => Err(format!("@weight takes a number, not {n}")),
            })
            .map(|w| lt.weight = w),
        "description" => a.text().map(|s| lt.description = s),
        "instruction" => a.text().map(|s| lt.instruction = s),
        "label" => a.text().map(|s| lt.label = s),
        other => Err(misplaced(other, Target::Link)),
    }
}

/// Apply a property annotation; `@unique` (object-type properties only)
/// sets `unique`.
fn property_annotation(def: &mut PropertyDef, a: &Ann, owner: Owner, unique: &mut bool) -> Applied {
    match a.name.as_str() {
        "unique" => match owner {
            Owner::Type => a.flag().map(|()| *unique = true),
            Owner::Interface => {
                Err("@unique is not allowed on an interface property: unique tuples belong to object types".into())
            }
            Owner::Link => {
                Err("@unique is not allowed on a link property: unique tuples belong to object types".into())
            }
        },
        "searchable" => a.flag().map(|()| def.searchable = true),
        "description" => a.text().map(|s| def.description = s),
        "pattern" => a.text().map(|s| def.pattern = Some(s)),
        "max_length" => a.number().and_then(|n| a.count(n, &usize::MAX.to_string())).map(|n| def.max_length = Some(n)),
        "range" => a.range().map(|(lo, hi)| {
            def.min = lo;
            def.max = hi;
        }),
        "values" if holds_enum(def) => Err("the values of an enum go in its type: enum(a, b)".into()),
        "values" => a.words().map(|w| def.values = w),
        other => Err(misplaced(other, Target::Property)),
    }
}

// ── printer ──────────────────────────────────────────────────────────────

/// How much [`render`] prints.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    /// Every field the language covers.
    #[default]
    Full,
    /// For agents: drops `label`, `color`, `icon`, `weight` and property
    /// descriptions; keeps types, constraints, states, cardinality, type
    /// and link descriptions, and instructions.
    Compact,
}

impl Format {
    /// The name the render marker and the surfaces use.
    pub fn name(self) -> &'static str {
        match self {
            Format::Full => "full",
            Format::Compact => "compact",
        }
    }
}

/// What [`render`] prints (docs/design/TYPED.md section 8.4).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RenderOptions {
    /// Every covered field (`full`, the default) or the agent subset
    /// (`compact`).
    pub format: Format,
    /// Object types or interfaces to focus on; empty prints everything.
    pub kinds: Vec<String>,
    /// Bound the text to this many bytes at a boundary: the marker line
    /// always stays; the `// also referenced` comment and each declaration
    /// fit whole or are left out with everything after them.
    pub max_bytes: Option<usize>,
}

/// A rendering of a schema's typed core.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Rendered {
    /// The rendering. Under `max_bytes` it is at most that long, except
    /// that the marker line always stays.
    pub text: String,
    /// Interfaces and object types declared in `text`, in order.
    pub kinds: Vec<String>,
    /// Link types declared in `text`, in order.
    pub link_types: Vec<String>,
    /// Did `max_bytes` leave declarations out (and with them, when it did
    /// not fit, the `// also referenced` comment)?
    pub truncated: bool,
    /// The declarations `max_bytes` left out, in order, each as its
    /// keyword and name (`type ticket`, `link assigned_to`).
    pub omitted: Vec<String>,
}

/// Print the typed core of `schema` (docs/design/TYPED.md section 8.4):
/// interfaces, object types and link types, each section sorted by name;
/// every list in stored order; a type's own fields only; container
/// annotations in the header. The output is byte-stable for a given schema
/// and options. A `compact` or `kinds` rendering starts with a
/// [`RENDER_MARKER`] line and is not an editable layer. An unknown focus
/// kind is an error.
pub fn render(schema: &Schema, options: &RenderOptions) -> Result<Rendered> {
    let compact = options.format == Format::Compact;
    let pick = Selection::new(schema, &options.kinds)?;
    let mut marker = String::new();
    if compact || !options.kinds.is_empty() {
        marker.push_str(RENDER_MARKER);
        marker.push(' ');
        marker.push_str(options.format.name());
        if !options.kinds.is_empty() {
            marker.push_str(" kinds=");
            push_names(&mut marker, &options.kinds, ",");
        }
        marker.push('\n');
    }
    let mut also = String::new();
    if !pick.also.is_empty() {
        also.push_str("// also referenced: ");
        push_names(&mut also, &pick.also.iter().cloned().collect::<Vec<_>>(), ", ");
        also.push('\n');
    }
    let mut pieces: Vec<Piece> = Vec::new();
    for (name, iface) in schema.interfaces.iter().filter(|(n, _)| pick.has_kind(n)) {
        pieces.push(Piece { keyword: "interface", name, text: interface_text(name, iface, compact) });
    }
    for (name, ty) in schema.object_types.iter().filter(|(n, _)| pick.has_kind(n)) {
        pieces.push(Piece { keyword: "type", name, text: type_text(name, ty, compact) });
    }
    for (name, lt) in schema.link_types.iter().filter(|(n, _)| pick.has_link(n)) {
        pieces.push(Piece { keyword: "link", name, text: link_text(name, lt, compact) });
    }
    Ok(assemble_pieces(marker, &also, &pieces, options.max_bytes))
}

/// One printed declaration.
struct Piece<'a> {
    keyword: &'static str,
    name: &'a str,
    text: String,
}

/// Lay out a rendering: the `marker` line (always, even past `max_bytes`:
/// a rendering for reading must never pass for an editable layer), the
/// `also` comment, then the declarations separated by blank lines. Under
/// `max_bytes` the comment and each declaration fit whole, or are left out
/// with everything after them, so a bounded rendering is a prefix of the
/// unbounded one.
fn assemble_pieces(marker: String, also: &str, pieces: &[Piece<'_>], max_bytes: Option<usize>) -> Rendered {
    let fits = |len: usize| max_bytes.is_none_or(|max| len <= max);
    let mut out = Rendered { text: marker, ..Rendered::default() };
    if !also.is_empty() {
        if !fits(out.text.len() + also.len()) {
            out.cut(pieces);
            return out;
        }
        out.text.push_str(also);
    }
    for (i, piece) in pieces.iter().enumerate() {
        let sep = usize::from(!out.text.is_empty());
        if !fits(out.text.len() + sep + piece.text.len()) {
            out.cut(&pieces[i..]);
            break;
        }
        if sep == 1 {
            out.text.push('\n');
        }
        out.text.push_str(&piece.text);
        let list = if piece.keyword == "link" { &mut out.link_types } else { &mut out.kinds };
        list.push(piece.name.to_string());
    }
    out
}

impl Rendered {
    /// Record that `max_bytes` left out the declarations `rest`.
    fn cut(&mut self, rest: &[Piece<'_>]) {
        self.truncated = true;
        self.omitted = rest.iter().map(|p| format!("{} {}", p.keyword, p.name)).collect();
    }
}

/// The declarations a rendering holds: everything, or the closure of the
/// focus kinds (docs/design/TYPED.md section 8.4).
#[derive(Default)]
struct Selection {
    all: bool,
    /// The focus kinds, their ancestors and their interfaces.
    kinds: BTreeSet<String>,
    links: BTreeSet<String>,
    /// Implementers of focused interfaces and far-end kinds of the links:
    /// named in a comment, never declared.
    also: BTreeSet<String>,
}

impl Selection {
    fn new(schema: &Schema, focus: &[String]) -> Result<Self> {
        if focus.is_empty() {
            return Ok(Selection { all: true, ..Selection::default() });
        }
        let mut kinds = BTreeSet::new();
        for k in focus {
            if schema.interfaces.contains_key(k) {
                kinds.insert(k.clone());
            } else if schema.object_types.contains_key(k) {
                add_ancestry(schema, k, &mut kinds);
            } else {
                return Err(Error::invalid(format!("unknown kind {k}: kinds name object types or interfaces")));
            }
        }
        let links = touching_links(schema, &kinds);
        let mut also = BTreeSet::new();
        for k in focus.iter().filter(|k| schema.interfaces.contains_key(*k)) {
            also.extend(schema.concrete_kinds(k));
        }
        also.extend(far_ends(schema, &kinds, &links));
        also.retain(|k| !kinds.contains(k));
        Ok(Selection { all: false, kinds, links, also })
    }

    fn has_kind(&self, name: &str) -> bool {
        self.all || self.kinds.contains(name)
    }

    fn has_link(&self, name: &str) -> bool {
        self.all || self.links.contains(name)
    }
}

/// Add object type `kind`, its `extends` ancestors and the interfaces
/// they implement.
fn add_ancestry(schema: &Schema, kind: &str, out: &mut BTreeSet<String>) {
    let mut cur = Some(kind);
    while let Some(name) = cur {
        let Some(ty) = schema.object_types.get(name) else { break };
        if !out.insert(name.to_string()) {
            break;
        }
        out.extend(ty.implements.iter().filter(|i| schema.interfaces.contains_key(*i)).cloned());
        cur = ty.extends.as_deref();
    }
}

/// Link types whose `from` or `to` is empty or names an endpoint some kind
/// of `kinds` is (`kind_is`), and link types an included interface names.
fn touching_links(schema: &Schema, kinds: &BTreeSet<String>) -> BTreeSet<String> {
    let mut links = BTreeSet::new();
    for (name, lt) in &schema.link_types {
        if side_touches(schema, &lt.from, kinds) || side_touches(schema, &lt.to, kinds) {
            links.insert(name.clone());
        }
    }
    for iface in kinds.iter().filter_map(|k| schema.interfaces.get(k)) {
        // A name that resolves to no link type touches none.
        for (base, _) in iface.links.iter().filter_map(|rel| schema.resolve_rel(rel)) {
            if schema.link_types.contains_key(&base) {
                links.insert(base);
            }
        }
    }
    links
}

/// Does one side of a link type touch `kinds`: is it empty (any kind), or
/// does it name an endpoint some kind of `kinds` is (`kind_is`)?
fn side_touches(schema: &Schema, side: &[String], kinds: &BTreeSet<String>) -> bool {
    side.is_empty() || side.iter().any(|e| kinds.iter().any(|k| schema.kind_is(k, e)))
}

/// Kinds at the far end of the included `links`: the `to` side of a link
/// whose `from` side touches `kinds`, and the `from` side of one whose `to`
/// side does. An included interface that names a link stands at the near
/// end of the direction it names (`rel` at `from`, `^rel` or an inverse
/// name at `to`, a symmetric link at both). Kinds on the same side as the
/// closure are not far ends.
fn far_ends(schema: &Schema, kinds: &BTreeSet<String>, links: &BTreeSet<String>) -> BTreeSet<String> {
    let mut near: BTreeMap<&str, (&LinkType, bool, bool)> = BTreeMap::new();
    for (name, lt) in links.iter().filter_map(|l| schema.link_types.get_key_value(l)) {
        let sides = (lt, side_touches(schema, &lt.from, kinds), side_touches(schema, &lt.to, kinds));
        near.insert(name.as_str(), sides);
    }
    for iface in kinds.iter().filter_map(|k| schema.interfaces.get(k)) {
        for (base, dir) in iface.links.iter().filter_map(|rel| schema.resolve_rel(rel)) {
            if let Some((_, from, to)) = near.get_mut(base.as_str()) {
                *from |= matches!(dir, Dir::Out | Dir::Both);
                *to |= matches!(dir, Dir::In | Dir::Both);
            }
        }
    }
    let mut far = BTreeSet::new();
    for (lt, from_near, to_near) in near.into_values() {
        if from_near {
            far.extend(lt.to.iter().cloned());
        }
        if to_near {
            far.extend(lt.from.iter().cloned());
        }
    }
    far
}

fn interface_text(name: &str, iface: &InterfaceType, compact: bool) -> String {
    let mut head = String::from("interface ");
    push_name(&mut head, name);
    let mut block = Vec::new();
    if !iface.description.is_empty() {
        block.push(text_ann("description", &iface.description));
    }
    let mut body: Vec<String> = iface.properties.iter().map(|(n, d)| property_line(n, d, compact)).collect();
    for rel in &iface.links {
        let mut line = String::from("link ");
        push_name(&mut line, rel);
        body.push(line);
    }
    assemble(head, &[], &block, &body)
}

fn type_text(name: &str, ty: &ObjectType, compact: bool) -> String {
    let mut head = String::from("type ");
    push_name(&mut head, name);
    if let Some(parent) = &ty.extends {
        head.push_str(" extends ");
        push_name(&mut head, parent);
    }
    if !ty.implements.is_empty() {
        head.push_str(" implements ");
        push_names(&mut head, &ty.implements, ", ");
    }
    let mut inline = Vec::new();
    if ty.category != Category::Thing {
        inline.push(format!("@category({})", category_name(ty.category)));
    }
    if ty.closed {
        inline.push("@closed".to_string());
    }
    for tuple in &ty.unique {
        inline.push(list_ann("unique", tuple));
    }
    for (ann, list) in [("states", &ty.states), ("terminal", &ty.terminal_states), ("alert", &ty.alert_states)] {
        if !list.is_empty() {
            inline.push(list_ann(ann, list));
        }
    }
    let mut block = Vec::new();
    if !compact {
        for (ann, text) in [("color", &ty.color), ("icon", &ty.icon)] {
            if !text.is_empty() {
                inline.push(text_ann(ann, text));
            }
        }
        if !ty.label.is_empty() {
            block.push(text_ann("label", &ty.label));
        }
    }
    for (ann, text) in [("description", &ty.description), ("instruction", &ty.instruction)] {
        if !text.is_empty() {
            block.push(text_ann(ann, text));
        }
    }
    let body: Vec<String> = ty.properties.iter().map(|(n, d)| property_line(n, d, compact)).collect();
    assemble(head, &inline, &block, &body)
}

fn link_text(name: &str, lt: &LinkType, compact: bool) -> String {
    let mut head = String::from("link ");
    push_name(&mut head, name);
    head.push_str(": ");
    push_endpoints(&mut head, &lt.from);
    head.push_str(" -> ");
    push_endpoints(&mut head, &lt.to);
    let mut inline = Vec::new();
    if lt.cardinality == Cardinality::One {
        inline.push("@one".to_string());
    }
    if let Some(card) = lt.card {
        inline.push(format!("@card({card})"));
    }
    if let Some(card) = lt.inverse_card {
        inline.push(format!("@inverse_card({card})"));
    }
    if let Some(inverse) = &lt.inverse {
        let mut ann = String::from("@inverse(");
        push_name(&mut ann, inverse);
        ann.push(')');
        inline.push(ann);
    }
    let flags = [
        ("symmetric", lt.symmetric),
        ("transitive", lt.transitive),
        ("dependency", lt.dependency),
        ("provenance", lt.provenance),
        ("closed", lt.closed),
    ];
    inline.extend(flags.iter().filter(|(_, on)| *on).map(|(ann, _)| format!("@{ann}")));
    let mut block = Vec::new();
    if !compact {
        if lt.weight != 1.0 {
            inline.push(format!("@weight({})", lt.weight));
        }
        if !lt.label.is_empty() {
            block.push(text_ann("label", &lt.label));
        }
    }
    for (ann, text) in [("description", &lt.description), ("instruction", &lt.instruction)] {
        if !text.is_empty() {
            block.push(text_ann(ann, text));
        }
    }
    let body: Vec<String> = lt.properties.iter().map(|(n, d)| property_line(n, d, compact)).collect();
    assemble(head, &inline, &block, &body)
}

/// One property: `name: type[!]` and its annotations.
fn property_line(name: &str, def: &PropertyDef, compact: bool) -> String {
    let mut s = String::new();
    push_name(&mut s, name);
    s.push_str(": ");
    match def.element_type() {
        Some(items) => {
            s.push('[');
            push_elem(&mut s, items, &def.values);
            s.push(']');
        }
        None => push_elem(&mut s, def.ty, &def.values),
    }
    if def.required {
        s.push('!');
    }
    if def.searchable {
        s.push_str(" @searchable");
    }
    if !def.values.is_empty() && !holds_enum(def) {
        s.push(' ');
        s.push_str(&list_ann("values", &def.values));
    }
    if let Some(p) = &def.pattern {
        s.push_str(" @pattern(");
        push_pattern(&mut s, p);
        s.push(')');
    }
    if let Some(m) = def.max_length {
        let _ = write!(s, " @max_length({m})");
    }
    if def.min.is_some() || def.max.is_some() {
        s.push_str(" @range(");
        if let Some(lo) = def.min {
            let _ = write!(s, "{lo}");
        }
        s.push_str("..");
        if let Some(hi) = def.max {
            let _ = write!(s, "{hi}");
        }
        s.push(')');
    }
    if !compact && !def.description.is_empty() {
        s.push(' ');
        s.push_str(&text_ann("description", &def.description));
    }
    s
}

/// A type word, with an enum's values (`enum(a, b)`; a bare `enum` when it
/// has none).
fn push_elem(s: &mut String, ty: PropType, values: &[String]) {
    s.push_str(ty.name());
    if ty == PropType::Enum && !values.is_empty() {
        s.push('(');
        push_names(s, values, ", ");
        s.push(')');
    }
}

/// Lay out a declaration: the header line with its inline annotations,
/// then one line per block annotation (free text), then the body. With
/// block annotations the `{` opens on a line of its own.
fn assemble(head: String, inline: &[String], block: &[String], body: &[String]) -> String {
    let mut out = head;
    for a in inline {
        out.push(' ');
        out.push_str(a);
    }
    if !block.is_empty() {
        out.push('\n');
        for b in block {
            out.push_str("  ");
            out.push_str(b);
            out.push('\n');
        }
        if body.is_empty() {
            return out;
        }
        out.push('{');
    } else if body.is_empty() {
        out.push('\n');
        return out;
    } else {
        out.push_str(" {");
    }
    out.push('\n');
    for line in body {
        out.push_str("  ");
        out.push_str(line);
        out.push('\n');
    }
    out.push_str("}\n");
    out
}

/// `@name(a, b)` with each word written as a name.
fn list_ann(name: &str, words: &[String]) -> String {
    let mut s = format!("@{name}(");
    push_names(&mut s, words, ", ");
    s.push(')');
    s
}

/// `@name("text")`.
fn text_ann(name: &str, text: &str) -> String {
    let mut s = format!("@{name}(");
    push_quoted(&mut s, text);
    s.push(')');
    s
}

/// Can `s` be written bare: does it match `[A-Za-z_][A-Za-z0-9_]*`?
fn is_plain(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(is_ident_start) && chars.all(is_ident_char)
}

/// A name, enum value, state or endpoint: bare when plain, else quoted.
fn push_name(out: &mut String, s: &str) {
    if is_plain(s) {
        out.push_str(s);
    } else {
        push_quoted(out, s);
    }
}

fn push_names(out: &mut String, names: &[String], sep: &str) {
    for (i, n) in names.iter().enumerate() {
        if i > 0 {
            out.push_str(sep);
        }
        push_name(out, n);
    }
}

fn push_endpoints(out: &mut String, kinds: &[String]) {
    if kinds.is_empty() {
        out.push('*');
    } else {
        push_names(out, kinds, " | ");
    }
}

/// A double-quoted string escaping `"`, `\` and every character below
/// 0x20 plus 0x7F.
fn push_quoted(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if is_control(c) => {
                let _ = write!(out, "\\u{{{:x}}}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// A pattern as a literal `'…'` string when it holds no `'` and no control
/// character, else double-quoted.
fn push_pattern(out: &mut String, p: &str) {
    if p.contains('\'') || p.chars().any(is_control) {
        push_quoted(out, p);
    } else {
        out.push('\'');
        out.push_str(p);
        out.push('\'');
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every token of `text` and the diagnostics the lexer reported.
    fn lex(text: &str) -> (Vec<Tok>, Vec<Diagnostic>) {
        let mut lexer = Lexer::new(text);
        let mut diags = Diags::default();
        let mut out = Vec::new();
        loop {
            let t = lexer.next(&mut diags);
            if t.tok == Tok::Eof {
                return (out, diags.list);
            }
            out.push(t.tok);
        }
    }

    fn num(n: &str) -> Tok {
        Tok::Num(n.into())
    }

    fn ident(s: &str) -> Tok {
        Tok::Ident(s.into())
    }

    #[test]
    fn ranges_split_into_bounds_and_dots() {
        assert_eq!(lex("1..5").0, vec![num("1"), Tok::DotDot, num("5")]);
        assert_eq!(lex("-5..-1").0, vec![num("-5"), Tok::DotDot, num("-1")]);
        assert_eq!(lex("0.5..1e3").0, vec![num("0.5"), Tok::DotDot, num("1e3")]);
        assert_eq!(lex("..2.5E-3").0, vec![Tok::DotDot, num("2.5E-3")]);
        assert_eq!(lex("1e+2").0, vec![num("1e+2")]);
    }

    #[test]
    fn numbers_may_not_run_into_word_characters() {
        for text in ["01", "1e", "5abc", "1.5x", "2_"] {
            let (toks, diags) = lex(text);
            assert_eq!(toks, vec![Tok::Bad], "{text}");
            assert_eq!(diags.len(), 1, "{text}");
            assert!(diags[0].message.contains("runs straight into"), "{text}: {}", diags[0].message);
        }
        // A point without a digit after it is not a fraction.
        let (toks, diags) = lex("1.)");
        assert_eq!(toks, vec![num("1"), Tok::Bad, Tok::RParen]);
        assert!(diags[0].message.contains("unexpected '.'"));
    }

    #[test]
    fn a_dash_continues_a_word_only_before_a_letter_or_digit() {
        assert_eq!(lex("a-b->c").0, vec![ident("a-b"), Tok::Arrow, ident("c")]);
        assert_eq!(lex("x-1 y").0, vec![ident("x-1"), ident("y")]);
        let (toks, diags) = lex("a- b");
        assert_eq!(toks, vec![ident("a"), Tok::Bad, ident("b")]);
        assert_eq!((diags[0].line, diags[0].column), (1, 2));
    }

    #[test]
    fn comments_start_with_two_slashes_only() {
        assert_eq!(lex("a // b c\n d").0, vec![ident("a"), ident("d")]);
        let (toks, diags) = lex("a # b");
        assert_eq!(toks, vec![ident("a"), Tok::Bad, ident("b")]);
        assert_eq!(diags[0].message, "unexpected '#': comments start with //");
        assert_eq!(lex("/ x").1[0].message, "unexpected '/': comments start with //");
    }

    #[test]
    fn strings_resolve_escapes_and_literals_keep_backslashes() {
        let (toks, diags) = lex(r#""a\"b\\c\nd\re\tf\u{1F600}\u{e9}" '^\s+$'"#);
        assert!(diags.is_empty(), "{diags:?}");
        assert_eq!(toks, vec![Tok::Str("a\"b\\c\nd\re\tf\u{1F600}é".into()), Tok::Str("^\\s+$".into())]);
        for (text, needle) in [
            (r#""\q""#, "unknown escape \\q"),
            (r#""\u{110000}""#, "not a Unicode scalar value"),
            (r#""\u{D800}""#, "not a Unicode scalar value"),
            (r#""\u{}""#, "1 to 6 hex digits"),
            (r#""\u{1234567}""#, "1 to 6 hex digits"),
            (r#""\u41""#, "1 to 6 hex digits"),
            ("\"ab", "unterminated string"),
            ("'ab", "unterminated string"),
            ("\"a\nb\"", "may not span lines"),
            ("'a\nb'", "may not span lines"),
        ] {
            let (toks, diags) = lex(text);
            assert!(toks.contains(&Tok::Bad), "{text}: {toks:?}");
            assert!(diags.iter().any(|d| d.message.contains(needle)), "{text}: {diags:?}");
        }
    }

    #[test]
    fn positions_count_lines_and_characters() {
        let mut lexer = Lexer::new("é é\n  x");
        let mut diags = Diags::default();
        let first = lexer.next(&mut diags);
        assert_eq!((first.line, first.col), (1, 1));
        let second = lexer.next(&mut diags);
        assert_eq!((second.line, second.col), (1, 3));
        let third = lexer.next(&mut diags);
        assert_eq!((third.tok, third.line, third.col), (ident("x"), 2, 3));
        assert_eq!(diags.list.len(), 2, "a bare non-ASCII letter is not a name");
    }

    #[test]
    fn a_lone_carriage_return_ends_a_line_and_a_comment() {
        let mut lexer = Lexer::new("a\rb\r\nc\n\rd // note\re");
        let mut diags = Diags::default();
        let got: Vec<(Tok, usize, usize)> = std::iter::from_fn(|| {
            let t = lexer.next(&mut diags);
            (t.tok != Tok::Eof).then_some((t.tok, t.line, t.col))
        })
        .collect();
        let want = [("a", 1), ("b", 2), ("c", 3), ("d", 5), ("e", 6)];
        assert_eq!(got, want.iter().map(|(s, l)| (ident(s), *l, 1)).collect::<Vec<_>>());
        assert!(diags.list.is_empty(), "{:?}", diags.list);
    }

    #[test]
    fn names_are_quoted_unless_plain() {
        let mut s = String::new();
        for name in ["plain_1", "_x", "with-dash", "1st", "", "a b", "^rel", "q\"\\\n\u{1}\u{7f}é"] {
            push_name(&mut s, name);
            s.push(' ');
        }
        assert_eq!(s, r#"plain_1 _x "with-dash" "1st" "" "a b" "^rel" "q\"\\\n\u{1}\u{7f}é" "#);
        let mut p = String::new();
        push_pattern(&mut p, r"^\d+$");
        push_pattern(&mut p, "it's");
        push_pattern(&mut p, "a\tb");
        assert_eq!(p, r#"'^\d+$'"it's""a\tb""#);
    }

    #[test]
    fn quoted_strings_read_back_to_the_same_text() {
        let samples = ["", "plain", "q\"b\\s", "tab\tnl\ncr\r", "\u{0}\u{1f}\u{7f}", "é 😀 \u{2028}"];
        for s in samples {
            let mut out = String::new();
            push_quoted(&mut out, s);
            assert_eq!(lex(&out).0, vec![Tok::Str(s.into())], "{out}");
        }
    }

    #[test]
    fn every_listed_annotation_is_accepted_where_it_belongs() {
        let arg = |name: &str| -> &'static str {
            match name {
                "range" => "(0..1)",
                "card" | "inverse_card" => "(0..1)",
                "max_length" => "(3)",
                "weight" => "(0.5)",
                "category" => "(actor)",
                "unique" | "searchable" | "closed" | "one" | "symmetric" | "transitive" | "dependency"
                | "provenance" => "",
                _ => "(\"x\")",
            }
        };
        for name in PROPERTY_ANNOTATIONS {
            let text = format!("type t {{ p: string @{name}{} }}", arg(name));
            assert!(parse(&text).is_ok(), "{text}: {:?}", parse(&text).err());
        }
        for name in TYPE_ANNOTATIONS {
            let args = if *name == "unique" { "(p)" } else { arg(name) };
            let text = format!("type t @{name}{args} {{ p: string }}");
            assert!(parse(&text).is_ok(), "{text}: {:?}", parse(&text).err());
        }
        for name in INTERFACE_ANNOTATIONS {
            assert!(parse(&format!("interface i @{name}{}", arg(name))).is_ok());
        }
        for name in LINK_ANNOTATIONS {
            let text = format!("link r: * -> * @{name}{}", arg(name));
            assert!(parse(&text).is_ok(), "{text}: {:?}", parse(&text).err());
        }
    }

    #[test]
    fn diagnostics_stop_at_the_bound_with_a_note() {
        let mut d = Diags::default();
        for i in 0..150 {
            d.push(150 - i, 1, "x");
        }
        assert!(d.full());
        let list = d.finish();
        assert_eq!(list.len(), MAX_DIAGNOSTICS + 1);
        assert!(list[..MAX_DIAGNOSTICS].windows(2).all(|w| w[0].line <= w[1].line), "sorted by position");
        assert_eq!(list[MAX_DIAGNOSTICS].message, "too many errors: stopped after 100");
    }
}
