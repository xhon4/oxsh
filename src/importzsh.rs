//! `oxsh --import-zsh [--from FILE] [--write]` (PR-I5, spec v1 in the
//! author's notes `install/pr-i5-spec.md`).
//!
//! Reads `~/.zshrc` (or FILE) **as text**: zsh is never run, nothing is
//! sourced, evaluated or expanded. Top-level, unconditional, literal `alias`,
//! `export`, PATH prepends, a few `setopt`s and `bindkey -v/-e` are translated
//! into oxsh's TOML; everything else is listed as skipped with its line number
//! and the reason, never guessed (fail closed). The result is shown first and
//! written only after a confirmation or `--write`, to a separate file
//! (`~/.oxshrc-from-zsh.toml`), atomically and with a backup of what was there.

use crate::doctor::esc;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Larger input is refused, never cut.
pub const INPUT_LIMIT: u64 = 1 << 20;
/// The file the import writes, in the home directory.
pub const TARGET_NAME: &str = ".oxshrc-from-zsh.toml";

// ── lexing (pure) ─────────────────────────────────────────────────────────

/// One piece of a word.
#[derive(Debug, Clone, PartialEq)]
enum Part {
    /// Literal text; `quoted` if it came from quotes or a backslash.
    Lit { text: String, quoted: bool },
    /// `$NAME` or `${NAME}` (only a plain name).
    Var(String),
    /// A `${NAME:=x}` / `${NAME=x}` or an arithmetic expansion that assigns:
    /// evaluated by zsh, and these names may be changed by it.
    Assigns(Vec<String>),
    /// Anything evaluated by zsh: `$(..)`, backquotes, `${..}` with more than a
    /// name, `$'..'`, special parameters. The text says what.
    Dynamic(&'static str),
}

type Word = Vec<Part>;

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Word(Word),
    /// `name=(...)` / `name+=(...)`.
    Array {
        name: String,
        append: bool,
        elems: Vec<Word>,
    },
    Op(&'static str),
    Newline,
}

/// The buffer ends inside a quote, `$(`, an array or after a `\`.
#[derive(Debug, PartialEq)]
struct Open;

const OPS: [&str; 26] = [
    "<<<", "<<-", ";;", ";&", ";|", "&&", "&|", "&!", "&>", "||", "|&", "<<", "<>", "<&", "<(",
    ">>", ">|", ">!", ">&", ">(", ";", "&", "|", "<", ">", "(",
];

fn is_redirection(op: &str) -> bool {
    op.starts_with('<') || op.starts_with('>') || op == "&>"
}

struct Lexer<'a> {
    c: &'a [char],
    i: usize,
    /// Nesting of substitutions being skipped (bounded: no stack overflow).
    nest: usize,
}

/// Deeper nesting is treated like an unclosed construct (never translated).
const MAX_NEST: usize = 32;
/// A logical line longer than this (in physical lines or bytes) stops the
/// translation: re-lexing a growing buffer must stay bounded (I2: no hang).
const MAX_LOGICAL_LINES: usize = 200;
const MAX_LOGICAL_BYTES: usize = 64 * 1024;

impl Lexer<'_> {
    fn peek(&self, k: usize) -> Option<char> {
        self.c.get(self.i + k).copied()
    }

    fn tokens(&mut self) -> Result<Vec<Tok>, Open> {
        let mut out = Vec::new();
        loop {
            match self.peek(0) {
                None => return Ok(out),
                Some(' ' | '\t') => self.i += 1,
                // `\`-newline between tokens is removed, like a blank: the next
                // line starts a token again, so a `#` there is a comment and a
                // blank line stays blank (inside a word it is handled below)
                Some('\\') if self.peek(1) == Some('\n') => self.i += 2,
                Some('\n') => {
                    self.i += 1;
                    out.push(Tok::Newline);
                }
                Some('#') => {
                    // a comment: to the end of the physical line
                    while let Some(ch) = self.peek(0) {
                        if ch == '\n' {
                            break;
                        }
                        self.i += 1;
                    }
                }
                Some(')') => {
                    self.i += 1;
                    out.push(Tok::Op(")"));
                }
                Some(ch) if ";&|<>(".contains(ch) => {
                    let rest: String = self.c[self.i..(self.i + 3).min(self.c.len())]
                        .iter()
                        .collect();
                    let op = OPS
                        .iter()
                        .find(|o| rest.starts_with(**o))
                        .copied()
                        .unwrap_or("?");
                    self.i += op.len().max(1);
                    out.push(Tok::Op(op));
                }
                Some(_) => out.push(self.word()?),
            }
        }
    }

    /// One word (or an array assignment) starting at a non-blank, non-op char.
    fn word(&mut self) -> Result<Tok, Open> {
        let mut parts: Word = Vec::new();
        let mut lit = String::new();
        let mut lit_quoted = false;
        macro_rules! flush {
            () => {
                if !lit.is_empty() {
                    parts.push(Part::Lit {
                        text: std::mem::take(&mut lit),
                        quoted: lit_quoted,
                    });
                }
            };
        }
        macro_rules! push_lit {
            ($s:expr, $q:expr) => {{
                if lit_quoted != $q {
                    flush!();
                    lit_quoted = $q;
                }
                lit.push_str($s);
            }};
        }
        while let Some(ch) = self.peek(0) {
            match ch {
                ' ' | '\t' | '\n' | ';' | '&' | '|' | '<' | '>' | ')' => break,
                '(' => {
                    // `name=(` / `name+=(`: an array assignment
                    let mut w = parts.clone();
                    if !lit.is_empty() {
                        w.push(Part::Lit {
                            text: lit.clone(),
                            quoted: lit_quoted,
                        });
                    }
                    if let Some((name, append)) = array_head(&w) {
                        self.i += 1;
                        return self.array(name, append);
                    }
                    break;
                }
                '\'' => {
                    self.i += 1;
                    let start = self.i;
                    while self.peek(0).is_some_and(|c| c != '\'') {
                        self.i += 1;
                    }
                    if self.peek(0).is_none() {
                        return Err(Open);
                    }
                    let s: String = self.c[start..self.i].iter().collect();
                    self.i += 1;
                    push_lit!(&s, true);
                    // an empty '' still makes a (quoted, empty) word
                    if s.is_empty() {
                        flush!();
                        parts.push(Part::Lit {
                            text: String::new(),
                            quoted: true,
                        });
                    }
                }
                '"' => {
                    self.i += 1;
                    let mut any = false;
                    loop {
                        match self.peek(0) {
                            None => return Err(Open),
                            Some('"') => {
                                self.i += 1;
                                break;
                            }
                            Some('\\') => {
                                match self.peek(1) {
                                    None => return Err(Open),
                                    Some(n @ ('$' | '`' | '"' | '\\')) => {
                                        push_lit!(&n.to_string(), true);
                                    }
                                    Some('\n') => {} // continuation inside quotes
                                    Some(n) => {
                                        push_lit!(&format!("\\{n}"), true);
                                    }
                                }
                                self.i += 2;
                                any = true;
                            }
                            Some('$') => {
                                flush!();
                                let p = self.dollar()?;
                                parts.push(p);
                                any = true;
                            }
                            Some('`') => {
                                flush!();
                                self.backquote()?;
                                parts.push(Part::Dynamic("a backquoted command"));
                                any = true;
                            }
                            Some(n) => {
                                push_lit!(&n.to_string(), true);
                                self.i += 1;
                                any = true;
                            }
                        }
                    }
                    if !any {
                        flush!();
                        parts.push(Part::Lit {
                            text: String::new(),
                            quoted: true,
                        });
                    }
                }
                '\\' => match self.peek(1) {
                    None => return Err(Open),
                    Some('\n') => {
                        // a continuation: the logical line goes on
                        self.i += 2;
                    }
                    Some(n) => {
                        push_lit!(&n.to_string(), true);
                        self.i += 2;
                    }
                },
                '$' => {
                    flush!();
                    let p = self.dollar()?;
                    parts.push(p);
                }
                '`' => {
                    flush!();
                    self.backquote()?;
                    parts.push(Part::Dynamic("a backquoted command"));
                }
                c => {
                    push_lit!(&c.to_string(), false);
                    self.i += 1;
                }
            }
        }
        flush!();
        Ok(Tok::Word(parts))
    }

    /// After `name=(`: the elements up to `)`.
    fn array(&mut self, name: String, append: bool) -> Result<Tok, Open> {
        let mut elems = Vec::new();
        loop {
            match self.peek(0) {
                None => return Err(Open),
                Some(' ' | '\t' | '\n') => self.i += 1,
                Some(')') => {
                    self.i += 1;
                    return Ok(Tok::Array {
                        name,
                        append,
                        elems,
                    });
                }
                Some('#') => {
                    while self.peek(0).is_some_and(|c| c != '\n') {
                        self.i += 1;
                    }
                }
                Some(c) if ";&|<>(".contains(c) => {
                    self.i += 1;
                    elems.push(vec![Part::Dynamic("an operator inside an array")]);
                }
                Some(_) => match self.word()? {
                    Tok::Word(w) => elems.push(w),
                    _ => elems.push(vec![Part::Dynamic("a nested array")]),
                },
            }
        }
    }

    /// At `$`: a variable, or something zsh evaluates.
    fn dollar(&mut self) -> Result<Part, Open> {
        self.i += 1; // `$`
        match self.peek(0) {
            Some('\'') => {
                self.i += 1;
                loop {
                    match self.peek(0) {
                        None => return Err(Open),
                        Some('\\') => self.i += 2,
                        Some('\'') => {
                            self.i += 1;
                            return Ok(Part::Dynamic("a $'...' string"));
                        }
                        Some(_) => self.i += 1,
                    }
                }
            }
            Some('(') => {
                let start = self.i + 1;
                self.balanced('(', ')')?;
                let inner: String = self.c[start..self.i - 1].iter().collect();
                // `$((...))` is arithmetic in this shell, not a subshell
                if inner.starts_with('(') && inner.ends_with(')') {
                    let names = arith_assigned(&inner);
                    if !names.is_empty() {
                        return Ok(Part::Assigns(names));
                    }
                    return Ok(Part::Dynamic("arithmetic $((...))"));
                }
                Ok(Part::Dynamic("a command substitution $(...)"))
            }
            Some('[') => {
                let start = self.i + 1;
                self.balanced('[', ']')?;
                let inner: String = self.c[start..self.i - 1].iter().collect();
                let names = arith_assigned(&inner);
                if !names.is_empty() {
                    return Ok(Part::Assigns(names));
                }
                Ok(Part::Dynamic("arithmetic $[...]"))
            }
            Some('{') => {
                let start = self.i + 1;
                self.balanced('{', '}')?;
                let inner: String = self.c[start..self.i - 1].iter().collect();
                if is_name(&inner) {
                    Ok(Part::Var(inner))
                } else {
                    let names = param_assigned(&inner);
                    if !names.is_empty() {
                        return Ok(Part::Assigns(names));
                    }
                    Ok(Part::Dynamic("a parameter expansion ${...}"))
                }
            }
            Some(c) if c.is_ascii_alphabetic() || c == '_' => {
                let start = self.i;
                while self
                    .peek(0)
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
                {
                    self.i += 1;
                }
                Ok(Part::Var(self.c[start..self.i].iter().collect()))
            }
            Some(c) if "?$#@*-!0123456789".contains(c) => {
                self.i += 1;
                Ok(Part::Dynamic("a special parameter"))
            }
            _ => Ok(Part::Lit {
                text: "$".into(),
                quoted: false,
            }),
        }
    }

    /// At `open`: skip to the matching `close`. Quotes, nested `$(..)`,
    /// `${..}` and backquotes inside are skipped as units, so a `)` or `}` in
    /// them does not end the substitution early.
    fn balanced(&mut self, open: char, close: char) -> Result<(), Open> {
        if self.nest >= MAX_NEST {
            return Err(Open);
        }
        self.nest += 1;
        let r = self.balanced_inner(open, close);
        self.nest -= 1;
        r
    }

    fn balanced_inner(&mut self, open: char, close: char) -> Result<(), Open> {
        let mut depth = 0usize;
        while let Some(ch) = self.peek(0) {
            match ch {
                '\\' => self.i += 2,
                '\'' => {
                    self.i += 1;
                    while self.peek(0).is_some_and(|c| c != '\'') {
                        self.i += 1;
                    }
                    if self.peek(0).is_none() {
                        return Err(Open);
                    }
                    self.i += 1;
                }
                '"' => self.double_quoted()?,
                '`' => self.backquote()?,
                '$' if matches!(self.peek(1), Some('(' | '{' | '[')) => {
                    self.i += 1;
                    let o = self.peek(0).unwrap_or('(');
                    let c = match o {
                        '(' => ')',
                        '{' => '}',
                        _ => ']',
                    };
                    self.balanced(o, c)?;
                }
                c if c == open => {
                    self.i += 1;
                    depth += 1;
                }
                c if c == close => {
                    self.i += 1;
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Ok(());
                    }
                }
                _ => self.i += 1,
            }
        }
        Err(Open)
    }

    /// At `"` inside a substitution: skip to the closing `"`.
    fn double_quoted(&mut self) -> Result<(), Open> {
        self.i += 1;
        loop {
            match self.peek(0) {
                None => return Err(Open),
                Some('\\') => self.i += 2,
                Some('"') => {
                    self.i += 1;
                    return Ok(());
                }
                Some('`') => self.backquote()?,
                Some('$') if matches!(self.peek(1), Some('(' | '{' | '[')) => {
                    self.i += 1;
                    let o = self.peek(0).unwrap_or('(');
                    let c = match o {
                        '(' => ')',
                        '{' => '}',
                        _ => ']',
                    };
                    self.balanced(o, c)?;
                }
                Some(_) => self.i += 1,
            }
        }
    }

    /// At a backquote: skip to the closing one.
    fn backquote(&mut self) -> Result<(), Open> {
        self.i += 1;
        loop {
            match self.peek(0) {
                None => return Err(Open),
                Some('\\') => self.i += 2,
                Some('`') => {
                    self.i += 1;
                    return Ok(());
                }
                Some(_) => self.i += 1,
            }
        }
    }
}

/// Every identifier in `s`.
fn idents(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in s.chars().chain(std::iter::once(' ')) {
        if c.is_ascii_alphanumeric() || c == '_' {
            cur.push(c);
        } else {
            if cur.chars().next().is_some_and(|f| !f.is_ascii_digit()) {
                out.push(std::mem::take(&mut cur));
            }
            cur.clear();
        }
    }
    out
}

/// `${NAME:=x}`, `${NAME=x}`, `${NAME::=x}` (also nested): the names assigned.
fn param_assigned(inner: &str) -> Vec<String> {
    let c: Vec<char> = inner.chars().collect();
    let mut out = Vec::new();
    for (k, ch) in c.iter().enumerate() {
        if *ch == '=' {
            let mut j = k;
            while j > 0 && c[j - 1] == ':' {
                j -= 1;
            }
            let end = j;
            while j > 0 && (c[j - 1].is_ascii_alphanumeric() || c[j - 1] == '_') {
                j -= 1;
            }
            let id: String = c[j..end].iter().collect();
            if is_name(&id) {
                out.push(id);
            }
        }
    }
    out
}

/// Arithmetic that assigns (`=`, `+=`, `++`, ...): every name in it (more than
/// the assigned one: fail closed). Nothing if it only reads.
fn arith_assigned(inner: &str) -> Vec<String> {
    let c: Vec<char> = inner.chars().collect();
    let assigns = c.iter().enumerate().any(|(k, ch)| {
        let prev = k.checked_sub(1).map(|p| c[p]);
        let next = c.get(k + 1).copied();
        match ch {
            '=' => !matches!(prev, Some('=' | '!' | '<' | '>')) && next != Some('='),
            '+' | '-' => next == Some(*ch) || prev == Some(*ch),
            _ => false,
        }
    });
    if assigns { idents(inner) } else { Vec::new() }
}

fn is_name(s: &str) -> bool {
    let mut it = s.chars();
    it.next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && it.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// `NAME=` or `NAME+=` as the whole, unquoted word so far.
fn array_head(w: &Word) -> Option<(String, bool)> {
    let [
        Part::Lit {
            text,
            quoted: false,
        },
    ] = w.as_slice()
    else {
        return None;
    };
    let (name, append) = if let Some(n) = text.strip_suffix("+=") {
        (n, true)
    } else {
        (text.strip_suffix('=')?, false)
    };
    is_name(name).then(|| (name.to_string(), append))
}

fn lex(s: &str) -> Result<Vec<Tok>, Open> {
    let chars: Vec<char> = s.chars().collect();
    Lexer {
        c: &chars,
        i: 0,
        nest: 0,
    }
    .tokens()
}

// ── literal values ───────────────────────────────────────────────────────

/// Unquoted characters that mean the same in zsh and in oxsh's TOML/alias
/// bodies (nothing that globs, expands or splits).
fn safe_unquoted(c: char) -> bool {
    c.is_ascii_alphanumeric() || "_./:,+@%=-".contains(c)
}

/// The literal text of a word, or why it is not literal. A leading unquoted
/// `~` (alone or before `/`) is kept as `~` (zsh and oxsh both expand it there).
fn literal(w: &Word, what: &str) -> Result<String, String> {
    let mut out = String::new();
    for (k, p) in w.iter().enumerate() {
        match p {
            Part::Lit { text, quoted: true } => out.push_str(text),
            Part::Lit {
                text,
                quoted: false,
            } => {
                for (j, c) in text.chars().enumerate() {
                    let at_start = k == 0 && j == 0;
                    if c == '~' && at_start {
                        let next = text.chars().nth(1);
                        if next.is_some_and(|n| n != '/') {
                            return Err(format!("{what} uses `~user`, which is not imported"));
                        }
                        out.push(c);
                    } else if c == '=' && at_start {
                        return Err(format!(
                            "{what} starts with `=` (zsh expands it to a command path)"
                        ));
                    } else if safe_unquoted(c) {
                        out.push(c);
                    } else {
                        return Err(format!(
                            "{what} has an unquoted `{}` (zsh would expand or split it)",
                            esc(&c.to_string())
                        ));
                    }
                }
            }
            Part::Var(v) => return Err(format!("{what} uses the variable ${v}")),
            Part::Dynamic(d) => return Err(format!("{what} uses {d}")),
            Part::Assigns(_) => {
                return Err(format!("{what} uses an expansion that assigns a variable"));
            }
        }
    }
    Ok(out)
}

/// `NAME=VALUE` as one word: the name (unquoted) and the value parts.
fn split_assignment(w: &Word) -> Option<(String, Word)> {
    let Some(Part::Lit {
        text,
        quoted: false,
    }) = w.first()
    else {
        return None;
    };
    let eq = text.find('=')?;
    let name = &text[..eq];
    if !is_name(name) {
        return None;
    }
    let mut value: Word = Vec::new();
    let rest = &text[eq + 1..];
    if !rest.is_empty() {
        value.push(Part::Lit {
            text: rest.to_string(),
            quoted: false,
        });
    }
    value.extend(w[1..].iter().cloned());
    Some((name.to_string(), value))
}

/// A value that starts with `$HOME`/`${HOME}` followed by `/` or nothing:
/// rewritten to start with `~`.
fn home_to_tilde(v: &Word) -> Word {
    if let Some(Part::Var(n)) = v.first()
        && n == "HOME"
    {
        let rest_ok = match v.get(1) {
            None => true,
            Some(Part::Lit { text, .. }) => text.starts_with('/'),
            _ => false,
        };
        if rest_ok {
            let mut out = vec![Part::Lit {
                text: "~".into(),
                quoted: false,
            }];
            out.extend(v[1..].iter().cloned());
            return out;
        }
    }
    v.clone()
}

/// A value whose literal text starts with `~` but where zsh did not expand it
/// (it was quoted): oxsh would expand it, so it is not the same value.
fn quoted_tilde(v: &Word) -> bool {
    let mut it = v.iter().peekable();
    let mut skipped_empty = false;
    // `''~/x`: an empty quoted prefix keeps the `~` from expanding in zsh
    while let Some(Part::Lit { text, quoted: true }) = it.peek() {
        if !text.is_empty() {
            break;
        }
        skipped_empty = true;
        it.next();
    }
    match it.next() {
        Some(Part::Lit { text, quoted: true }) => text.starts_with('~'),
        Some(Part::Lit {
            text,
            quoted: false,
        }) => skipped_empty && text.starts_with('~'),
        _ => false,
    }
}

// ── translation ──────────────────────────────────────────────────────────

/// What `--import-zsh` found.
#[derive(Debug, Default, PartialEq)]
pub struct Import {
    pub aliases: BTreeMap<String, String>,
    pub env: BTreeMap<String, String>,
    pub prepend: Vec<String>,
    pub auto_cd: Option<bool>,
    pub glob: Option<bool>,
    pub ignore_dups: Option<bool>,
    pub vi_mode: Option<bool>,
    /// `(line, what)` for every translated item, in file order.
    pub imported: Vec<(usize, String)>,
    /// `(line, the line's text, why)`.
    pub skipped: Vec<(usize, String, String)>,
    /// Lines that run code zsh-side (source, eval, plugin managers).
    pub runs_code: Vec<usize>,
    /// The line from which the file was not read any more.
    pub stopped_at: Option<usize>,
    /// `source`, `ZSH...=` or `plugins=` at the top level: an oh-my-zsh style
    /// setup, whose plugins and themes are not translated.
    pub framework: bool,
}

impl Import {
    /// How many settings the output holds.
    pub fn count(&self) -> usize {
        self.aliases.len()
            + self.env.len()
            + self.prepend.len()
            + [self.auto_cd, self.glob, self.ignore_dups, self.vi_mode]
                .iter()
                .flatten()
                .count()
    }
}

/// What a command that could not be translated may change. A translated
/// value for any of these is dropped (fail closed: when in doubt, drop).
#[derive(Debug, Clone, PartialEq)]
enum Target {
    Alias(String),
    /// A pattern given to `unalias -m`, `unhash`, ...: every alias it may match.
    AliasGlob(String),
    AllAliases,
    Env(String),
    EnvGlob(String),
    /// Every exported variable and every PATH entry.
    AllEnv,
    Path,
    /// One of `shell.auto_cd`, `shell.glob`, `history.ignore_dups`,
    /// `prompt.vi_mode`.
    Opt(&'static str),
    AllOpts,
}

const OPT_KEYS: [&str; 4] = [
    "shell.auto_cd",
    "shell.glob",
    "history.ignore_dups",
    "prompt.vi_mode",
];

#[derive(Default)]
struct State {
    aliases: BTreeMap<String, (String, usize)>,
    env: BTreeMap<String, (String, usize)>,
    /// One block per translated line, in file order; the last block goes first.
    /// Kept as a log and flattened (with one set) in `finish`, so N lines cost
    /// O(N), not O(N^2).
    prepend: Vec<Vec<(String, usize)>>,
    opts: BTreeMap<&'static str, (bool, usize)>,
    imported: Vec<(usize, String)>,
    skipped: Vec<(usize, String, String)>,
    runs_code: Vec<usize>,
    stopped_at: Option<usize>,
    framework: bool,
}

const MANAGED_ENV: [&str; 22] = [
    "HISTFILE", "HISTSIZE", "SAVEHIST", "PS1", "PS2", "PS3", "PS4", "PROMPT", "RPROMPT", "RPS1",
    "ZDOTDIR", "FPATH", "IFS", "PWD", "OLDPWD", "SHLVL", "SHELL", "HOME", "USER", "LOGNAME",
    "TERM", "CDPATH",
];

/// Environment variables that change how other programs are loaded or run:
/// the dynamic loader (`LD_*`, `DYLD_*`), startup files of other shells
/// (`BASH_ENV`, `ENV`), a command run before each prompt (`PROMPT_COMMAND`),
/// and word splitting (`IFS`). Not imported, for security.
fn loader_env(name: &str) -> Option<String> {
    let why = if name.starts_with("LD_") || name.starts_with("DYLD_") {
        "changes how programs are loaded (dynamic loader)"
    } else if matches!(name, "BASH_ENV" | "ENV") {
        "names a startup file that other shells run"
    } else if name == "PROMPT_COMMAND" {
        "runs a command before each prompt in bash"
    } else if name == "IFS" {
        "changes how shells split words"
    } else {
        return None;
    };
    Some(format!("`{}` {why}; not imported (security)", esc(name)))
}

const RUNS_CODE: [&str; 12] = [
    "source", ".", "eval", "antigen", "zplug", "zinit", "zi", "zgen", "zgenom", "znap", "sheldon",
    "zcomet",
];

const RESERVED: [&str; 24] = [
    "if",
    "then",
    "else",
    "elif",
    "fi",
    "case",
    "esac",
    "for",
    "while",
    "until",
    "do",
    "done",
    "select",
    "repeat",
    "foreach",
    "end",
    "function",
    "time",
    "coproc",
    "{",
    "}",
    "!",
    "[[",
    "nocorrect",
];

fn short(s: &str) -> String {
    let e = esc(s.trim());
    if e.chars().count() > 120 {
        format!("{}...", e.chars().take(120).collect::<String>())
    } else {
        e
    }
}

impl State {
    fn skip(&mut self, line: usize, text: &str, why: impl Into<String>, targets: &[Target]) {
        self.skipped.push((line, short(text), why.into()));
        for t in targets {
            self.invalidate(t, line);
        }
    }

    /// A later line that could not be translated may change `t`: an earlier
    /// translated value for it is not what zsh ends up with. The reason names
    /// what was dropped.
    fn invalidate(&mut self, t: &Target, by: usize) {
        let why = |what: &str, bulk: bool| {
            let more = if bulk {
                " (a pattern or option that covers it)"
            } else {
                ""
            };
            format!("{what}: dropped, line {by} changes it{more} and could not be translated")
        };
        let mut log: Vec<(usize, String, String)> = Vec::new();
        match t {
            Target::Alias(_) | Target::AliasGlob(_) | Target::AllAliases => {
                let bulk = !matches!(t, Target::Alias(_));
                let hit: Vec<String> = self
                    .aliases
                    .keys()
                    .filter(|k| match t {
                        Target::Alias(n) => *k == n,
                        Target::AliasGlob(p) => glob_match(p, k),
                        _ => true,
                    })
                    .cloned()
                    .collect();
                for k in hit {
                    if let Some((_, l)) = self.aliases.remove(&k) {
                        log.push((
                            l,
                            format!("alias {}", esc(&k)),
                            why(&format!("alias {}", esc(&k)), bulk),
                        ));
                    }
                }
            }
            Target::Env(_) | Target::EnvGlob(_) | Target::AllEnv => {
                let bulk = !matches!(t, Target::Env(_));
                let hit: Vec<String> = self
                    .env
                    .keys()
                    .filter(|k| match t {
                        Target::Env(n) => *k == n,
                        Target::EnvGlob(p) => glob_match(p, k),
                        _ => true,
                    })
                    .cloned()
                    .collect();
                for k in hit {
                    if let Some((_, l)) = self.env.remove(&k) {
                        log.push((
                            l,
                            format!("export {}", esc(&k)),
                            why(&format!("variable {}", esc(&k)), bulk),
                        ));
                    }
                }
                let path_hit = match t {
                    Target::EnvGlob(p) => glob_match(p, "PATH") || glob_match(p, "path"),
                    Target::AllEnv => true,
                    _ => false,
                };
                if path_hit {
                    self.drop_path(by, true, &mut log);
                }
            }
            Target::Path => self.drop_path(by, false, &mut log),
            Target::Opt(_) | Target::AllOpts => {
                let bulk = matches!(t, Target::AllOpts);
                for key in OPT_KEYS {
                    let hit = match t {
                        Target::Opt(k) => *k == key,
                        _ => true,
                    };
                    if hit && let Some((_, l)) = self.opts.remove(key) {
                        log.push((
                            l,
                            format!("option {key}"),
                            why(&format!("option {key}"), bulk),
                        ));
                    }
                }
            }
        }
        self.skipped.extend(log);
    }

    fn drop_path(&mut self, by: usize, bulk: bool, log: &mut Vec<(usize, String, String)>) {
        let more = if bulk {
            " (a pattern or option that covers it)"
        } else {
            ""
        };
        for (d, l) in std::mem::take(&mut self.prepend).into_iter().flatten() {
            log.push((
                l,
                format!("PATH entry {}", esc(&d)),
                format!(
                    "PATH entry: dropped, line {by} changes it{more} and could not be translated"
                ),
            ));
        }
    }

    fn add_prepend(&mut self, dirs: Vec<String>, line: usize) {
        self.prepend
            .push(dirs.into_iter().map(|d| (d, line)).collect());
    }

    /// The directories, later lines first, each at its first (= latest) place.
    fn flat_prepend(&mut self) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for (d, _) in std::mem::take(&mut self.prepend)
            .into_iter()
            .rev()
            .flatten()
        {
            if !seen.contains(&d) {
                seen.insert(d.clone());
                out.push(d);
            }
        }
        out
    }

    fn finish(mut self) -> Import {
        self.skipped.sort_by_key(|s| s.0);
        let prepend = self.flat_prepend();
        Import {
            aliases: self.aliases.into_iter().map(|(k, v)| (k, v.0)).collect(),
            env: self.env.into_iter().map(|(k, v)| (k, v.0)).collect(),
            prepend,
            auto_cd: self.opts.get("shell.auto_cd").map(|v| v.0),
            glob: self.opts.get("shell.glob").map(|v| v.0),
            ignore_dups: self.opts.get("history.ignore_dups").map(|v| v.0),
            vi_mode: self.opts.get("prompt.vi_mode").map(|v| v.0),
            imported: self.imported,
            skipped: self.skipped,
            runs_code: self.runs_code,
            stopped_at: self.stopped_at,
            framework: self.framework,
        }
    }
}

/// The plain text of a word, if it is unquoted literal text.
fn plain(w: &Tok) -> Option<&str> {
    match w {
        Tok::Word(p) => match p.as_slice() {
            [
                Part::Lit {
                    text,
                    quoted: false,
                },
            ] => Some(text),
            _ => None,
        },
        _ => None,
    }
}

/// A small matcher for `unalias -m` / `unset -m` patterns: `*` and `?`. A
/// pattern with any other glob feature matches everything (fail closed).
fn glob_match(pat: &str, name: &str) -> bool {
    if pat.chars().any(|c| "[{(|^#~<\\".contains(c)) {
        return true;
    }
    let (p, n): (Vec<char>, Vec<char>) = (pat.chars().collect(), name.chars().collect());
    let (mut pi, mut ni, mut star, mut mark) = (0, 0, None, 0);
    while ni < n.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == n[ni]) && p[pi] != '*' {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ni;
            pi += 1;
        } else if let Some(sp) = star {
            pi = sp + 1;
            mark += 1;
            ni = mark;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|c| *c == '*')
}

/// The target for a variable name (zsh ties the lowercase array to the
/// uppercase variable: `path`/`PATH`, `manpath`/`MANPATH`, ...).
fn env_target(name: &str) -> Target {
    match name {
        "PATH" | "path" => Target::Path,
        "manpath" | "cdpath" | "fpath" | "mailpath" | "module_path" => {
            Target::Env(name.to_ascii_uppercase())
        }
        n => Target::Env(n.to_string()),
    }
}

/// The text of a word if it has no expansion in it (quotes do not matter).
fn lit_text(w: &Word) -> Option<String> {
    let mut s = String::new();
    for p in w {
        match p {
            Part::Lit { text, .. } => s.push_str(text),
            _ => return None,
        }
    }
    Some(s)
}

enum WName {
    /// The word starts with this identifier (a name, `A=1`, `A[1]=2`, `A+=x`).
    Ident(String),
    /// A literal that does not start with an identifier (`-r`, `?prompt`, `1`).
    Plain,
    /// Starts with an expansion: it can name anything.
    Unknown,
}

fn word_name(w: &Word) -> WName {
    match w.first() {
        None => WName::Plain,
        Some(Part::Lit { text, .. }) => {
            let id: String = text
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if id.chars().next().is_some_and(|c| !c.is_ascii_digit()) {
                WName::Ident(id)
            } else {
                WName::Plain
            }
        }
        Some(_) => WName::Unknown,
    }
}

/// `NAME=`, `NAME+=`, `NAME[...]=` (also with a quoted name): the name.
fn assign_name(w: &Word) -> Option<String> {
    let mut head = String::new();
    for p in w {
        match p {
            Part::Lit { text, .. } => head.push_str(text),
            _ => break,
        }
    }
    let eq = head.find('=')?;
    let mut name = &head[..eq];
    name = name.strip_suffix('+').unwrap_or(name);
    if let Some(b) = name.find('[') {
        name = &name[..b];
    }
    is_name(name).then(|| name.to_string())
}

/// The word is unquoted literal text.
fn unquoted_lit(w: &Tok) -> bool {
    matches!(w, Tok::Word(parts) if parts.iter().all(|p| matches!(p, Part::Lit { quoted: false, .. })))
}

/// `1=2`: a `=` whose left side is not a variable name. zsh takes it as a
/// command name, but not one that a following `&` can rely on here.
fn looks_like_assignment(w: &Tok) -> bool {
    let Tok::Word(parts) = w else { return false };
    let Some(Part::Lit {
        text,
        quoted: false,
    }) = parts.first()
    else {
        return false;
    };
    text.find('=')
        .is_some_and(|i| i > 0 && !is_name(text[..i].strip_suffix('+').unwrap_or(&text[..i])))
}

/// A word like `-r` / `+o` (literal, starts with a sign).
fn flag_text(w: &Tok) -> Option<String> {
    let Tok::Word(w) = w else { return None };
    let t = lit_text(w)?;
    (t.len() > 1 && (t.starts_with('-') || t.starts_with('+'))).then_some(t)
}

/// The variables a word assigns through an expansion (`${A:=x}`, `$((A=1))`).
fn assigns_in(t: &Tok, out: &mut Vec<Target>) {
    let words: Vec<&Word> = match t {
        Tok::Word(w) => vec![w],
        Tok::Array { elems, .. } => elems.iter().collect(),
        _ => return,
    };
    for w in words {
        for p in w {
            if let Part::Assigns(names) = p {
                out.extend(names.iter().map(|n| env_target(n)));
            }
        }
    }
}

const DECL: [&str; 7] = [
    "export", "typeset", "declare", "local", "readonly", "integer", "float",
];
/// Commands that assign to the variables named by their arguments.
const SETTERS: [&str; 7] = [
    "read",
    "vared",
    "getopts",
    "printf",
    "mapfile",
    "readarray",
    "zparseopts",
];

/// The option an `setopt`/`unsetopt` argument may change.
fn opt_target(raw: &str) -> Option<Target> {
    let norm: String = raw.to_ascii_lowercase().replace('_', "");
    let norm = norm.strip_prefix("no").unwrap_or(&norm);
    match norm {
        "autocd" => Some(Target::Opt("shell.auto_cd")),
        "glob" => Some(Target::Opt("shell.glob")),
        "histignoredups" => Some(Target::Opt("history.ignore_dups")),
        // `setopt vi` / `setopt emacs` switch the keymap
        "vi" | "emacs" => Some(Target::Opt("prompt.vi_mode")),
        _ => None,
    }
}

/// What one command (no separators) may set, for invalidation. Never used to
/// add anything. Over-approximates on purpose.
fn targets_of(cmd: &[Tok]) -> Vec<Target> {
    let mut t = Vec::new();
    for tok in cmd {
        assigns_in(tok, &mut t);
    }
    let mut words = cmd;
    let mut loop_var = false;
    while let Some(first) = words.first()
        && plain(first).is_some_and(|w| RESERVED.contains(&w))
    {
        loop_var |= matches!(plain(first), Some("for" | "select" | "foreach"));
        words = &words[1..];
    }
    if loop_var && let Some(Tok::Word(w)) = words.first() {
        match word_name(w) {
            WName::Ident(n) => t.push(env_target(&n)),
            WName::Unknown => t.push(Target::AllEnv),
            WName::Plain => {}
        }
    }
    // prefix assignments: `A=1 B+=x cmd`, `"A"=2`, `a[1]=x`, `a=(..)`
    let mut k = 0;
    while k < words.len() {
        match &words[k] {
            Tok::Array { name, .. } => t.push(env_target(name)),
            Tok::Word(w) => match assign_name(w) {
                Some(n) => t.push(env_target(&n)),
                None => break,
            },
            _ => break,
        }
        k += 1;
    }
    let Some(Tok::Word(head)) = words.get(k) else {
        return t;
    };
    let name = lit_text(head).unwrap_or_default();
    let args = &words[k + 1..];
    let arg_words = || {
        args.iter().filter_map(|a| match a {
            Tok::Word(w) => Some(w),
            _ => None,
        })
    };
    match name.as_str() {
        n if DECL.contains(&n) || SETTERS.contains(&n) => {
            for a in args {
                if let Tok::Array { name, .. } = a {
                    t.push(env_target(name));
                    continue;
                }
                if flag_text(a).is_some() {
                    continue;
                }
                if let Tok::Word(w) = a {
                    match word_name(w) {
                        WName::Ident(n) => t.push(env_target(&n)),
                        WName::Unknown => t.push(Target::AllEnv),
                        WName::Plain => {}
                    }
                }
            }
        }
        "unset" => {
            let mut patterns = false;
            for a in args {
                if let Some(f) = flag_text(a) {
                    patterns |= f.contains('m');
                    continue;
                }
                let Tok::Word(w) = a else { continue };
                match (patterns, lit_text(w), word_name(w)) {
                    (true, Some(p), _) => t.push(Target::EnvGlob(p)),
                    (true, None, _) | (_, _, WName::Unknown) => t.push(Target::AllEnv),
                    (false, _, WName::Ident(n)) => t.push(env_target(&n)),
                    _ => {}
                }
            }
        }
        "let" => {
            for w in arg_words() {
                for p in w {
                    match p {
                        Part::Lit { text, .. } => {
                            t.extend(idents(text).iter().map(|n| env_target(n)));
                        }
                        Part::Var(v) => t.push(env_target(v)),
                        _ => {}
                    }
                }
                if lit_text(w).is_none() && w.iter().any(|p| matches!(p, Part::Dynamic(_))) {
                    t.push(Target::AllEnv);
                }
            }
        }
        "alias" | "unalias" | "unhash" | "disable" => {
            let mut patterns = name != "alias";
            for a in args {
                if let Some(f) = flag_text(a) {
                    if f.contains('a') {
                        t.push(Target::AllAliases);
                    }
                    patterns |= f.contains('m');
                    continue;
                }
                let Tok::Word(w) = a else { continue };
                match lit_text(w) {
                    None => t.push(Target::AllAliases),
                    Some(text) => {
                        let nm = text.split('=').next().unwrap_or("").to_string();
                        if patterns && nm.chars().any(|c| "*?[".contains(c)) {
                            t.push(Target::AliasGlob(nm));
                        } else {
                            t.push(Target::Alias(nm));
                        }
                    }
                }
            }
        }
        "setopt" | "unsetopt" => {
            for a in args {
                match a {
                    Tok::Word(w) => match lit_text(w) {
                        Some(text) if !text.starts_with('-') && !text.starts_with('+') => {
                            t.extend(opt_target(&text));
                        }
                        _ => t.push(Target::AllOpts),
                    },
                    _ => t.push(Target::AllOpts),
                }
            }
        }
        "set" => {
            // flags before `--`; after it the words are positional parameters
            let flags = args
                .iter()
                .take_while(|a| !matches!(a, Tok::Word(w) if lit_text(w).as_deref() == Some("--")))
                .any(|a| flag_text(a).is_some());
            if flags {
                t.push(Target::AllOpts);
            }
        }
        "emulate" => t.push(Target::AllOpts),
        "bindkey" => {
            let unknown = arg_words().any(|w| lit_text(w).is_none());
            let switches = args
                .iter()
                .filter_map(flag_text)
                .any(|f| f.chars().skip(1).any(|c| "veAND".contains(c)));
            if unknown || switches {
                t.push(Target::Opt("prompt.vi_mode"));
            }
        }
        _ => {}
    }
    t
}

/// `(( ... ))`: every name inside may be assigned.
fn arith_targets(toks: &[Tok]) -> Vec<Target> {
    let mut t = Vec::new();
    let mut i = 0;
    while i + 1 < toks.len() {
        if matches!(toks[i], Tok::Op("(")) && matches!(toks[i + 1], Tok::Op("(")) {
            let mut depth = 0usize;
            let mut j = i;
            while j < toks.len() {
                match &toks[j] {
                    Tok::Op("(") => depth += 1,
                    Tok::Op(")") => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            break;
                        }
                    }
                    Tok::Word(w) => {
                        for p in w {
                            match p {
                                Part::Lit { text, .. } => {
                                    t.extend(idents(text).iter().map(|n| env_target(n)));
                                }
                                Part::Var(v) => t.push(env_target(v)),
                                Part::Dynamic(_) => t.push(Target::AllEnv),
                                Part::Assigns(ns) => {
                                    t.extend(ns.iter().map(|n| env_target(n)));
                                }
                            }
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            i = j;
        }
        i += 1;
    }
    t
}

/// Everything a logical line that is skipped as a whole may set.
fn line_targets(toks: &[Tok]) -> Vec<Target> {
    let mut t: Vec<Target> = commands(toks).iter().flat_map(|c| targets_of(c)).collect();
    t.extend(arith_targets(toks));
    t
}

/// For a line that cannot be lexed: every `name=`/`name+=` in its text.
fn raw_targets(text: &str) -> Vec<Target> {
    let c: Vec<char> = text.chars().collect();
    let mut t = Vec::new();
    for (k, ch) in c.iter().enumerate() {
        if *ch == '=' {
            let mut end = k;
            if end > 0 && c[end - 1] == '+' {
                end -= 1;
            }
            let mut j = end;
            while j > 0 && (c[j - 1].is_ascii_alphanumeric() || c[j - 1] == '_') {
                j -= 1;
            }
            let id: String = c[j..end].iter().collect();
            if is_name(&id) {
                t.push(env_target(&id));
            }
        }
    }
    t
}

/// Split a token list into commands at every separator (for invalidation of
/// lines that are skipped as a whole).
fn commands(toks: &[Tok]) -> Vec<Vec<Tok>> {
    let mut out = vec![Vec::new()];
    let mut skip_next = false;
    for t in toks {
        match t {
            Tok::Op(op) if is_redirection(op) => skip_next = true,
            Tok::Op(_) | Tok::Newline => out.push(Vec::new()),
            _ if skip_next => skip_next = false,
            _ => out.last_mut().unwrap().push(t.clone()),
        }
    }
    out.retain(|c| !c.is_empty());
    out
}

/// Block structure for one logical line: returns the new stack or why it
/// cannot be followed.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Block {
    If,
    Case,
    Loop,
    Foreach,
    Brace,
    Paren,
}

/// What a logical line ends with, when a command on a later line belongs to it.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Header {
    /// `name()`: the next command is the function body (one command).
    Function,
    /// short-form `repeat N`: the next command is the repeated sublist.
    Repeat,
}

/// Follow the block structure of one logical line. `pending` is the header a
/// previous line ended with, if any. `Ok(Some(_))` when the line ends with a
/// header whose command (function body or repeated sublist) is on a later line.
///
/// zsh grammar (Shell Grammar, "Complex commands"):
/// `function word ... [ () ] [ term ] sublist` and `word ... () [ term ] command`,
/// where `term` is one or more newline or `;`. So after a header, `;` and
/// newlines do not end it: the next command is the body, on the same line or a
/// later one. A command on the same line after the term is the body.
/// For `function word ...` without `()`, the words are all function names
/// until a term: `function f alias zz=b` defines `f`, `alias` and `zz=b`, and
/// the body is the next command (checked with zsh 5.9).
///
/// A header followed by something that is not a term (`&`, `&&`, `|`, `||`, a
/// redirection) is not a form the grammar lists (`&`, `|`, `&&` are parse
/// errors in zsh; a redirection is stored with the function). Fail closed: it
/// is treated like a term, so the next command is taken as the body and skipped.
///
/// `repeat N sublist` (short form, always accepted by zsh 5.9) is handled the
/// same way. `repeat N do list done` is the long form and uses the block stack.
fn follow(
    toks: &[Tok],
    stack: &mut Vec<Block>,
    pending: Option<Header>,
    open: &mut OpenCmd,
    cond: &mut bool,
) -> Result<Option<Header>, String> {
    let mut at_cmd = true;
    // after a function header, before its body
    let mut fn_pend = false;
    // the pending header is the `()` form, whose body is required
    let mut pend_paren = false;
    // a redirection after that header (`f() >x`) is a complete definition
    let mut redir_after_header = false;
    // after `repeat`: 1 = count expected, 2 = count seen, before the sublist
    let mut rep = if pending == Some(Header::Repeat) {
        2u8
    } else {
        0
    };
    // `(` that did not open a subshell (`for ((`, `[[ ( a ) ]]`, `function f()`)
    let mut loose = 0usize;
    // allow list: the body of a `name()` header from the previous line cannot
    // start with `!`, `coproc` or `[[` (zsh: error). The pending header does
    // not record the `()` form, so `function f` followed by `!` stops too
    // (over-skip, fail closed).
    if pending == Some(Header::Function)
        && matches!(
            toks.iter()
                .find(|t| !matches!(t, Tok::Newline))
                .and_then(plain),
            Some("!" | "coproc" | "[[")
        )
    {
        return Err("an unrecognized function definition".into());
    }
    // allow list: a command has started since the last point where a command
    // is expected (start of the line, `;`, `&`, `&&`, `||`, `|`, `{`, `(`,
    // `then`, `do`, `else`, `)`, `;;`, ...). A control operator there has no
    // command before it: zsh reports a parse error (`a; &`, `a & &`, `{ & }`,
    // `time &`, `case x in a) & ;;`).
    let mut cmd_seen = false;
    // allow list: a real command word (not only assignments or redirections)
    // has started. zsh rejects `&`, `&|`, `&!` after an assignment-only or
    // redirection-only command (`x=1 &`, `>x &`), but accepts `&&`, `||`, `|`.
    let mut cmd_word = false;
    let mut paren_cmd = false;
    // inside a `[[ ... ]]` / `(( ... ))` that follows assignments only
    let mut arg_group = false;
    let mut prev_close_paren = false;
    // the `repeat N` count is not a command
    let mut count_word = false;
    // start of the current simple command (after the last separator)
    let mut cmd_start = 0usize;
    // the current command is the sublist of a short `repeat N`
    let mut repeat_mod = pending == Some(Header::Repeat);
    // allow list: a `repeat` whose sublist is a function definition is not
    // modelled (the body of the function may be on the next line)
    if let Some(r) = toks.iter().position(|t| plain(t) == Some("repeat"))
        && toks[r + 1..].iter().enumerate().any(|(n, t)| {
            (matches!(t, Tok::Op("("))
                && matches!(toks[r + 1 + n + 1..].first(), Some(Tok::Op(")"))))
                || plain(t) == Some("function")
        })
    {
        return Err("an unrecognized function definition (after `repeat`)".into());
    }
    let mut i = 0;
    while i < toks.len() {
        let top = stack.last().copied();
        let in_case = top == Some(Block::Case);
        // `name()` at a command position
        // A function header, recognised in one pass by `header_end`.
        let header_to = if at_cmd && matches!(toks[i], Tok::Word(_)) {
            if plain(&toks[i]) == Some("function") {
                header_end(toks, i + 1, true)
            } else if starts_block_or_brace(&toks[i]) {
                None
            } else {
                header_end(toks, i, false)
            }
        } else {
            None
        };
        if let Some(end) = header_to {
            let kw = plain(&toks[i]) == Some("function");
            // allow list: prefixes of the header, and what follows it
            if repeat_mod || rep > 0 {
                return Err("an unrecognized function definition (a `repeat` before it)".into());
            }
            let mut k = cmd_start.min(i);
            if matches!(plain(&toks[i]), Some("time" | "!" | "coproc")) {
                return Err("an unrecognized function definition (a modifier before it)".into());
            }
            while k < i {
                let allowed = match &toks[k] {
                    Tok::Word(_) => {
                        !matches!(plain(&toks[k]), Some("time" | "!" | "coproc" | "repeat"))
                    }
                    Tok::Op(op) => is_redirection(op) && !matches!(*op, "<(" | ">("),
                    _ => false,
                };
                if !allowed {
                    return Err("an unrecognized function definition (a modifier before it)".into());
                }
                k += 1;
            }
            // what follows the header on the same line: `;` is a term; the end
            // of the line, a body opener (`{`, `(`), a redirection, or a command
            // word is a body. A control operator (`&&`, `||`, `|`, `|&`, `&`) is
            // a zsh parse error after `name()`.
            let mut m = end;
            while matches!(toks.get(m), Some(Tok::Op(";"))) {
                m += 1;
            }
            if let Some(t) = toks.get(m) {
                let bad = match t {
                    Tok::Op(op) => {
                        !(is_redirection(op) && !matches!(*op, "<(" | ">(")) && !matches!(*op, "(")
                    }
                    _ => false,
                };
                if bad && !kw {
                    return Err("an unrecognized function definition".into());
                }
                // `!`, `coproc` and `[[` cannot start the body of `name()` in zsh
                if !kw && matches!(plain(t), Some("!" | "coproc" | "[[")) {
                    return Err("an unrecognized function definition".into());
                }
                if bad && kw && matches!(t, Tok::Op("&" | "&|" | "&!")) {
                    return Err("an unrecognized function definition".into());
                }
            }
            // allow list: a function definition in the condition of `if`, `elif`,
            // `while` or `until` (before `then`/`do`) stops (over-skip when the
            // definition has its body and `then`/`do` follows)
            if *cond {
                return Err(
                    "a function definition in the condition of `if`/`while`/`until`".into(),
                );
            }
            pend_paren = !kw;
            fn_pend = true;
            rep = 0;
            at_cmd = true;
            // `header_end` returns past at least the first token, so the loop
            // always moves forward; the guard keeps it so if that ever breaks.
            debug_assert!(end > i, "function header made no progress at token {i}");
            i = end.max(i + 1);
            continue;
        }
        match &toks[i] {
            Tok::Newline => {
                at_cmd = true;
                cmd_start = i + 1;
                cmd_seen = false;
                cmd_word = false;
            }
            Tok::Op(";") if fn_pend || rep > 0 => {
                cmd_start = i + 1;
                cmd_seen = false;
                cmd_word = false;
            } // a term
            Tok::Op(";") => {
                at_cmd = true;
                cmd_start = i + 1;
                repeat_mod = false;
                cmd_seen = false;
                cmd_word = false;
            }
            // allow list: `()` that is not part of a recognized header (for
            // example `for x in f()`) is not modelled
            Tok::Op("(") if matches!(toks.get(i + 1), Some(Tok::Op(")"))) => {
                return Err("an unrecognized function definition".into());
            }
            // `(( ... ))` that is an argument (`x=1 (( 1 )) &`): its words
            // are not command words
            Tok::Op("(")
                if !cmd_word && !at_cmd && matches!(toks.get(i + 1), Some(Tok::Op("("))) =>
            {
                let mut j = i + 2;
                while j < toks.len()
                    && !(matches!(toks[j], Tok::Op(")"))
                        && matches!(toks.get(j + 1), Some(Tok::Op(")"))))
                {
                    j += 1;
                }
                if j >= toks.len() {
                    return Err("a `((` without a matching `))`".into());
                }
                i = j + 2;
                at_cmd = false;
                continue;
            }
            Tok::Op("(") => {
                if at_cmd {
                    open.command();
                }
                // a subshell in command position is a command; one that is an
                // argument (`x=1 ( : ) &`) is not
                paren_cmd = at_cmd && !in_case;
                if at_cmd && !in_case {
                    stack.push(Block::Paren);
                } else if !in_case {
                    loose += 1;
                }
                at_cmd = true;
                cmd_start = i + 1;
                fn_pend = false;
                rep = 0;
            }
            Tok::Op(")") => {
                if (in_case || top == Some(Block::Paren) || loose == 0)
                    && !open.closer_ok(fn_pend && pend_paren && !redir_after_header)
                {
                    return Err(open.why(fn_pend && pend_paren && !redir_after_header));
                }
                if loose > 0 && top != Some(Block::Paren) {
                    loose -= 1;
                    if loose == 0 && !paren_cmd {
                        // closed an argument subshell (`x=1 ( : ) &`)
                        cmd_word = false;
                    }
                } else if top == Some(Block::Paren) {
                    stack.pop();
                    cmd_seen = true; // `( ... )` is a command
                    // an argument subshell does not make the command before
                    // it a command word (`x=1 ( : ) &`)
                    cmd_word = paren_cmd;
                } else if !in_case {
                    return Err("a `)` without a matching `(`".into());
                } else {
                    cmd_seen = false;
                    cmd_word = false; // `case` pattern
                }
                at_cmd = true;
                cmd_start = i + 1;
            }
            Tok::Op(op @ (";;" | ";&" | ";|")) => {
                if !in_case {
                    return Err(format!("a `{op}` outside a `case`"));
                }
                if !open.closer_ok(fn_pend && pend_paren && !redir_after_header) {
                    return Err(open.why(fn_pend && pend_paren && !redir_after_header));
                }
                at_cmd = true;
                cmd_seen = false;
                cmd_word = false;
            }
            Tok::Op(op) if is_redirection(op) => {
                // a redirection can be the whole body of `f()`
                if fn_pend {
                    redir_after_header = true;
                }
                open.command();
                cmd_seen = true;
                i += 1; // the file name
            }
            Tok::Op(op) => {
                if matches!(*op, "&" | "&|" | "&!" | "|" | "|&" | "&&" | "||")
                    && !cmd_seen
                    && !(fn_pend && !pend_paren)
                {
                    return Err(format!("a `{op}` without a command before it"));
                }
                if matches!(*op, "&" | "&|" | "&!") && !cmd_word && !(fn_pend && !pend_paren) {
                    return Err(format!(
                        "a `{op}` after a command without a command word (only assignments or redirections)"
                    ));
                }
                // `&`, `&&`, `|`, `||`: fail closed, a pending header stays pending
                if matches!(*op, "|" | "|&") {
                    open.pipe = true;
                }
                at_cmd = true;
                cmd_start = i + 1;
                repeat_mod = false;
                cmd_seen = false;
                cmd_word = false;
            }
            Tok::Array { .. } => {
                open.command();
                cmd_seen = true;
                at_cmd = false;
                fn_pend = false;
                rep = 0;
            }
            w @ Tok::Word(_) => {
                let p = plain(w).unwrap_or("\u{0}");
                let was_at_cmd = at_cmd;
                let closes = matches!(
                    p,
                    "}" | "fi" | "done" | "esac" | "else" | "elif" | "then" | "do"
                ) || (p == "end" && top == Some(Block::Foreach));
                if was_at_cmd && closes {
                    if !open.closer_ok(fn_pend && pend_paren && !redir_after_header) {
                        return Err(open.why(fn_pend && pend_paren && !redir_after_header));
                    }
                } else if was_at_cmd && !(fn_pend || rep > 0) {
                    open.command();
                }
                let pop = |stack: &mut Vec<Block>, want: Block, kw: &str| {
                    if stack.last() == Some(&want) {
                        stack.pop();
                        Ok(())
                    } else {
                        Err(format!("`{kw}` without a matching opening"))
                    }
                };
                if p == "do" && rep > 0 {
                    // long form `repeat N do list done` (the `do` may follow the count)
                    stack.push(Block::Loop);
                    rep = 0;
                    at_cmd = true;
                } else if p == "}"
                    && stack.last() != Some(&Block::Brace)
                    && !stack.contains(&Block::Brace)
                {
                    // allow list: an unquoted `}` word with no open `{` is a
                    // zsh parse error, in command position or as an argument
                    // (`echo }`)
                    return Err("a `}` without a matching `{`".into());
                } else if p == "}" && stack.last() == Some(&Block::Brace) {
                    stack.pop();
                    at_cmd = false;
                    cmd_seen = true; // `{ ... }` is a command
                    cmd_word = true;
                } else if p == "{" && (at_cmd || fn_pend || rep > 0) {
                    stack.push(Block::Brace);
                    at_cmd = true;
                    cmd_start = i + 1;
                    cmd_seen = false;
                    cmd_word = false;
                } else if at_cmd {
                    match p {
                        "if" => stack.push(Block::If),
                        "fi" => pop(stack, Block::If, "fi")?,
                        "case" => stack.push(Block::Case),
                        "esac" => pop(stack, Block::Case, "esac")?,
                        "for" | "while" | "until" | "select" => stack.push(Block::Loop),
                        // short form `repeat N sublist`; `do` makes it the long form
                        "repeat" => rep = 1,
                        "foreach" => stack.push(Block::Foreach),
                        "done" => pop(stack, Block::Loop, "done")?,
                        "end" if top == Some(Block::Foreach) => {
                            stack.pop();
                        }
                        // in a `case` these can be patterns; elsewhere they
                        // must belong to a block that is open
                        "then" | "else" | "elif" if !in_case && top != Some(Block::If) => {
                            return Err(format!("`{p}` without a matching `if`"));
                        }
                        "do" if !in_case && top != Some(Block::Loop) => {
                            return Err("`do` without a matching loop".into());
                        }
                        "end" if !in_case => {
                            return Err("`end` without a matching `foreach`".into());
                        }
                        "}" => return Err("`}` without a matching opening".into()),
                        _ => {}
                    }
                    at_cmd = matches!(
                        p,
                        "if" | "then" | "else" | "elif" | "do" | "while" | "until" | "!" | "time"
                    );
                } else {
                    at_cmd = false;
                }
                if matches!(p, "time" | "!" | "coproc" | "nocorrect" | "noglob") && was_at_cmd {
                    // prefixes: the command is still expected
                } else if count_word {
                    count_word = false;
                } else {
                    cmd_seen = true;
                }
                // an assignment (`x=1`, `x+=1`, `x[1]=2`) is not a command word
                let assign = matches!(w, Tok::Word(wd) if assign_name(wd).is_some())
                    // a file-descriptor prefix (`2>x`) is not a command word
                    || (at_cmd_fd(p)
                        && matches!(toks.get(i + 1), Some(Tok::Op(op)) if is_redirection(op)));
                // only a word that can be a command counts: not a reserved
                // word (`do`, `then`, `repeat`, ...), `[[`, `((`, nor a word
                // like `1=2` that only looks like an assignment
                if arg_group {
                    // inside a `[[ ... ]]` or `(( ... ))` that is an argument
                    if unquoted_lit(w) && matches!(p, "]]") || (p == ")" && prev_close_paren) {
                        arg_group = false;
                    }
                    prev_close_paren = p == ")";
                    at_cmd = false;
                    i += 1;
                    continue;
                }
                if !cmd_word && unquoted_lit(w) && p == "[[" {
                    arg_group = true;
                    prev_close_paren = false;
                    at_cmd = false;
                    i += 1;
                    continue;
                }
                let not_command = (unquoted_lit(w)
                    && (RESERVED.contains(&p) || matches!(p, "[[" | "((")))
                    || looks_like_assignment(w);
                if !assign
                    && !not_command
                    && !count_word
                    && !(matches!(p, "time" | "!" | "coproc" | "nocorrect" | "noglob")
                        && was_at_cmd)
                {
                    cmd_word = true;
                }
                // a reserved word that starts a new command after it
                if was_at_cmd
                    && matches!(
                        p,
                        "if" | "then"
                            | "else"
                            | "elif"
                            | "do"
                            | "while"
                            | "until"
                            | "!"
                            | "time"
                            | "}"
                            | "fi"
                            | "done"
                            | "esac"
                            | "end"
                    )
                {
                    cmd_start = i + 1;
                }
                // condition of `if`/`elif`/`while`/`until`: from the keyword to
                // `then`/`do` (or the end of the construct)
                if was_at_cmd {
                    match p {
                        "if" | "elif" | "while" | "until" => *cond = true,
                        "then" | "do" | "else" | "fi" | "done" => *cond = false,
                        _ => {}
                    }
                }
                // a reserved word after which a new command is expected
                if was_at_cmd && matches!(p, "{" | "then" | "else" | "elif" | "do") {
                    cmd_seen = false;
                    cmd_word = false;
                }
                if was_at_cmd && matches!(p, "}" | "fi" | "done" | "esac" | "end") {
                    cmd_seen = true; // the compound command is complete
                }
                if was_at_cmd && matches!(p, "fi" | "done" | "esac" | "end") {
                    cmd_word = true;
                }
                if p == "repeat" && (was_at_cmd || (unquoted_lit(w) && !cmd_word)) {
                    // `repeat` in command position, or after assignments only
                    // (`x=1 repeat 2 &`): the next word is its count
                    rep = 1;
                } else if rep == 1 {
                    rep = 2; // the count
                    count_word = true;
                } else if rep == 2 {
                    rep = 0; // the sublist on the same line
                    repeat_mod = true;
                }
                // a command after the header is its body, unless the word is only
                // the fd of a redirection (`f() 2>/dev/null`)
                let fd = at_cmd_fd(p)
                    && matches!(toks.get(i + 1), Some(Tok::Op(op)) if is_redirection(op));
                if !fd {
                    fn_pend = false;
                }
            }
        }
        i += 1;
    }
    if fn_pend && pend_paren && !redir_after_header {
        open.body = true;
    }
    Ok(if fn_pend {
        Some(Header::Function)
    } else if rep == 2 {
        Some(Header::Repeat)
    } else {
        None
    })
}

/// A word that opens or closes block structure, or starts a compound command,
/// is never part of a function header (precommands such as `time`, `!`,
/// `nocorrect`, `noglob` and `command` are not in this list: `time f()` defines `f`).
fn starts_block_or_brace(t: &Tok) -> bool {
    matches!(
        plain(t),
        Some(
            "if" | "then"
                | "else"
                | "elif"
                | "fi"
                | "case"
                | "esac"
                | "for"
                | "while"
                | "until"
                | "do"
                | "done"
                | "select"
                | "repeat"
                | "foreach"
                | "end"
                | "{"
                | "}"
                | "[["
        )
    )
}

/// One pass over the tokens of a simple command that may be a function header:
/// `name ... () `, or, for `function` (`keyword`), `[-T] name ...`, with
/// redirections (an operator and its target word) allowed between the words
/// (`f >x g()`, `f 2>/dev/null g()`, `function f >x`).
///
/// Returns the index just past the header (past the `()` if there is one), or
/// `None` if this is not a header. Only words and redirections are accepted
/// before `()`; any other token (an operator, a newline, an array assignment, a
/// `(` that is not `()`) ends the scan. Structural guarantee: every iteration
/// consumes at least one token (`j` grows) or leaves the loop, and a returned
/// `Some(end)` always has `end > from`, except for `function` without names
/// (`end == from`, and the caller's `from` is already past `function`).
///
/// Fail closed: a `{` inside the names is taken as a name (over-skips); for
/// `function`, a `{` word is the body's opening brace and ends the names.
/// Process substitution (`<(`, `>(`) is not a redirection target here: it ends
/// the scan, so no header is found (residual: the next line is then not
/// recognised as a body).
fn header_end(toks: &[Tok], from: usize, keyword: bool) -> Option<usize> {
    let mut j = from;
    if keyword && matches!(toks.get(j).and_then(plain), Some("-T")) {
        j += 1;
    }
    while j < toks.len() {
        let before = j;
        match &toks[j] {
            Tok::Word(w) => {
                if keyword && plain_word(w) == Some("{") {
                    break;
                }
                j += 1;
            }
            Tok::Op(op) if is_redirection(op) && !matches!(*op, "<(" | ">(") => {
                // the operator and its target word
                j += 1;
                if matches!(toks.get(j), Some(Tok::Word(_))) {
                    j += 1;
                } else {
                    break;
                }
            }
            Tok::Op("(") if matches!(toks.get(j + 1), Some(Tok::Op(")"))) => {
                return Some(j + 2);
            }
            _ => break,
        }
        debug_assert!(j > before, "header scan made no progress");
        if j <= before {
            break;
        }
    }
    if keyword { Some(j) } else { None }
}

fn plain_word(w: &Word) -> Option<&str> {
    match w.as_slice() {
        [
            Part::Lit {
                text,
                quoted: false,
            },
        ] => Some(text),
        _ => None,
    }
}

/// A word of digits only (a possible file-descriptor prefix).
fn at_cmd_fd(p: &str) -> bool {
    !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())
}

/// The last token of a logical line, ignoring `;` and newlines: is it a
/// `&&`, `||`, `|` or `|&`? zsh then continues the list (or pipeline) on the
/// next line. A trailing `&` does not continue.
fn ends_with_continuation(toks: &[Tok]) -> bool {
    toks.iter()
        .rev()
        .find(|t| !matches!(t, Tok::Op(";") | Tok::Newline))
        .is_some_and(|t| matches!(t, Tok::Op("&&" | "||" | "|" | "|&")))
}

/// Commands that zsh requires but that have not come yet, kept across logical
/// lines: the body of a `name()` definition, or the right side of a `|`/`|&`.
/// A block cannot end (`}`, `fi`, `done`, `esac`, `;;`, `)`, `else`, `elif`)
/// while one of them is missing: zsh reports a parse error and stops.
#[derive(Debug, Default)]
struct OpenCmd {
    body: bool,
    pipe: bool,
}

impl OpenCmd {
    /// A command (or a redirection, which can be a `name()` body) starts.
    fn command(&mut self) {
        self.body = false;
        self.pipe = false;
    }

    fn closer_ok(&self, body_pending_here: bool) -> bool {
        !self.body && !self.pipe && !body_pending_here
    }

    fn why(&self, body_pending_here: bool) -> String {
        if self.body || body_pending_here {
            "a `name()` function definition without its body".into()
        } else {
            "a `|` without a command after it".into()
        }
    }
}

/// Here-documents started on a line: `(delimiter, strip leading tabs)`.
fn heredocs(toks: &[Tok]) -> Result<Vec<(String, bool)>, String> {
    let mut v = Vec::new();
    // spec v2.8: `<<` inside an arithmetic command `(( ... ))` is a shift
    let mut arith: Vec<bool> = vec![false; toks.len()];
    let mut k = 0;
    while k + 1 < toks.len() {
        if toks[k] == Tok::Op("(") && toks[k + 1] == Tok::Op("(") {
            // find matching `))` at depth 0
            let mut depth = 0usize;
            let mut m = k + 2;
            let mut end = None;
            while m < toks.len() {
                match &toks[m] {
                    Tok::Op("(") => depth += 1,
                    Tok::Op(")") => {
                        if depth > 0 {
                            depth -= 1;
                        } else if toks.get(m + 1) == Some(&Tok::Op(")")) {
                            end = Some(m + 1);
                            break;
                        } else {
                            break;
                        }
                    }
                    _ => {}
                }
                m += 1;
            }
            if let Some(e) = end {
                for a in arith.iter_mut().take(e + 1).skip(k) {
                    *a = true;
                }
                k = e + 1;
                continue;
            }
        }
        k += 1;
    }
    for (k, t) in toks.iter().enumerate() {
        if arith[k] {
            continue;
        }
        if let Tok::Op(op @ ("<<" | "<<-")) = t {
            let Some(Tok::Word(w)) = toks.get(k + 1) else {
                return Err("a here-document without a delimiter".into());
            };
            let mut d = String::new();
            for p in w {
                match p {
                    Part::Lit { text, .. } => d.push_str(text),
                    _ => return Err("a here-document whose delimiter is not literal".into()),
                }
            }
            v.push((d, *op == "<<-"));
        }
    }
    Ok(v)
}

/// Why a logical line with an empty block stack is not a list of simple
/// commands, if it is not.
fn not_simple(toks: &[Tok]) -> Option<String> {
    for (k, t) in toks.iter().enumerate() {
        match t {
            Tok::Op(";") | Tok::Newline => {}
            Tok::Op("&&" | "||") => return Some("a conditional (`&&`/`||`)".into()),
            Tok::Op("|" | "|&") => return Some("a pipe".into()),
            Tok::Op("&" | "&|" | "&!") => return Some("a background command".into()),
            Tok::Op("<<" | "<<-") => return Some("a here-document".into()),
            Tok::Op(op) if is_redirection(op) => return Some("a redirection".into()),
            Tok::Op("(" | ")") => {
                return Some(if k > 0 {
                    "a function definition or a subshell".into()
                } else {
                    "a subshell".into()
                });
            }
            Tok::Op(op) => return Some(format!("`{op}`")),
            Tok::Word(_) => {
                if let Some(p) = plain(t)
                    && RESERVED.contains(&p)
                    && (k == 0 || matches!(toks[k - 1], Tok::Op(";") | Tok::Newline))
                {
                    return Some(format!("a `{p}` construct"));
                }
            }
            Tok::Array { .. } => {}
        }
    }
    None
}

/// Translate the text of a zshrc. Pure: no file, no process, no expansion.
/// Does the text contain a command substitution `$(...)`, a backtick
/// substitution or a `${(...)` parameter expansion that spans a line break?
/// Plain quotes and `$((...))` arithmetic do not count. Fail closed: when in
/// doubt the answer is `true`.
fn multiline_substitution(text: &str) -> bool {
    let c: Vec<char> = text.chars().collect();
    // what is open, innermost last
    #[derive(Clone, Copy, PartialEq)]
    enum Ctx {
        Top,
        Dq,
        Sq,
        Sub { started: usize, backtick: bool },
    }
    let mut st = vec![Ctx::Top];
    let mut line = 0usize;
    let mut i = 0usize;
    while i < c.len() {
        let ch = c[i];
        if ch == '\n' {
            line += 1;
        }
        let top = *st.last().unwrap_or(&Ctx::Top);
        if top == Ctx::Sq {
            if ch == '\'' {
                st.pop();
            }
            i += 1;
            continue;
        }
        if ch == '\\' {
            if c.get(i + 1) == Some(&'\n') {
                line += 1;
            }
            i += 2;
            continue;
        }
        match top {
            Ctx::Dq => {
                if ch == '"' {
                    st.pop();
                    i += 1;
                    continue;
                }
            }
            Ctx::Sub { backtick: true, .. } if ch == '`' => {
                if let Some(Ctx::Sub { started, .. }) = st.pop()
                    && started != line
                {
                    return true;
                }
                i += 1;
                continue;
            }
            Ctx::Sub {
                backtick: false, ..
            } if ch == ')' => {
                if let Some(Ctx::Sub { started, .. }) = st.pop()
                    && started != line
                {
                    return true;
                }
                i += 1;
                continue;
            }
            _ => {}
        }
        // openers, in Top, Dq and Sub contexts
        if ch == '\'' && top != Ctx::Dq {
            st.push(Ctx::Sq);
        } else if ch == '"' {
            if top == Ctx::Dq {
                st.pop();
            } else {
                st.push(Ctx::Dq);
            }
        } else if ch == '`' {
            st.push(Ctx::Sub {
                started: line,
                backtick: true,
            });
        } else if ch == '$' && c.get(i + 1) == Some(&'(') {
            if c.get(i + 2) == Some(&'(') {
                // arithmetic: not tracked, but a newline inside is harmless
                i += 3;
                continue;
            }
            st.push(Ctx::Sub {
                started: line,
                backtick: false,
            });
            i += 2;
            continue;
        } else if ch == '$' && c.get(i + 1) == Some(&'{') && c.get(i + 2) == Some(&'(') {
            // `${(` flags: the expansion ends at `}`; treat it like a substitution
            st.push(Ctx::Sub {
                started: line,
                backtick: false,
            });
            i += 3;
            continue;
        } else if ch == '('
            && matches!(
                top,
                Ctx::Sub {
                    backtick: false,
                    ..
                }
            )
        {
            // nested parentheses inside a substitution: track as a substitution
            st.push(Ctx::Sub {
                started: line,
                backtick: false,
            });
        }
        i += 1;
    }
    // an unclosed substitution that reached a later line
    st.iter()
        .any(|x| matches!(x, Ctx::Sub { started, .. } if *started != line))
}

pub fn translate(input: &[u8]) -> Import {
    translate_until(input, None)
}

/// [`translate`], but as if the file ended before line `limit`: when the
/// built-in checks have not stopped earlier, translation stops at `limit`
/// with the reason `why`, and the lines from there on are handled exactly as
/// after any other stop (what they visibly set is dropped above).
fn translate_until(input: &[u8], limit: Option<(usize, &str)>) -> Import {
    let mut st = State::default();
    let mut stack: Vec<Block> = Vec::new();
    let mut opened_at: Option<usize> = None;
    // a header (`f()` / `function f`, or short-form `repeat N`) whose command
    // starts on a later line
    let mut fn_pending: Option<(usize, Header)> = None;
    // inside the condition of `if`/`elif`/`while`/`until` (before `then`/`do`)
    let mut cond = false;
    // the previous logical line ended with `&&`, `||`, `|` or `|&`
    let mut cont_from: Option<usize> = None;
    // a `name()` body or a `|` right side that zsh still requires
    let mut open = OpenCmd::default();
    let mut note_pending: Option<(usize, usize)> = None; // (skipped index, line)
    let mut pending_heredocs: std::collections::VecDeque<(String, bool, usize)> =
        Default::default();
    let mut buf = String::new();
    let mut buf_start = 0usize;
    let mut buf_bad: Option<&'static str> = None;
    let mut stop: Option<String> = None;
    // the first and last non-blank line after the translation stopped
    let mut rest: Option<(usize, usize)> = None;

    let mut lines: Vec<&[u8]> = input.split(|b| *b == b'\n').collect();
    if lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    for (idx, raw) in lines.iter().enumerate() {
        let n = idx + 1;
        let raw_with_cr = raw;
        let ends_with_cr = raw.ends_with(b"\r");
        let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
        let text = String::from_utf8_lossy(raw);
        if stop.is_none()
            && let Some((l, why)) = limit
            && n >= l
        {
            st.stopped_at = Some(n);
            stop = Some(why.to_string());
            st.skip(n, &text, why.to_string(), &[]);
        }
        if stop.is_some() {
            if !text.trim().is_empty() {
                rest = Some((rest.map_or(n, |r: (usize, usize)| r.0), n));
                // best effort: what an unread line visibly sets is dropped above
                if text.len() <= MAX_LOGICAL_BYTES {
                    let targets = match lex(&text) {
                        Ok(toks) => line_targets(&toks),
                        Err(Open) => raw_targets(&text),
                    };
                    for t in targets {
                        st.invalidate(&t, n);
                    }
                }
            }
            continue;
        }
        // here-document body: data, never commands
        if let Some((d, tabs, from)) = pending_heredocs.front().cloned() {
            // spec v2.8: zsh does not ignore a trailing `\r` on the delimiter line
            let body = String::from_utf8_lossy(raw_with_cr);
            let cmp = if tabs {
                body.trim_start_matches('\t')
            } else {
                &body
            };
            if cmp == d {
                pending_heredocs.pop_front();
            }
            st.skipped.push((
                n,
                short(&text),
                format!("part of the here-document started on line {from}"),
            ));
            continue;
        }
        let bad = if std::str::from_utf8(raw).is_err() {
            Some("not valid UTF-8")
        } else if raw.contains(&0) {
            Some("contains a NUL byte")
        } else {
            None
        };
        if buf.is_empty() {
            buf_start = n;
            buf_bad = None;
        } else {
            buf.push('\n');
        }
        buf_bad = buf_bad.or(bad);
        buf.push_str(&text);
        let toks = match lex(&buf) {
            Ok(t) => t,
            Err(Open) => {
                if n + 1 - buf_start >= MAX_LOGICAL_LINES || buf.len() >= MAX_LOGICAL_BYTES {
                    let why = format!(
                        "not followed: a quote, substitution or continuation from line {buf_start} is not closed within {MAX_LOGICAL_LINES} lines / {} KiB",
                        MAX_LOGICAL_BYTES / 1024
                    );
                    st.skip(
                        buf_start,
                        buf.lines().next().unwrap_or(""),
                        why.clone(),
                        &raw_targets(&buf),
                    );
                    st.stopped_at = Some(n);
                    stop = Some(why);
                    buf.clear();
                }
                continue; // goes on on the next line
            }
        };
        let logical = std::mem::take(&mut buf);
        let multi = n > buf_start;
        let first_line_text = logical.lines().next().unwrap_or("").to_string();

        let was_empty = stack.is_empty();
        let carried = if was_empty {
            fn_pending.map(|(_, h)| h)
        } else {
            None
        };
        let header = match follow(&toks, &mut stack, carried, &mut open, &mut cond) {
            Ok(h) => h,
            Err(why) => {
                st.stopped_at = Some(n);
                stop = Some(format!("not followed: line {n} has {why}"));
                st.skip(
                    buf_start,
                    &first_line_text,
                    stop.clone().unwrap(),
                    &line_targets(&toks),
                );
                continue;
            }
        };
        // spec v2.9: `\r` is an ordinary byte in zsh, so a `\r` right after
        // the delimiter word belongs to the delimiter (`cat <<EOF\r`)
        let cr_toks;
        let hd_toks = if ends_with_cr {
            match lex(&format!("{logical}\r")) {
                Ok(t) => {
                    cr_toks = t;
                    &cr_toks
                }
                Err(Open) => &toks,
            }
        } else {
            &toks
        };
        match heredocs(hd_toks) {
            Ok(h) => {
                for (d, t) in h {
                    pending_heredocs.push_back((d, t, n));
                }
            }
            Err(why) => {
                st.stopped_at = Some(n);
                stop = Some(format!("not followed: line {n} has {why}"));
                st.skip(
                    buf_start,
                    &first_line_text,
                    stop.clone().unwrap(),
                    &line_targets(&toks),
                );
                continue;
            }
        }
        let all_targets = line_targets(&toks);
        // allow list: a `$(...)`, backtick or `${(...)` substitution that spans
        // lines is not followed (its contents may hold a parse error); stop
        if multi && multiline_substitution(&logical) {
            st.stopped_at = Some(n);
            stop = Some(format!(
                "not followed: lines {buf_start}-{n} have a substitution that spans lines"
            ));
            st.skip(
                buf_start,
                &first_line_text,
                stop.clone().unwrap(),
                &all_targets,
            );
            continue;
        }
        if toks.is_empty() {
            continue; // blank or comment
        }
        // a line of only `;` is a term, not a command: it does not use up a
        // pending function body or repeated sublist
        if toks
            .iter()
            .all(|t| matches!(t, Tok::Op(";") | Tok::Newline))
        {
            st.skip(buf_start, &first_line_text, "an empty command (`;`)", &[]);
            continue;
        }
        // a logical line that starts with a control operator (`&`, `|`, `&&`,
        // `||`, ...), whatever follows it: zsh reports a parse error and stops.
        // A line of only `;` is handled above; `;` followed by a command is
        // valid and stays.
        if matches!(
            toks.iter().find(|t| !matches!(t, Tok::Newline)),
            Some(Tok::Op("&" | "&|" | "&!" | "|" | "|&" | "&&" | "||"))
        ) || (matches!(
            toks.iter().find(|t| !matches!(t, Tok::Newline)),
            Some(Tok::Op(";"))
        ) && !toks
            .iter()
            .all(|t| matches!(t, Tok::Op(";") | Tok::Newline)))
        {
            st.stopped_at = Some(n);
            // `;` is a separator, not a control operator
            let what = if matches!(
                toks.iter().find(|t| !matches!(t, Tok::Newline)),
                Some(Tok::Op(";"))
            ) {
                "a separator"
            } else {
                "an operator"
            };
            stop = Some(format!("not followed: line {n} starts with {what}"));
            st.skip(
                buf_start,
                &first_line_text,
                stop.clone().unwrap(),
                &all_targets,
            );
            continue;
        }
        // a previous logical line ended with `&&`, `||`, `|` or `|&`: this
        // command continues it (blank, comment and `;` lines do not count).
        // Fail closed: the continuation is always skipped, in every context.
        let cont_here = cont_from;
        // (index, len) of the skipped-entry reason of `cont_from`, completed
        // with "; continues on line N" once the continuation line is known
        if let Some(from) = cont_here
            && let Some((idx, line)) = note_pending.take()
            && line == from
            && let Some(entry) = st.skipped.get_mut(idx)
            && entry.0 == from
        {
            entry
                .2
                .push_str(&format!("; continues on line {buf_start}"));
        }
        let skipped_before = st.skipped.len();
        let ends_cont = ends_with_continuation(&toks);
        cont_from = ends_cont.then_some(buf_start);
        note_pending = ends_cont.then_some((skipped_before, buf_start));
        // The command after a function header is its body, whatever it is.
        let body_of = if was_empty { fn_pending.take() } else { None };
        // (a header inside an open block: that block's lines are skipped as a
        // whole, so nothing is pending afterwards)
        if let Some(h) = header
            && was_empty
            && stack.is_empty()
        {
            fn_pending = Some((buf_start, h));
        }
        if !was_empty {
            let from = opened_at.unwrap_or(buf_start);
            st.skip(
                buf_start,
                &first_line_text,
                format!("inside a function, condition or loop (from line {from})"),
                &all_targets,
            );
            if stack.is_empty() {
                opened_at = None;
            }
            continue;
        }
        if let Some((from, h)) = body_of {
            if !stack.is_empty() {
                opened_at = Some(from);
            }
            let what = match h {
                Header::Function => {
                    format!("the body of the function defined on line {from}")
                }
                Header::Repeat => format!("the sublist of the `repeat` on line {from}"),
            };
            st.skip(buf_start, &first_line_text, what, &all_targets);
            continue;
        }
        if !stack.is_empty() {
            opened_at = Some(buf_start);
            st.skip(
                buf_start,
                &first_line_text,
                "starts a function, condition or loop",
                &all_targets,
            );
            continue;
        }
        if let Some(from) = cont_here {
            st.skip(
                buf_start,
                &first_line_text,
                format!("continues the `&&`/`||`/`|` list on line {from}"),
                &all_targets,
            );
            continue;
        }
        if let Some(why) = buf_bad {
            st.skip(buf_start, &first_line_text, why, &all_targets);
            continue;
        }
        if multi {
            st.skip(
                buf_start,
                &first_line_text,
                format!("spans lines {buf_start}-{n} (a continuation or a multi-line quote)"),
                &all_targets,
            );
            continue;
        }
        if let Some(why) = not_simple(&toks) {
            st.skip(buf_start, &first_line_text, why, &all_targets);
            continue;
        }
        for cmd in commands(&toks) {
            simple(&mut st, n, &first_line_text, &cmd);
        }
    }
    if let (Some(why), Some((a, b))) = (&stop, rest) {
        st.skipped.push((
            a,
            String::new(),
            format!("lines {a}-{b}, the rest of the file, are not read ({why})"),
        ));
    }
    if stop.is_none() {
        if !buf.is_empty() {
            st.skip(
                buf_start,
                buf.lines().next().unwrap_or(""),
                "not followed: the file ends inside a quote, substitution or continuation",
                &[],
            );
        }
        if let Some((d, _, from)) = pending_heredocs.front() {
            st.skip(
                *from,
                "",
                format!(
                    "the here-document started here never ends (no `{}` line)",
                    esc(d)
                ),
                &[],
            );
        }
        if let Some((from, h)) = fn_pending {
            let what = match h {
                Header::Function => "a function is defined here but its body never comes",
                Header::Repeat => "a `repeat` is here but its sublist never comes",
            };
            st.skip(from, "", what, &[]);
        }
        if !stack.is_empty() {
            let from = opened_at.unwrap_or(0);
            st.skip(from, "", "a block started here never ends", &[]);
        }
    }
    st.finish()
}

/// One simple command at the top level.
fn simple(st: &mut State, n: usize, text: &str, cmd: &[Tok]) {
    let targets = targets_of(cmd);
    let Some(first) = cmd.first() else { return };
    let name = plain(first);
    match name {
        Some("alias") => alias(st, n, text, &cmd[1..]),
        Some("unalias") => {
            for w in &cmd[1..] {
                match plain(w) {
                    Some(a)
                        if !a.starts_with('-')
                            && !a.starts_with('+')
                            && !a.chars().any(|c| "*?[".contains(c)) =>
                    {
                        if st.aliases.remove(a).is_some() {
                            st.imported.push((n, format!("unalias {}", esc(a))));
                        }
                    }
                    _ => {
                        st.skip(n, text, "an `unalias` option or pattern", &targets);
                        break;
                    }
                }
            }
        }
        Some("export") => export(st, n, text, &cmd[1..]),
        Some("setopt" | "unsetopt") => setopt(st, n, text, name == Some("setopt"), &cmd[1..]),
        Some("bindkey") => match cmd.get(1).and_then(plain) {
            Some(m @ ("-v" | "-e")) if cmd.len() == 2 => {
                st.opts.insert("prompt.vi_mode", (m == "-v", n));
                st.imported
                    .push((n, format!("bindkey {m} -> prompt.vi_mode")));
            }
            _ => st.skip(
                n,
                text,
                "a key binding (only `bindkey -v`/`-e` is imported)",
                &targets,
            ),
        },
        Some(c) if RUNS_CODE.contains(&c) => {
            if matches!(c, "source" | ".") {
                st.framework |= cmd.iter().any(|t| {
                    matches!(t, Tok::Word(w) if w.iter().any(|p| {
                        matches!(p, Part::Lit { text, .. } if text.contains("oh-my-zsh"))
                    }))
                });
            }
            st.runs_code.push(n);
            st.skip(n, text, format!("`{c}` runs code; it is not followed"), &[]);
        }
        _ => {
            // assignments only?
            let all_assign = cmd.iter().all(|t| match t {
                Tok::Word(w) => split_assignment(w).is_some(),
                Tok::Array { .. } => true,
                _ => false,
            });
            if all_assign {
                for t in cmd {
                    assignment(st, n, text, t);
                }
            } else {
                let what = name
                    .map(|c| format!("the command `{}` is not imported", esc(c)))
                    .unwrap_or_else(|| "a command that is not plain text".into());
                st.skip(n, text, what, &targets);
            }
        }
    }
}

/// A bare `NAME=VALUE` or `name=(...)` (not exported).
fn assignment(st: &mut State, n: usize, text: &str, t: &Tok) {
    match t {
        Tok::Array {
            name,
            append,
            elems,
        } => {
            st.framework |= name == "plugins";
            if name != "path" {
                st.skip(
                    n,
                    text,
                    format!("the array `{}` is not imported", esc(name)),
                    &[env_target(name)],
                );
                return;
            }
            if *append {
                st.skip(n, text, "`path+=(...)` appends; oxsh can only prepend", &[]);
                return;
            }
            path_elements(st, n, text, elems, "path");
        }
        Tok::Word(w) => {
            let (name, value) = split_assignment(w).expect("checked");
            st.framework |= name.starts_with("ZSH");
            if name == "PATH" {
                path_value(st, n, text, &value);
            } else {
                st.skip(
                    n,
                    text,
                    format!("`{}` is a shell variable here (not exported)", esc(&name)),
                    &[env_target(&name)],
                );
            }
        }
        _ => {}
    }
}

fn alias(st: &mut State, n: usize, text: &str, args: &[Tok]) {
    if args.is_empty() {
        st.skip(n, text, "`alias` without a definition", &[]);
        return;
    }
    if args
        .iter()
        .any(|a| plain(a).is_some_and(|p| p.starts_with('-') || p.starts_with('+')))
    {
        st.skip(
            n,
            text,
            "an `alias` option (global, suffix, ...)",
            &targets_of_alias(args),
        );
        return;
    }
    for a in args {
        let Tok::Word(w) = a else {
            st.skip(n, text, "an array in `alias`", &[]);
            continue;
        };
        // the name: unquoted literal text before the first `=`
        let Some(Part::Lit {
            text: head,
            quoted: false,
        }) = w.first()
        else {
            st.skip(
                n,
                text,
                "an alias name that is quoted or not literal",
                &targets_of_alias(args),
            );
            continue;
        };
        let Some(eq) = head.find('=') else {
            st.skip(n, text, "`alias NAME` without a value", &[]);
            continue;
        };
        let name = head[..eq].to_string();
        let target = [Target::Alias(name.clone())];
        let ok_name = !name.is_empty()
            && !name.starts_with('-')
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "_.,+@%-".contains(c));
        if !ok_name {
            st.skip(
                n,
                text,
                format!("the alias name `{}` is not imported", esc(&name)),
                &target,
            );
            continue;
        }
        let mut value: Word = Vec::new();
        if eq + 1 < head.len() {
            value.push(Part::Lit {
                text: head[eq + 1..].to_string(),
                quoted: false,
            });
        }
        value.extend(w[1..].iter().cloned());
        let body = match literal(&value, "the alias body") {
            Ok(b) => b,
            Err(why) => {
                st.skip(n, text, why, &target);
                continue;
            }
        };
        if let Err(why) = check_alias_body(&body) {
            st.skip(n, text, format!("alias {}: {why}", esc(&name)), &target);
            continue;
        }
        st.imported.push((n, format!("alias {}", esc(&name))));
        st.aliases.insert(name, (body, n));
    }
}

fn targets_of_alias(args: &[Tok]) -> Vec<Target> {
    let mut v = vec![Tok::Word(vec![Part::Lit {
        text: "alias".into(),
        quoted: false,
    }])];
    v.extend(args.iter().cloned());
    targets_of(&v)
}

/// An alias body is parsed as code by zsh and by oxsh: only plain words of
/// characters that mean the same in both are imported (I1: no text becomes an
/// operator, a glob, a quote or an expansion).
fn check_alias_body(body: &str) -> Result<(), String> {
    if body.is_empty() {
        return Err("an empty body".into());
    }
    if body.ends_with(' ') || body.ends_with('\t') {
        return Err("a trailing space (zsh then expands the next word as an alias too)".into());
    }
    let words: Vec<&str> = body.split(' ').filter(|w| !w.is_empty()).collect();
    if let Some(w) = words.first()
        && let Some(eq) = w.find('=')
        && is_name(&w[..eq])
    {
        return Err(format!(
            "the body starts with an assignment (`{}`)",
            esc(&w[..=eq])
        ));
    }
    if let Some(m) = words
        .first()
        .filter(|w| ["noglob", "nocorrect", "builtin", "command", "exec", "-"].contains(w))
    {
        return Err(format!("the zsh precommand `{m}`"));
    }
    for w in &words {
        for (j, c) in w.chars().enumerate() {
            if c == '%' {
                return Err("the body has `%` (job or prompt syntax in zsh)".into());
            }
            let ok = safe_unquoted(c) && !(j == 0 && c == '=')
                || (c == '~' && j == 0 && w.chars().nth(1).is_none_or(|x| x == '/'));
            if !ok {
                return Err(format!(
                    "the body has `{}`, which is shell syntax (copy it by hand if oxsh supports it)",
                    esc(&c.to_string())
                ));
            }
        }
    }
    Ok(())
}

fn export(st: &mut State, n: usize, text: &str, args: &[Tok]) {
    let all = {
        let mut v = vec![Tok::Word(vec![Part::Lit {
            text: "export".into(),
            quoted: false,
        }])];
        v.extend(args.iter().cloned());
        targets_of(&v)
    };
    if args.is_empty() {
        st.skip(n, text, "`export` without a definition", &[]);
        return;
    }
    if args
        .iter()
        .any(|a| plain(a).is_some_and(|p| p.starts_with('-') || p.starts_with('+')))
    {
        st.skip(n, text, "an `export` option", &all);
        return;
    }
    for a in args {
        match a {
            Tok::Array { name, .. } => {
                st.skip(
                    n,
                    text,
                    format!("the array `{}` is not imported", esc(name)),
                    &[env_target(name)],
                );
            }
            Tok::Word(w) => {
                let Some((name, value)) = split_assignment(w) else {
                    let why = match lit_text(w).as_deref() {
                        Some(t) if t.contains('=') => {
                            let head = t.split('=').next().unwrap_or("");
                            let base = head.strip_suffix('+').unwrap_or(head);
                            let base = base.split('[').next().unwrap_or(base);
                            if is_name(base) {
                                format!(
                                    "`{}` is an append or an element assignment (not imported)",
                                    esc(head)
                                )
                            } else {
                                format!("`{}` is not a valid variable name", esc(head))
                            }
                        }
                        _ => "`export NAME` without a value exports what is already there"
                            .to_string(),
                    };
                    let mut one = vec![Tok::Word(vec![Part::Lit {
                        text: "export".into(),
                        quoted: false,
                    }])];
                    one.push(a.clone());
                    st.skip(n, text, why, &targets_of(&one));
                    continue;
                };
                if name == "PATH" {
                    path_value(st, n, text, &value);
                    continue;
                }
                st.framework |= name.starts_with("ZSH");
                let target = [env_target(&name)];
                if let Some(why) = loader_env(&name) {
                    st.skip(n, text, why, &target);
                    continue;
                }
                if matches!(
                    name.as_str(),
                    "path" | "manpath" | "cdpath" | "fpath" | "mailpath" | "module_path"
                ) {
                    st.skip(
                        n,
                        text,
                        format!(
                            "`{}` is tied to `{}` by zsh (set that one; arrays are not imported)",
                            esc(&name),
                            name.to_ascii_uppercase()
                        ),
                        &target,
                    );
                    continue;
                }
                if MANAGED_ENV.contains(&name.as_str()) || name.starts_with("ZSH") {
                    st.skip(
                        n,
                        text,
                        format!("`{}` is managed by the shell or is zsh-only", esc(&name)),
                        &target,
                    );
                    continue;
                }
                if value
                    .iter()
                    .any(|p| matches!(p, Part::Lit { text, quoted: false } if text.contains(":~")))
                {
                    st.skip(
                        n,
                        text,
                        format!(
                            "{}: a `~` after `:` (zsh may expand it, oxsh does not)",
                            esc(&name)
                        ),
                        &target,
                    );
                    continue;
                }
                if quoted_tilde(&value) {
                    st.skip(
                        n,
                        text,
                        format!(
                            "{}: a quoted `~` (zsh keeps it, oxsh would expand it)",
                            esc(&name)
                        ),
                        &target,
                    );
                    continue;
                }
                match literal(
                    &home_to_tilde(&value),
                    &format!("the value of {}", esc(&name)),
                ) {
                    Ok(v) => {
                        st.imported.push((n, format!("export {}", esc(&name))));
                        st.env.insert(name, (v, n));
                    }
                    Err(why) => st.skip(n, text, why, &target),
                }
            }
            _ => {}
        }
    }
}

/// `PATH=...`: the parts before `$PATH` are prepended.
fn path_value(st: &mut State, n: usize, text: &str, value: &Word) {
    // split at `:` into elements (a `:` in quotes is still a separator in PATH)
    let mut elems: Vec<Word> = vec![Vec::new()];
    for p in value {
        match p {
            Part::Lit { text: t, quoted } => {
                let mut first = true;
                for piece in t.split(':') {
                    if !first {
                        elems.push(Vec::new());
                    }
                    first = false;
                    // an empty quoted piece is kept: `''~/x` is not a tilde word
                    if !piece.is_empty() || (t.is_empty() && *quoted) {
                        elems.last_mut().unwrap().push(Part::Lit {
                            text: piece.to_string(),
                            quoted: *quoted,
                        });
                    }
                }
            }
            other => elems.last_mut().unwrap().push(other.clone()),
        }
    }
    path_elements(st, n, text, &elems, "PATH");
}

/// The elements of a PATH value or a `path=(...)` array.
fn path_elements(st: &mut State, n: usize, text: &str, elems: &[Word], var: &str) {
    let is_self = |w: &Word| matches!(w.as_slice(), [Part::Var(v)] if v == var);
    let selves: Vec<usize> = (0..elems.len()).filter(|k| is_self(&elems[*k])).collect();
    match selves.as_slice() {
        [] => {
            // replaces PATH: earlier prepends are not what zsh ends up with
            st.skip(
                n,
                text,
                format!("replaces {var} entirely (oxsh can only prepend)"),
                &[Target::Path],
            );
            return;
        }
        [_] => {}
        _ => {
            st.skip(n, text, format!("${var} appears more than once"), &[]);
            return;
        }
    }
    let k = selves[0];
    if k + 1 < elems.len() {
        st.skip(
            n,
            text,
            format!("appends to {var} (oxsh can only prepend)"),
            &[],
        );
        return;
    }
    if k == 0 {
        st.skip(n, text, format!("adds nothing to {var}"), &[]);
        return;
    }
    let mut dirs = Vec::new();
    for (j, e) in elems[..k].iter().enumerate() {
        if j > 0
            && matches!(e.first(), Some(Part::Lit { text, quoted: false }) if text.starts_with('~'))
        {
            st.skip(
                n,
                text,
                "a `~` after `:` (whether zsh expands it there depends on the command)",
                &[],
            );
            return;
        }
        if e.is_empty() {
            st.skip(
                n,
                text,
                "an empty PATH entry (it means the current directory)",
                &[],
            );
            return;
        }
        if quoted_tilde(e) {
            st.skip(
                n,
                text,
                "a quoted `~` in PATH (zsh keeps it, oxsh would expand it)",
                &[],
            );
            return;
        }
        match literal(&home_to_tilde(e), "a PATH entry") {
            Ok(d) if !(d.starts_with('/') || d == "~" || d.starts_with("~/")) => {
                st.skip(
                    n,
                    text,
                    format!(
                        "the relative PATH entry `{}` depends on the current directory",
                        esc(&d)
                    ),
                    &[],
                );
                return;
            }
            Ok(d) => dirs.push(d),
            Err(why) => {
                st.skip(n, text, why, &[]);
                return;
            }
        }
    }
    st.imported.push((
        n,
        format!(
            "{} entr{} prepended to PATH",
            dirs.len(),
            if dirs.len() == 1 { "y" } else { "ies" }
        ),
    ));
    st.add_prepend(dirs, n);
}

fn setopt(st: &mut State, n: usize, text: &str, on: bool, args: &[Tok]) {
    if args.is_empty() {
        st.skip(n, text, "`setopt` without an option", &[]);
        return;
    }
    if let Some(f) = args
        .iter()
        .filter_map(plain)
        .find(|a| a.starts_with('-') || a.starts_with('+'))
    {
        st.skip(
            n,
            text,
            format!("the `{}` flag of setopt", esc(f)),
            &[Target::AllOpts],
        );
        return;
    }
    for a in args {
        let Some(raw) = plain(a) else {
            st.skip(
                n,
                text,
                "an option name that is not plain text",
                &[Target::AllOpts],
            );
            continue;
        };
        let norm: String = raw.to_ascii_lowercase().replace('_', "");
        let known = |s: &str| match s {
            "autocd" => Some("shell.auto_cd"),
            "glob" => Some("shell.glob"),
            "histignoredups" => Some("history.ignore_dups"),
            _ => None,
        };
        let (key, value) = if let Some(k) = known(&norm) {
            (k, on)
        } else if let Some(k) = norm.strip_prefix("no").and_then(known) {
            (k, !on)
        } else {
            st.skip(
                n,
                text,
                format!("the option `{}` has no oxsh equivalent", esc(raw)),
                &opt_target(raw).into_iter().collect::<Vec<_>>(),
            );
            continue;
        };
        st.imported.push((
            n,
            format!(
                "{} {} -> {key} = {value}",
                if on { "setopt" } else { "unsetopt" },
                esc(raw)
            ),
        ));
        st.opts.insert(key, (value, n));
    }
}

// ── output ───────────────────────────────────────────────────────────────

/// At most this many skipped lines are listed (the count is always given).
pub const MAX_LISTED: usize = 500;

/// How much of a skipped line is shown next to the reason.
const SNIPPET: usize = 60;

/// "1 entry", "2 entries".
fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// A TOML basic string.
fn toml_str(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            c if c.is_control() || crate::doctor::is_invisible_format(c) => {
                if (c as u32) <= 0xFFFF {
                    o.push_str(&format!("\\u{:04X}", c as u32));
                } else {
                    o.push_str(&format!("\\U{:08X}", c as u32));
                }
            }
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// The file `--import-zsh` writes.
pub fn render(imp: &Import, source: &str) -> String {
    let mut s = String::new();
    s.push_str(&format!(
        "# Imported from {} by `oxsh --import-zsh` (text only; nothing was run).\n",
        esc(source).replace('\n', " ")
    ));
    s.push_str("# oxsh does not read this file: copy what you want into ~/.oxshrc.\n");
    if imp.framework {
        s.push_str(
            "# This looks like an oh-my-zsh style setup: plugins, themes and what they define are not translated.\n",
        );
    }
    if let Some(l) = imp.stopped_at {
        s.push_str(&format!(
            "# The file was not read past line {l}; what comes after may change what is here.\n"
        ));
    }
    if !imp.runs_code.is_empty() {
        s.push_str("# Lines that run code (source, eval, plugin managers) were not followed;\n");
        s.push_str("# they may set or override more than what is here.\n");
    }
    let b = |v: Option<bool>, k: &str| v.map(|x| (k.to_string(), x));
    let shell: Vec<(String, bool)> = [b(imp.auto_cd, "auto_cd"), b(imp.glob, "glob")]
        .into_iter()
        .flatten()
        .collect();
    if !shell.is_empty() {
        s.push_str("\n[shell]\n");
        for (k, v) in &shell {
            s.push_str(&format!("{k} = {v}\n"));
        }
    }
    if let Some(v) = imp.ignore_dups {
        s.push_str(&format!("\n[history]\nignore_dups = {v}\n"));
    }
    if let Some(v) = imp.vi_mode {
        s.push_str(&format!("\n[prompt]\nvi_mode = {v}\n"));
    }
    if !imp.prepend.is_empty() {
        s.push_str("\n[path]\n# oxsh adds an entry only if the directory exists when it starts.\nprepend = [\n");
        for d in &imp.prepend {
            s.push_str(&format!("    {},\n", toml_str(d)));
        }
        s.push_str("]\n");
    }
    if !imp.aliases.is_empty() {
        s.push_str("\n[aliases]\n");
        for (k, v) in &imp.aliases {
            s.push_str(&format!("{} = {}\n", toml_str(k), toml_str(v)));
        }
    }
    if !imp.env.is_empty() {
        s.push_str("\n[env]\n");
        for (k, v) in &imp.env {
            s.push_str(&format!("{} = {}\n", toml_str(k), toml_str(v)));
        }
    }
    if !imp.skipped.is_empty() {
        s.push_str(&format!(
            "\n# Skipped ({}, not imported):\n",
            plural(imp.skipped.len(), "entry", "entries")
        ));
        for (l, text, why) in imp.skipped.iter().take(MAX_LISTED) {
            let why = esc(why).replace('\n', " ");
            if text.is_empty() {
                s.push_str(&format!("#   line {l}: {why}\n"));
            } else {
                let snippet: String = text.chars().take(SNIPPET).collect();
                let more = if text.chars().count() > SNIPPET {
                    "..."
                } else {
                    ""
                };
                s.push_str(&format!("#   line {l}: {why} | {snippet}{more}\n"));
            }
        }
        if imp.skipped.len() > MAX_LISTED {
            s.push_str(&format!(
                "#   ... and {} more\n",
                imp.skipped.len() - MAX_LISTED
            ));
        }
    }
    s
}

/// The rendered text, parsed back with the types oxsh loads, says exactly what
/// was translated (fail closed on any difference).
pub fn verify(imp: &Import, toml_text: &str) -> Result<(), String> {
    let c: crate::config::Config =
        toml::from_str(toml_text).map_err(|e| format!("the output is not valid TOML: {e}"))?;
    let aliases: BTreeMap<String, String> = c.aliases.into_iter().collect();
    let env: BTreeMap<String, String> = c.env.into_iter().collect();
    let ok = aliases == imp.aliases
        && env == imp.env
        && c.path.prepend == imp.prepend
        && c.path.scan_dirs.is_empty()
        && c.on_startup.is_empty()
        && imp.auto_cd.is_none_or(|v| c.shell.auto_cd == v)
        && imp.glob.is_none_or(|v| c.shell.glob == v)
        && imp.ignore_dups.is_none_or(|v| c.history.ignore_dups == v)
        && imp.vi_mode.is_none_or(|v| c.prompt.vi_mode == v);
    if ok {
        Ok(())
    } else {
        Err("the output does not read back as what was translated".into())
    }
}

// ── files ────────────────────────────────────────────────────────────────

#[cfg(target_os = "linux")]
const O_NONBLOCK: i32 = 0o4000;
#[cfg(target_os = "macos")]
const O_NONBLOCK: i32 = 0x0004;

fn describe(ft: &std::fs::FileType) -> &'static str {
    use std::os::unix::fs::FileTypeExt;
    if ft.is_dir() {
        "a directory"
    } else if ft.is_fifo() {
        "a FIFO"
    } else if ft.is_socket() {
        "a socket"
    } else if ft.is_char_device() || ft.is_block_device() {
        "a device"
    } else if ft.is_symlink() {
        "a symlink"
    } else {
        "not a regular file"
    }
}

/// Read the rc file: a regular file (a symlink to one is fine) of at most
/// [`INPUT_LIMIT`] bytes. A FIFO, device or directory is refused without
/// being opened; the open itself is non-blocking and re-checked on the open
/// file, so a swap after the check cannot make it hang (I2).
pub fn read_rc(path: &Path) -> Result<Vec<u8>, String> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if !meta.file_type().is_file() {
        return Err(format!("it is {}", describe(&meta.file_type())));
    }
    if meta.len() > INPUT_LIMIT {
        return Err(format!(
            "it is larger than {} KiB ({} bytes); nothing is imported from it",
            INPUT_LIMIT / 1024,
            meta.len()
        ));
    }
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(O_NONBLOCK)
        .open(path)
        .map_err(|e| e.to_string())?;
    let m = f.metadata().map_err(|e| e.to_string())?;
    if !m.file_type().is_file() {
        return Err(format!("it is {}", describe(&m.file_type())));
    }
    let mut buf = Vec::new();
    f.take(INPUT_LIMIT + 1)
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    if buf.len() as u64 > INPUT_LIMIT {
        return Err(format!(
            "it is larger than {} KiB; nothing is imported from it",
            INPUT_LIMIT / 1024
        ));
    }
    Ok(buf)
}

/// Write `text` to `target`: a regular file there is backed up first, anything
/// else (a symlink, a directory, ...) is refused. The new content goes to a
/// temporary file in the same directory (created exclusively, mode 0600),
/// is flushed to disk and then renamed over the target, so an interruption
/// leaves either the old file or the new one, never a part (I5).
/// Returns the backup's path, if there was a file to back up.
pub fn write_target(target: &Path, text: &str, stamp: &str) -> Result<Option<PathBuf>, String> {
    // Signal dispositions are per process: in the unit tests every write takes
    // its turn with the tests that look at them (see `interrupt_guard`).
    #[cfg(test)]
    let _turn = crate::setlogin::interrupt_guard::TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    write_target_with(target, text, stamp, &mut || {})
}

/// [`write_target`] with a hook that runs after the temporary file is complete
/// and before it is renamed (the window an interrupt must not leave a file in).
/// SIGINT and SIGQUIT are held for the whole call, as in `--set-login-shell`
/// (the same guard): the no-op handler drops a Ctrl-C (or SIGQUIT) that
/// arrives in the window, so it neither stops the process nor leaves a
/// `.tmp.` file behind. SIGTERM, SIGHUP and SIGKILL are not held; they can
/// leave the temporary file, never a partial target.
fn write_target_with(
    target: &Path,
    text: &str,
    stamp: &str,
    between: &mut dyn FnMut(),
) -> Result<Option<PathBuf>, String> {
    use std::io::{ErrorKind, Write};
    let _hold = crate::setlogin::interrupt_guard::Guard::new();
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let backup = match std::fs::symlink_metadata(target) {
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => {
            return Err(format!(
                "cannot check {}: {e}",
                esc(&target.display().to_string())
            ));
        }
        Ok(m) if m.file_type().is_file() => Some(
            crate::config::backup_existing(target, stamp)
                .map_err(|e| format!("not written, the backup failed: {e}"))?,
        ),
        Ok(m) => {
            return Err(format!(
                "{} is {}; it is not replaced",
                esc(&target.display().to_string()),
                describe(&m.file_type())
            ));
        }
    };
    let dir = match target.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| TARGET_NAME.into());
    let mut tmp = None;
    for k in 0..100u32 {
        let p = dir.join(format!(".{name}.tmp.{}.{k}", std::process::id()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&p)
        {
            Ok(f) => {
                tmp = Some((p, f));
                break;
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("cannot create a temporary file: {e}")),
        }
    }
    let Some((tmp_path, mut f)) = tmp else {
        return Err("cannot create a temporary file: 100 names are taken".into());
    };
    let res = (|| -> std::io::Result<()> {
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        let len = f.metadata()?.len();
        if len != text.len() as u64 {
            return Err(std::io::Error::other(format!(
                "wrote {len} of {} bytes",
                text.len()
            )));
        }
        Ok(())
    })();
    drop(f);
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp_path); // created by this call
        return Err(format!("writing failed, nothing replaced: {e}"));
    }
    between();
    if let Err(e) = std::fs::rename(&tmp_path, target) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("cannot move the new file into place: {e}"));
    }
    if let Ok(d) = std::fs::File::open(&dir) {
        let _ = d.sync_all();
    }
    Ok(backup)
}

/// Apply the zsh syntax check (spec v2.0) to the translation. Returns the
/// line for the preview that says what the check found.
fn apply_oracle(imp: &mut Import, bytes: &[u8], oracle: &crate::zshoracle::Outcome) -> String {
    use crate::zshoracle::Outcome;
    let lines = bytes.split(|b| *b == b'\n').count();
    let stop_at = |imp: &mut Import, line: usize, why: String| {
        // an earlier built-in stop stays: it is already fail closed
        if imp.stopped_at.is_some_and(|s| s <= line) {
            return;
        }
        *imp = translate_until(bytes, Some((line, why.as_str())));
    };
    match oracle {
        Outcome::Clean { zsh, notes } => {
            let mut s = format!(
                "zsh syntax check: {} -n -f found no syntax error.",
                esc(zsh)
            );
            if let Some(first) = notes.first() {
                s.push_str(&format!(
                    " (zsh printed {} {}, not a syntax error: {})",
                    notes.len(),
                    if notes.len() == 1 {
                        "message"
                    } else {
                        "messages"
                    },
                    short(first)
                ));
            }
            s
        }
        Outcome::Error {
            line,
            message,
            zsh,
            refined,
        } => {
            // zsh reports the end of the file for an unterminated construct:
            // a line past the last one means nothing after the file
            let line = (*line).min(lines + 1);
            let why = match refined {
                // the stop was moved before the line zsh reported (spec v2.4)
                Some(_) => format!(
                    "not read past line {line}: the bad construct starts here or earlier; zsh reports the syntax error later: {}",
                    short(message)
                ),
                None => format!(
                    "not read past line {line}: zsh reports a syntax error here: {}",
                    short(message)
                ),
            };
            if line <= lines {
                stop_at(imp, line, why);
            }
            match refined {
                Some(r) => format!(
                    "zsh syntax check: {} -n -f reports an error: {}. {}; use --no-zsh-check to import with the weaker built-in checks only.",
                    esc(zsh),
                    short(message),
                    r
                ),
                None => format!(
                    "zsh syntax check: {} -n -f reports an error on line {line}: {}",
                    esc(zsh),
                    short(message)
                ),
            }
        }
        Outcome::Unclear { why, .. } => {
            let note = format!(
                "not read past line 1: the zsh syntax check failed closed ({})",
                short(why)
            );
            stop_at(imp, 1, note);
            format!(
                "zsh syntax check: {}; nothing is imported (fail closed).",
                short(why)
            )
        }
        Outcome::NotPerformed { why } => format!(
            "The zsh syntax check was not performed ({}); only the built-in checks were used.",
            short(why)
        ),
    }
}

// ── the command ──────────────────────────────────────────────────────────

/// What the command line asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Opts {
    pub from: Option<String>,
    pub write: bool,
    /// `--zsh PATH`: the zsh for the parse-only syntax check.
    pub zsh: Option<String>,
    /// `--no-zsh-check`: skip the zsh syntax check.
    pub no_zsh_check: bool,
}

macro_rules! wl {
    ($w:expr, $($a:tt)*) => {{ let _ = writeln!($w, $($a)*); }};
}

/// Ask on a terminal; only `y` / `yes` (any case) write.
fn confirm(input: &mut dyn std::io::BufRead, out: &mut dyn std::io::Write, target: &str) -> bool {
    use std::io::{BufRead, Read};
    let _ = write!(out, "Write this to {target}? [y/N] ");
    let _ = out.flush();
    let mut line = Vec::new();
    let mut limited = input.take(256);
    match limited.read_until(b'\n', &mut line) {
        Ok(n) if n > 0 => {
            let a = String::from_utf8_lossy(&line);
            let a = a.trim();
            a.eq_ignore_ascii_case("y") || a.eq_ignore_ascii_case("yes")
        }
        _ => false,
    }
}

/// Remembers whether any write failed (a closed pipe, a full disk).
struct Tracked<'a> {
    inner: &'a mut dyn std::io::Write,
    failed: bool,
}

impl std::io::Write for Tracked<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.inner.write(buf).inspect_err(|_| self.failed = true)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush().inspect_err(|_| self.failed = true)
    }
}

/// The whole command with its environment injected. `answer` is `Some` only
/// when standard input is a terminal. If standard output cannot be written the
/// preview was not seen: nothing is written to disk and the exit status is 1.
pub fn run_with(
    home: Option<&Path>,
    opts: &Opts,
    answer: Option<&mut dyn std::io::BufRead>,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
    stamp: &str,
) -> i32 {
    let mut out = Tracked {
        inner: out,
        failed: false,
    };
    let rc = run_steps(home, opts, answer, &mut out, err, stamp);
    if rc == 0 && out.failed {
        wl!(
            err,
            "oxsh: --import-zsh: standard output could not be written; the result may be incomplete"
        );
        return 1;
    }
    rc
}

fn run_steps(
    home: Option<&Path>,
    opts: &Opts,
    answer: Option<&mut dyn std::io::BufRead>,
    out: &mut Tracked,
    err: &mut dyn std::io::Write,
    stamp: &str,
) -> i32 {
    use std::io::Write as _;
    let Some(home) = home else {
        wl!(err, "oxsh: --import-zsh: cannot find the home directory");
        return 1;
    };
    let source = match &opts.from {
        Some(f) => PathBuf::from(f),
        None => home.join(".zshrc"),
    };
    let target = home.join(TARGET_NAME);
    let src_s = esc(&source.display().to_string());
    let tgt_s = esc(&target.display().to_string());
    let bytes = match read_rc(&source) {
        Ok(b) => b,
        Err(why) => {
            wl!(
                err,
                "oxsh: --import-zsh: cannot read {src_s}: {}",
                esc(&why)
            );
            return 1;
        }
    };
    let mut imp = translate(&bytes);
    // spec v2.0: ask zsh, parse-only, where it would stop with a syntax error
    let oracle = {
        use crate::zshoracle::{Choice, ENV_ZSH};
        let choice = if opts.no_zsh_check {
            Choice::Disabled
        } else if let Some(z) = &opts.zsh {
            Choice::Explicit(z.into())
        } else if let Some(z) = std::env::var_os(ENV_ZSH) {
            Choice::FromEnv(z)
        } else {
            Choice::Search
        };
        crate::zshoracle::check(
            &choice,
            &source,
            &bytes,
            std::env::var_os("PATH").as_deref(),
        )
    };
    let mut check_note = apply_oracle(&mut imp, &bytes, &oracle);
    // spec v2.4: aliases whose body is shell syntax are expanded by sourced
    // zsh but not by `zsh -n`
    if !matches!(oracle, crate::zshoracle::Outcome::NotPerformed { .. })
        && let Some((line, why)) = alias_grammar_stop(&bytes)
        && imp.stopped_at.is_none_or(|s| line < s)
    {
        imp = translate_until(&bytes, Some((line, why.as_str())));
        check_note.push_str(&format!(
            " {why}. Use --no-zsh-check to import with the weaker built-in checks only."
        ));
    }
    let text = render(&imp, &source.display().to_string());
    if let Err(why) = verify(&imp, &text) {
        wl!(err, "oxsh: --import-zsh: {why}; nothing written");
        return 1;
    }
    wl!(
        out,
        "Preview of {tgt_s} (from {src_s}; nothing in it was run):"
    );
    wl!(out, "{check_note}");
    wl!(out, "");
    let _ = out.write_all(text.as_bytes());
    wl!(out, "");
    wl!(
        out,
        "{} imported, {} skipped.",
        plural(imp.count(), "item", "items"),
        plural(imp.skipped.len(), "entry", "entries")
    );
    if imp.count() == 0 {
        wl!(out, "Nothing to import; nothing written.");
        return 0;
    }
    // a preview that could not be shown is not a preview: write nothing
    let _ = out.flush();
    if out.failed {
        wl!(
            err,
            "oxsh: --import-zsh: standard output could not be written; nothing written"
        );
        return 1;
    }
    let go = if opts.write {
        true
    } else if let Some(input) = answer {
        if confirm(input, out, &tgt_s) {
            true
        } else {
            wl!(out, "Nothing written.");
            return 0;
        }
    } else {
        wl!(
            out,
            "Nothing written (preview). Run `oxsh --import-zsh --write` to write {tgt_s}."
        );
        return 0;
    };
    debug_assert!(go);
    match write_target(&target, &text, stamp) {
        Ok(backup) => {
            if let Some(b) = backup {
                wl!(
                    out,
                    "Backed up the previous file to {}",
                    esc(&b.display().to_string())
                );
            }
            wl!(out, "Wrote {tgt_s}.");
            wl!(
                out,
                "oxsh does not read it: copy what you want into ~/.oxshrc (~/.oxshrc was not changed)."
            );
            0
        }
        Err(why) => {
            wl!(err, "oxsh: --import-zsh: {why}");
            1
        }
    }
}

/// Whether file descriptor 1 is open. Checked before any file is opened: if
/// standard output was closed (`1>&-`), the next `open` would reuse fd 1.
fn stdout_is_open() -> bool {
    unsafe extern "C" {
        fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    }
    const F_GETFD: i32 = 1;
    // SAFETY: F_GETFD takes no further argument and only reads the flags.
    unsafe { fcntl(1, F_GETFD) != -1 }
}

/// `oxsh --import-zsh ...` on the real machine.
pub fn run_import_zsh(opts: Opts) -> i32 {
    use std::io::IsTerminal;
    let stdin = std::io::stdin();
    let tty = stdin.is_terminal();
    let mut lock = stdin.lock();
    let answer: Option<&mut dyn std::io::BufRead> = if tty { Some(&mut lock) } else { None };
    let home = dirs::home_dir();
    if !stdout_is_open() {
        // `1>&-`: fd 1 is closed, so the next file opened would get it and the
        // preview would be written into that file. Same as a failed write.
        eprintln!("oxsh: --import-zsh: standard output is closed; nothing written");
        return 1;
    }
    run_with(
        home.as_deref(),
        &opts,
        answer,
        &mut std::io::stdout(),
        &mut std::io::stderr(),
        &crate::config::now_stamp(),
    )
}

// ── alias expansion and the syntax check (spec v2.6) ─────────────────────

/// A shell word of the file, as a sequence of pieces. `alias` written with
/// quotes or backslashes (`\alias`, `'alias'`) is the word `alias`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Piece {
    /// Literal text; `quoted`: at least one character was quoted or escaped.
    Lit { text: String, quoted: bool },
    /// `'...'`
    Single(String),
    /// `"..."`
    Double(String),
    /// `$'...'`
    DollarSingle(String),
    /// Something the scan does not model: `$(`, backtick, `${`, a glob...
    Opaque,
}

type AWord = Vec<Piece>;

#[derive(Debug, Clone, PartialEq, Eq)]
enum ATok {
    Word(AWord),
    /// `;` `;;` `;&` `|` `||` `|&` `&` `&&` `&|` `(` `)` `{` `}` newline
    Op(String),
}

impl ATok {
    fn plain(&self) -> Option<&str> {
        match self {
            ATok::Word(w) if w.len() == 1 => match &w[0] {
                Piece::Lit { text, .. } => Some(text),
                _ => None,
            },
            _ => None,
        }
    }
}

/// The text of a word made of literal and quoted pieces only, or None.
fn simple_text(w: &AWord) -> Option<String> {
    let mut s = String::new();
    for p in w {
        match p {
            Piece::Lit { text, .. } => s.push_str(text),
            Piece::Single(t) | Piece::Double(t) | Piece::DollarSingle(t) => s.push_str(t),
            Piece::Opaque => return None,
        }
    }
    Some(s)
}

struct Scan {
    toks: Vec<(ATok, usize)>,
    /// Physical lines (and why) where the text holds an `alias` word that
    /// the token scan could not place: inside `$( )`, backticks, `${ }`,
    /// `[[ ]]`, `(( ))`, or after a quote or backquote that does not close.
    hidden: Vec<(usize, String)>,
}

fn is_name_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}

/// Does `s` contain `alias` as a word (letters around it do not count)?
fn contains_alias_word(s: &str) -> bool {
    let b = s.as_bytes();
    let mut from = 0;
    while let Some(p) = s[from..].find("alias") {
        let i = from + p;
        let before_ok = i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_');
        let j = i + 5;
        let after_ok = j >= b.len() || !(b[j].is_ascii_alphanumeric() || b[j] == b'_');
        if before_ok && after_ok {
            return true;
        }
        from = i + 1;
    }
    false
}

/// Decode a `$'...'` ANSI-C quoted string starting at `cs[*i] == '$'`,
/// `cs[*i + 1] == '\''`. Returns `(decoded, closed)`: `decoded` is `None` if
/// an escape is unknown or malformed (caller treats it as opaque).
fn decode_dollar_single(cs: &[char], i: &mut usize, line: &mut usize) -> (Option<String>, bool) {
    *i += 2;
    let mut s = String::new();
    let mut malformed = false;
    while *i < cs.len() {
        let c = cs[*i];
        if c == '\'' {
            *i += 1;
            return (if malformed { None } else { Some(s) }, true);
        }
        if c == '\n' {
            *line += 1;
            s.push('\n');
            *i += 1;
            continue;
        }
        if c != '\\' {
            s.push(c);
            *i += 1;
            continue;
        }
        *i += 1;
        if *i >= cs.len() {
            return (None, false);
        }
        let esc = cs[*i];
        *i += 1;
        match esc {
            'a' => s.push('\x07'),
            'b' => s.push('\x08'),
            'e' | 'E' => s.push('\x1b'),
            'f' => s.push('\x0c'),
            'n' => s.push('\n'),
            'r' => s.push('\r'),
            't' => s.push('\t'),
            'v' => s.push('\x0b'),
            '\\' => s.push('\\'),
            '\'' => s.push('\''),
            '"' => s.push('"'),
            '?' => s.push('?'),
            'x' | 'u' | 'U' => {
                let max = match esc {
                    'x' => 2,
                    'u' => 4,
                    _ => 8,
                };
                let mut val = 0u32;
                let mut n = 0;
                while n < max && *i < cs.len() {
                    let Some(d) = cs[*i].to_digit(16) else {
                        break;
                    };
                    val = val * 16 + d;
                    *i += 1;
                    n += 1;
                }
                if n == 0 {
                    malformed = true;
                } else if let Some(ch) = char::from_u32(val) {
                    s.push(ch);
                } else {
                    malformed = true;
                }
            }
            '0'..='7' => {
                let mut val = esc.to_digit(8).unwrap();
                let mut n = 1;
                while n < 3 && *i < cs.len() {
                    let Some(d) = cs[*i].to_digit(8) else {
                        break;
                    };
                    val = val * 8 + d;
                    *i += 1;
                    n += 1;
                }
                if val <= 255 {
                    s.push(char::from_u32(val).unwrap());
                } else {
                    malformed = true;
                }
            }
            'c' => {
                if *i < cs.len() && cs[*i] != '\'' {
                    let x = cs[*i];
                    *i += 1;
                    if x == '?' {
                        s.push('\x7f');
                    } else if x.is_ascii() {
                        s.push(((x as u8) & 0x1f) as char);
                    } else {
                        malformed = true;
                    }
                } else {
                    malformed = true;
                }
            }
            _ => malformed = true,
        }
    }
    (None, false)
}

/// If `cs[start] == '('` and `cs[start + 1] == '('`, and a matching `))`
/// closes it (nested `(...)`, quotes and backslashes respected), return the
/// index just after that `))`. Otherwise None: the `(`s are subshell parens.
fn arith_command_end(cs: &[char], start: usize) -> Option<usize> {
    if cs.get(start) != Some(&'(') || cs.get(start + 1) != Some(&'(') {
        return None;
    }
    let mut i = start + 2;
    let mut depth = 0usize;
    while i < cs.len() {
        match cs[i] {
            '\\' => i += 1,
            '\'' => {
                i += 1;
                while i < cs.len() && cs[i] != '\'' {
                    i += 1;
                }
            }
            '"' => {
                i += 1;
                while i < cs.len() && cs[i] != '"' {
                    if cs[i] == '\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            '(' => depth += 1,
            ')' => {
                if depth > 0 {
                    depth -= 1;
                } else if cs.get(i + 1) == Some(&')') {
                    return Some(i + 2);
                } else {
                    return None;
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// If `cs[start..]` starts with `$[`, return the index just after the
/// matching `]` (nested brackets, quotes and backslashes respected).
/// `Some(None)` means `$[` is not closed.
fn dollar_bracket_end(cs: &[char], start: usize) -> Option<Option<usize>> {
    if cs.get(start) != Some(&'$') || cs.get(start + 1) != Some(&'[') {
        return None;
    }
    let mut i = start + 2;
    let mut depth = 1usize;
    while i < cs.len() {
        match cs[i] {
            '\\' => i += 1,
            '\'' => {
                i += 1;
                while i < cs.len() && cs[i] != '\'' {
                    i += 1;
                }
            }
            '"' => {
                i += 1;
                while i < cs.len() && cs[i] != '"' {
                    if cs[i] == '\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(Some(i + 1));
                }
            }
            _ => {}
        }
        i += 1;
    }
    Some(None)
}

/// Tokenize the file for the alias rule. Newlines inside quotes stay inside
/// the word. Backslash-newline is removed (continuation). Returns None-like
/// hidden entries for regions it does not model.
fn alias_scan(text: &str) -> Scan {
    let cs: Vec<char> = text.chars().collect();
    let mut toks: Vec<(ATok, usize)> = Vec::new();
    let mut hidden: Vec<(usize, String)> = Vec::new();
    let mut i = 0;
    let mut line = 1usize;
    let mut depth_paren = 0usize; // $( ) or ( ) nesting not at command level? tracked below
    let mut cmd_sub_start: Option<usize> = None;
    let mut brace_param = 0usize;
    let mut backtick = false;
    let mut word: AWord = Vec::new();
    let mut lit = String::new();
    let mut lit_quoted = false;
    let mut in_word = false;
    let mut word_line = 1usize;
    // spec v2.7: pending here-documents (delimiter, strip leading tabs, start line), FIFO
    let mut pending_heredocs: std::collections::VecDeque<(String, bool, usize)> =
        std::collections::VecDeque::new();
    // a `<<`/`<<-` was seen; the next word is its delimiter
    let mut expect_delim: Option<(bool, usize)> = None;
    macro_rules! end_lit {
        () => {
            if !lit.is_empty() {
                word.push(Piece::Lit {
                    text: std::mem::take(&mut lit),
                    quoted: lit_quoted,
                });
                lit_quoted = false;
            }
        };
    }
    macro_rules! heredoc_delim_missing {
        () => {
            if let Some((_, l0)) = expect_delim.take() {
                hidden.push((l0, "a here-document without a delimiter word".into()));
            }
        };
    }
    macro_rules! end_word {
        () => {
            end_lit!();
            if in_word {
                let w = std::mem::take(&mut word);
                if let Some((strip, l0)) = expect_delim.take() {
                    match simple_text(&w) {
                        Some(d) if !d.is_empty() => pending_heredocs.push_back((d, strip, l0)),
                        _ => hidden.push((
                            l0,
                            "a here-document whose delimiter cannot be classified".into(),
                        )),
                    }
                }
                toks.push((ATok::Word(w), word_line));
                in_word = false;
            }
            word.clear();
        };
    }
    while i < cs.len() {
        let c = cs[i];
        // inside a construct the scan does not model: look for its end and
        // record `alias` words in it
        if cmd_sub_start.is_some() || brace_param > 0 || backtick {
            let start_line = line;
            let mut buf = String::new();
            let open_line;
            if backtick {
                open_line = start_line;
                while i < cs.len() && cs[i] != '`' {
                    if cs[i] == '\n' {
                        line += 1;
                    }
                    buf.push(cs[i]);
                    i += 1;
                }
                if i < cs.len() {
                    i += 1;
                    backtick = false;
                } else {
                    hidden.push((open_line, "a backquote that is not closed".into()));
                }
            } else if brace_param > 0 {
                while i < cs.len() && brace_param > 0 {
                    match cs[i] {
                        '{' => brace_param += 1,
                        '}' => brace_param -= 1,
                        '\n' => line += 1,
                        _ => {}
                    }
                    buf.push(cs[i]);
                    i += 1;
                }
            } else {
                while i < cs.len() && depth_paren > 0 {
                    match cs[i] {
                        '(' => depth_paren += 1,
                        ')' => depth_paren -= 1,
                        '\n' => line += 1,
                        _ => {}
                    }
                    if depth_paren > 0 {
                        buf.push(cs[i]);
                    }
                    i += 1;
                }
                cmd_sub_start = None;
            }
            if contains_alias_word(&buf) {
                hidden.push((
                    start_line,
                    "an `alias` word inside a substitution, `${ }` or backquotes".into(),
                ));
            }
            // the construct is part of a word
            in_word = true;
            end_lit!();
            word.push(Piece::Opaque);
            continue;
        }
        match c {
            '\'' => {
                if !in_word {
                    in_word = true;
                    word_line = line;
                }
                end_lit!();
                let l0 = line;
                let mut s = String::new();
                i += 1;
                let mut closed = false;
                while i < cs.len() {
                    if cs[i] == '\'' {
                        closed = true;
                        i += 1;
                        break;
                    }
                    if cs[i] == '\n' {
                        line += 1;
                    }
                    s.push(cs[i]);
                    i += 1;
                }
                if !closed {
                    hidden.push((l0, "a quote that is not closed".into()));
                    if contains_alias_word(&s) {
                        hidden.push((l0, "an `alias` word inside an unclosed quote".into()));
                    }
                }
                word.push(Piece::Single(s));
                continue;
            }
            '"' => {
                if !in_word {
                    in_word = true;
                    word_line = line;
                }
                end_lit!();
                let l0 = line;
                let mut s = String::new();
                i += 1;
                let mut closed = false;
                let mut opaque = false;
                while i < cs.len() {
                    match cs[i] {
                        '"' => {
                            closed = true;
                            i += 1;
                            break;
                        }
                        '\\' if i + 1 < cs.len() => {
                            if cs[i + 1] == '\n' {
                                line += 1;
                            } else {
                                s.push(cs[i + 1]);
                            }
                            i += 2;
                            continue;
                        }
                        '$' | '`' => {
                            opaque = true;
                            s.push(cs[i]);
                        }
                        '\n' => {
                            line += 1;
                            s.push('\n');
                        }
                        x => s.push(x),
                    }
                    i += 1;
                }
                if !closed {
                    hidden.push((l0, "a quote that is not closed".into()));
                }
                if contains_alias_word(&s) && (opaque || !closed) {
                    hidden.push((l0, "an `alias` word inside a quoted expansion".into()));
                }
                word.push(if opaque {
                    Piece::Opaque
                } else {
                    Piece::Double(s)
                });
                continue;
            }
            '$' if i + 1 < cs.len() && cs[i + 1] == '[' => {
                // spec v2.8: `$[ ... ]` is arithmetic; `<<` inside is a shift
                let l0 = line;
                match dollar_bracket_end(&cs, i) {
                    Some(Some(end)) => {
                        let inner: String = cs[i..end].iter().collect();
                        for ch in &cs[i..end] {
                            if *ch == '\n' {
                                line += 1;
                            }
                        }
                        if contains_alias_word(&inner) {
                            hidden.push((l0, "an `alias` word inside `$[ ]`".into()));
                        }
                        i = end;
                        in_word = true;
                        if word.is_empty() && lit.is_empty() {
                            word_line = l0;
                        }
                        end_lit!();
                        word.push(Piece::Opaque);
                    }
                    _ => {
                        hidden.push((l0, "a `$[` that is not closed".into()));
                        i = cs.len();
                    }
                }
                continue;
            }
            '$' if i + 1 < cs.len() && cs[i + 1] == '\'' => {
                if !in_word {
                    in_word = true;
                    word_line = line;
                }
                end_lit!();
                let l0 = line;
                match decode_dollar_single(&cs, &mut i, &mut line) {
                    (Some(s), true) => word.push(Piece::DollarSingle(s)),
                    (_, false) => {
                        hidden.push((l0, "a quote that is not closed".into()));
                        word.push(Piece::Opaque);
                    }
                    (None, true) => word.push(Piece::Opaque),
                }
                continue;
            }
            '$' if i + 1 < cs.len() && cs[i + 1] == '(' => {
                if !in_word {
                    in_word = true;
                    word_line = line;
                }
                cmd_sub_start = Some(line);
                depth_paren = 1;
                i += 2;
                continue;
            }
            '$' if i + 1 < cs.len() && cs[i + 1] == '{' => {
                if !in_word {
                    in_word = true;
                    word_line = line;
                }
                brace_param = 1;
                i += 2;
                continue;
            }
            '`' => {
                if !in_word {
                    in_word = true;
                    word_line = line;
                }
                backtick = true;
                i += 1;
                continue;
            }
            '\\' => {
                if i + 1 < cs.len() && cs[i + 1] == '\n' {
                    line += 1;
                    i += 2;
                    continue;
                }
                if !in_word {
                    in_word = true;
                    word_line = line;
                }
                if lit.is_empty() {
                    lit_quoted = true;
                }
                // an escaped character is literal text but quoted
                end_lit!();
                if i + 1 < cs.len() {
                    word.push(Piece::Lit {
                        text: cs[i + 1].to_string(),
                        quoted: true,
                    });
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            '#' if !in_word => {
                while i < cs.len() && cs[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            '\n' => {
                end_word!();
                if let Some((strip, l0)) = expect_delim.take() {
                    let _ = strip;
                    hidden.push((l0, "a here-document without a delimiter word".into()));
                }
                toks.push((ATok::Op("\n".into()), line));
                line += 1;
                i += 1;
                // here-document bodies: verbatim lines until the delimiter line
                while let Some((delim, strip, l0)) = pending_heredocs.pop_front() {
                    let mut found = false;
                    while i < cs.len() {
                        let start = i;
                        while i < cs.len() && cs[i] != '\n' {
                            i += 1;
                        }
                        let text: String = cs[start..i].iter().collect();
                        let had_nl = i < cs.len();
                        if had_nl {
                            i += 1;
                        }
                        line += 1;
                        let cmp = if strip {
                            text.trim_start_matches('\t')
                        } else {
                            text.as_str()
                        };
                        if cmp == delim {
                            found = true;
                            break;
                        }
                        if !had_nl {
                            break;
                        }
                    }
                    if !found {
                        hidden.push((l0, "a here-document that is not terminated".into()));
                        pending_heredocs.clear();
                        break;
                    }
                }
                continue;
            }
            // spec v2.9: `\r` is not whitespace in zsh; it stays in the word
            c if c != '\r' && c.is_whitespace() => {
                end_word!();
                i += 1;
                continue;
            }
            ';' | '|' | '&' => {
                end_word!();
                heredoc_delim_missing!();
                let mut op = c.to_string();
                if i + 1 < cs.len()
                    && (cs[i + 1] == c
                        || (c == ';' && cs[i + 1] == '&')
                        || (c != ';' && (cs[i + 1] == '|' || cs[i + 1] == '&') && cs[i + 1] != c))
                {
                    op.push(cs[i + 1]);
                    i += 1;
                }
                toks.push((ATok::Op(op), line));
                i += 1;
                continue;
            }
            '(' if !in_word && arith_command_end(&cs, i).is_some() => {
                // spec v2.8: `(( ... ))` is an arithmetic command; `<<` inside
                // is a shift, not a here-document
                end_word!();
                heredoc_delim_missing!();
                let end = arith_command_end(&cs, i).unwrap();
                let l0 = line;
                let inner: String = cs[i..end].iter().collect();
                for ch in &cs[i..end] {
                    if *ch == '\n' {
                        line += 1;
                    }
                }
                if contains_alias_word(&inner) {
                    hidden.push((l0, "an `alias` word inside `(( ))`".into()));
                }
                toks.push((ATok::Word(vec![Piece::Opaque]), l0));
                i = end;
                continue;
            }
            '(' | ')' => {
                end_word!();
                heredoc_delim_missing!();
                toks.push((ATok::Op(c.to_string()), line));
                i += 1;
                continue;
            }
            '<' | '>' => {
                // redirection operator, possibly with a leading fd number
                let fd = in_word
                    && !lit.is_empty()
                    && lit.chars().all(|x| x.is_ascii_digit())
                    && !lit_quoted;
                if fd {
                    lit.clear();
                    if word.is_empty() {
                        in_word = false;
                    }
                }
                end_word!();
                let mut op = c.to_string();
                i += 1;
                while i < cs.len()
                    && (cs[i] == '<'
                        || cs[i] == '>'
                        || cs[i] == '&'
                        || cs[i] == '|'
                        || cs[i] == '!')
                {
                    op.push(cs[i]);
                    i += 1;
                }
                // `<<-` : the `-` is not part of the operator characters above
                if op == "<<" && i < cs.len() && cs[i] == '-' {
                    op.push('-');
                    i += 1;
                }
                if op == "<<" || op == "<<-" {
                    expect_delim = Some((op == "<<-", line));
                }
                toks.push((ATok::Op(op), line));
                continue;
            }
            '{' | '}' if expect_delim.is_some() && !in_word => {
                end_word!();
                heredoc_delim_missing!();
                toks.push((ATok::Op(c.to_string()), line));
                i += 1;
                continue;
            }
            '{' | '}' => {
                // braces are reserved words only as separate words
                let standalone_before = !in_word;
                let after = cs.get(i + 1).copied();
                let standalone_after =
                    after.is_none_or(|x| x.is_whitespace() || ";|&()<>".contains(x));
                if standalone_before && standalone_after {
                    toks.push((ATok::Op(c.to_string()), line));
                    i += 1;
                    continue;
                }
                if !in_word {
                    in_word = true;
                    word_line = line;
                }
                lit.push(c);
                i += 1;
                continue;
            }
            c => {
                if !in_word {
                    in_word = true;
                    word_line = line;
                }
                lit.push(c);
                i += 1;
                continue;
            }
        }
    }
    end_word!();
    heredoc_delim_missing!();
    if let Some((_, _, l0)) = pending_heredocs.front() {
        hidden.push((*l0, "a here-document that is not terminated".into()));
    }
    let _ = (in_word, lit_quoted);
    if backtick || brace_param > 0 || depth_paren > 0 && cmd_sub_start.is_some() {
        hidden.push((line, "a backquote, `$(` or `${` that is not closed".into()));
    }
    Scan { toks, hidden }
}

/// Words that open, close or continue a construct when an alias expands to
/// them in command position.
const GRAMMAR_WORDS: &[&str] = &[
    "{", "}", "(", ")", "[[", "]]", "((", "))", "if", "then", "elif", "else", "fi", "case", "esac",
    "for", "while", "until", "select", "repeat", "do", "done", "function", "coproc", "time", "!",
    "{|", "declare", "typeset", "local", "export", "readonly", "integer", "float",
];

/// Is this alias body "simple" (spec v2.5 allow-list)? It must tokenize to
/// plain words, assignments, redirections without here-documents, and
/// complete `| ; && || &` lists that do not end in an operator, with
/// balanced quotes and no substitution, expansion, reserved word or
/// bracket. Anything else can change how the lines after a use parse.
fn alias_body_is_simple(body: &str) -> bool {
    if body.is_empty() || body.ends_with(' ') || body.ends_with('\t') {
        return false;
    }
    let scan = alias_scan(body);
    if !scan.hidden.is_empty() {
        return false;
    }
    let toks = &scan.toks;
    // a trailing operator (other than `;` `&` newline) continues the next line
    let mut last_op: Option<&str> = None;
    let mut expect_redir_target = false;
    let mut cmd_pos = true;
    let mut seen_word_in_cmd = false;
    for (t, _) in toks {
        match t {
            ATok::Op(o) => {
                if expect_redir_target {
                    return false;
                }
                match o.as_str() {
                    ";" | "\n" | "&" => {}
                    "|" | "||" | "&&" => {
                        if !seen_word_in_cmd {
                            return false; // leading or doubled operator
                        }
                    }
                    o if o.starts_with('<') || o.starts_with('>') => {
                        if o.starts_with("<<") && !o.starts_with("<<<") {
                            return false; // here-document
                        }
                        expect_redir_target = true;
                        last_op = None;
                        continue;
                    }
                    _ => return false, // ( ) { } ;; |& &| ...
                }
                last_op = Some(o.as_str());
                cmd_pos = true;
                seen_word_in_cmd = false;
                continue;
            }
            ATok::Word(w) => {
                if expect_redir_target {
                    if simple_text(w).is_none() {
                        return false;
                    }
                    expect_redir_target = false;
                    seen_word_in_cmd = true;
                    last_op = None;
                    continue;
                }
                let Some(text) = simple_text(w) else {
                    return false;
                };
                if text.contains(['`', '$']) && w.iter().any(|p| !matches!(p, Piece::Single(_))) {
                    return false;
                }
                // pieces that are expansions
                if w.iter().any(|p| matches!(p, Piece::Opaque)) {
                    return false;
                }
                let unquoted_plain = t.plain().is_some();
                if unquoted_plain {
                    if GRAMMAR_WORDS.contains(&text.as_str())
                        || text.starts_with(['{', '}', '(', ')'])
                        || text.contains(['(', ')'])
                        || text == "[["
                        || text == "]]"
                    {
                        return false;
                    }
                    if text.starts_with('=') {
                        return false; // =cmd filename expansion
                    }
                }
                if cmd_pos {
                    // assignment prefix?
                    let assign = text.find('=').is_some_and(|e| {
                        e > 0
                            && is_name_start(text.chars().next().unwrap_or(' '))
                            && text[..e]
                                .chars()
                                .all(|c| c.is_ascii_alphanumeric() || c == '_')
                    });
                    let assign = assign && unquoted_plain;
                    if !assign
                        && [
                            "noglob",
                            "nocorrect",
                            "builtin",
                            "command",
                            "exec",
                            "-",
                            "alias",
                        ]
                        .contains(&text.as_str())
                    {
                        return false;
                    }
                    if !assign {
                        cmd_pos = false;
                    }
                }
                seen_word_in_cmd = true;
                last_op = None;
            }
        }
    }
    if expect_redir_target {
        return false;
    }
    !matches!(last_op, Some("|") | Some("||") | Some("&&"))
}

/// Classify a plain `name=body` definition argument. Only an unquoted name
/// followed by an unquoted `=` is accepted (`alias 'ob={'`, `alias "ob={"`,
/// `alias ob\='{'` return `None` and fail closed). Returns `(name, body)`
/// where `body` is `None` if the body contains an opaque expansion.
fn def_of_word(w: &AWord) -> Option<(String, Option<String>)> {
    let Piece::Lit {
        text,
        quoted: false,
    } = w.first()?
    else {
        return None;
    };
    let eq = text.find('=')?;
    let name = &text[..eq];
    if name.is_empty() || name.contains('$') {
        return None;
    }
    let mut body: AWord = Vec::new();
    if eq + 1 < text.len() {
        body.push(Piece::Lit {
            text: text[eq + 1..].to_string(),
            quoted: false,
        });
    }
    body.extend(w[1..].iter().cloned());
    Some((name.to_string(), simple_text(&body)))
}

/// Does a word contain an expansion or substitution the scan cannot model?
fn word_is_opaque(w: &AWord) -> bool {
    w.iter().any(|p| match p {
        Piece::Opaque => true,
        Piece::Lit {
            text,
            quoted: false,
        } => text.contains('$'),
        _ => false,
    })
}

/// Tokens after which `alias` starts a plain `alias` command (and an opaque
/// word is in command position). Anything else fails closed if it is `alias`.
const PLAIN_ALIAS_AFTER: &[&str] = &[
    ";", ";;", ";&", "|", "||", "|&", "&", "&&", "&|", "(", "{", "{|", "\n", ")", "}", "if",
    "then", "elif", "else", "do", "while", "until", "!", "time", "coproc",
];

fn is_assignment_word(t: &ATok) -> bool {
    t.plain().is_some_and(|p| {
        p.find('=').is_some_and(|e| {
            e > 0
                && is_name_start(p.chars().next().unwrap_or(' '))
                && p[..e]
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
    })
}

/// Extract word texts from an alias body for transitive-closure checks.
fn body_words(body: &str) -> Vec<String> {
    let mut words: Vec<String> = body
        .split(|c: char| c.is_whitespace() || ";|&()".contains(c))
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    for (t, _) in alias_scan(body).toks {
        if let ATok::Word(w) = t
            && let Some(s) = simple_text(&w)
            && !words.contains(&s)
        {
            words.push(s);
        }
    }
    words
}

/// Spec v2.6. `zsh -n` does not expand aliases, sourced zsh does. Returns
/// the line at which the translation must stop because an alias whose body
/// is not simple may be expanded from there, or because an `alias` word
/// appears in a form the scan cannot classify, with the reason.
fn alias_grammar_stop(bytes: &[u8]) -> Option<(usize, String)> {
    let text = String::from_utf8_lossy(bytes);
    let scan = alias_scan(&text);
    let toks = &scan.toks;
    let mut best: Option<(usize, String)> = None;
    let consider = |line: usize, why: String, best: &mut Option<(usize, String)>| {
        if best.as_ref().is_none_or(|(b, _)| line < *b) {
            *best = Some((line, why));
        }
    };
    for (line, why) in &scan.hidden {
        consider(
            *line,
            format!(
                "not read past line {line}: {why}, which the alias check cannot classify; the zsh syntax check cannot be trusted from here"
            ),
            &mut best,
        );
    }
    // Non-simple aliases seen so far: name -> earliest line it became non-simple.
    // Monotonic: a redefinition never removes a name (untaken branches / uncalled functions).
    let mut syntax: BTreeMap<String, usize> = BTreeMap::new();
    // All alias definitions seen so far: (name, body_words, global, suffix)
    // for forward-reference transitive closure.
    let mut all_defs: Vec<(String, Vec<String>, bool, bool)> = Vec::new();
    let mut cmd_pos = true;
    let mut k = 0;
    while k < toks.len() {
        let (t, line) = &toks[k];
        let line = *line;
        match t {
            ATok::Op(o) => {
                if o.starts_with('<') || o.starts_with('>') {
                    // skip the redirection target
                    k += 2;
                    continue;
                }
                cmd_pos = PLAIN_ALIAS_AFTER.contains(&o.as_str());
                k += 1;
                continue;
            }
            ATok::Word(w) => {
                let plain = t.plain();
                let word_text = simple_text(w);
                let is_alias_word = word_text.as_deref() == Some("alias");
                if is_alias_word && cmd_pos {
                    // Classify the plain `alias` command until its terminator.
                    let mut j = k + 1;
                    let mut global = false;
                    let mut suffix = false;
                    let mut classified = true;
                    let mut defs: Vec<(String, Option<String>)> = Vec::new();
                    let mut no_more_opts = false;
                    while j < toks.len() {
                        let (a, _) = &toks[j];
                        match a {
                            ATok::Op(o) if o.starts_with('<') || o.starts_with('>') => {
                                // B3: redirection inside `alias` command fails closed;
                                // keep scanning to the command terminator.
                                classified = false;
                                j += 1;
                                continue;
                            }
                            ATok::Op(_) => break,
                            ATok::Word(aw) => {
                                // B4: any `$'...'` or opaque word inside `alias` fails closed.
                                if aw.iter().any(|p| matches!(p, Piece::DollarSingle(_))) {
                                    classified = false;
                                    j += 1;
                                    continue;
                                }
                                let is_unquoted_plain = aw.len() == 1
                                    && matches!(&aw[0], Piece::Lit { quoted: false, .. });
                                let Some(decoded) = simple_text(aw) else {
                                    // Opaque piece: still allow plain `name=opaque_body`
                                    // (marks `name` non-simple without stopping if unused).
                                    match def_of_word(aw) {
                                        Some(d) => defs.push(d),
                                        None => classified = false,
                                    }
                                    j += 1;
                                    continue;
                                };
                                if !no_more_opts
                                    && (decoded.starts_with('-') || decoded.starts_with('+'))
                                {
                                    if !is_unquoted_plain {
                                        // B2: quoted/escaped option fails closed.
                                        classified = false;
                                    } else if decoded == "--" {
                                        no_more_opts = true;
                                    } else if decoded.len() == 1 {
                                        classified = false;
                                    } else {
                                        for f in decoded.chars().skip(1) {
                                            match f {
                                                'g' => global = decoded.starts_with('-'),
                                                's' => suffix = decoded.starts_with('-'),
                                                'r' | 'm' | 'L' => {}
                                                _ => classified = false,
                                            }
                                        }
                                    }
                                    j += 1;
                                    continue;
                                }
                                if decoded.contains('=') {
                                    // B1: definition must have unquoted name and unquoted `=`.
                                    match def_of_word(aw) {
                                        Some(d) => defs.push(d),
                                        None => classified = false,
                                    }
                                } else if !is_unquoted_plain || decoded.contains('$') {
                                    // Non-definition arg: only plain unquoted `alias NAME` allowed.
                                    classified = false;
                                }
                                j += 1;
                            }
                        }
                    }
                    if !classified {
                        consider(
                            line,
                            format!(
                                "not read past line {line}: an `alias` command here cannot be classified; the zsh syntax check cannot be trusted from here"
                            ),
                            &mut best,
                        );
                    }
                    let mut newly_bad = false;
                    for (name, body_opt) in defs {
                        let words = body_opt.as_deref().map(body_words).unwrap_or_default();
                        let names_syntax = words.iter().any(|x| syntax.contains_key(x));
                        let body_alias = words.iter().any(|x| x == "alias");
                        let bad = body_opt.as_deref().is_none_or(|b| !alias_body_is_simple(b))
                            || names_syntax
                            || body_alias;
                        all_defs.push((name.clone(), words, global, suffix));
                        if bad {
                            if global || suffix {
                                consider(
                                    line,
                                    format!(
                                        "not read past line {line}: the {} alias `{name}` defined here has a body that is shell syntax, and zsh expands it when the file is sourced, which `zsh -n` does not; the zsh syntax check cannot be trusted from here",
                                        if global { "global" } else { "suffix" }
                                    ),
                                    &mut best,
                                );
                            }
                            if let std::collections::btree_map::Entry::Vacant(e) =
                                syntax.entry(name)
                            {
                                e.insert(line);
                                newly_bad = true;
                            }
                        }
                    }
                    // B5: transitive closure over earlier definitions that mention
                    // any alias now in `syntax` (forward references).
                    if newly_bad {
                        loop {
                            let mut changed = false;
                            for (dname, dwords, dglob, dsuff) in &all_defs {
                                if !syntax.contains_key(dname)
                                    && dwords.iter().any(|x| syntax.contains_key(x))
                                {
                                    syntax.insert(dname.clone(), line);
                                    changed = true;
                                    if *dglob || *dsuff {
                                        consider(
                                            line,
                                            format!(
                                                "not read past line {line}: the {} alias `{dname}` expands to a non-simple alias defined here, and zsh expands it when the file is sourced, which `zsh -n` does not; the zsh syntax check cannot be trusted from here",
                                                if *dglob { "global" } else { "suffix" }
                                            ),
                                            &mut best,
                                        );
                                    }
                                }
                            }
                            if !changed {
                                break;
                            }
                        }
                    }
                    cmd_pos = false;
                    k = j;
                    continue;
                }
                if is_alias_word {
                    // B6: any `alias` word outside a plain `alias` command fails closed
                    // (no `command alias` exemption, since `command()` can shadow it).
                    consider(
                        line,
                        format!(
                            "not read past line {line}: the word `alias` appears here outside a plain `alias name=body` command, so the alias check cannot tell whether it defines an alias; the zsh syntax check cannot be trusted from here"
                        ),
                        &mut best,
                    );
                    cmd_pos = false;
                    k += 1;
                    continue;
                }
                // B6: any later word matching a non-simple alias stops at this line;
                // an opaque word in command position also stops while non-simple aliases exist.
                if !syntax.is_empty() {
                    if let Some(wt) = &word_text
                        && let Some(&def_line) = syntax.get(wt)
                    {
                        consider(
                            line,
                            format!(
                                "not read past line {line}: the alias `{wt}` defined on line {def_line} has a body that is shell syntax, and zsh expands it when the file is sourced, which `zsh -n` does not; the zsh syntax check cannot be trusted from here"
                            ),
                            &mut best,
                        );
                    } else if cmd_pos && word_is_opaque(w) {
                        let (name, def_line) = syntax.iter().next().unwrap();
                        consider(
                            line,
                            format!(
                                "not read past line {line}: the alias `{name}` defined on line {def_line} has a body that is shell syntax, and zsh expands it when the file is sourced, which `zsh -n` does not; the zsh syntax check cannot be trusted from here"
                            ),
                            &mut best,
                        );
                    }
                }
                if cmd_pos && !is_assignment_word(t) {
                    cmd_pos = plain.is_some_and(|p| PLAIN_ALIAS_AFTER.contains(&p));
                }
                k += 1;
            }
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> Import {
        translate(s.as_bytes())
    }

    fn skipped_line(imp: &Import, line: usize) -> Option<&str> {
        imp.skipped
            .iter()
            .find(|s| s.0 == line)
            .map(|s| s.2.as_str())
    }

    fn rt(imp: &Import) {
        let text = render(imp, "test");
        verify(imp, &text).unwrap_or_else(|e| panic!("{e}\n{text}"));
    }

    #[test]
    fn a_plain_zshrc_is_translated() {
        let imp = t("# my zshrc\n\
             alias ll='ls -la'\n\
             alias gs=\"git status\"\n\
             export EDITOR=vim\n\
             export PATH=\"$HOME/bin:$PATH\"\n\
             setopt autocd\n\
             unsetopt nomatch\n\
             bindkey -v\n");
        assert_eq!(imp.aliases["ll"], "ls -la");
        assert_eq!(imp.aliases["gs"], "git status");
        assert_eq!(imp.env["EDITOR"], "vim");
        assert_eq!(imp.prepend, vec!["~/bin"]);
        assert_eq!(imp.auto_cd, Some(true));
        assert_eq!(imp.vi_mode, Some(true));
        assert!(
            skipped_line(&imp, 7)
                .unwrap()
                .contains("no oxsh equivalent")
        );
        assert_eq!(imp.skipped.len(), 1);
        rt(&imp);
    }

    #[test]
    fn alias_bodies_with_shell_syntax_are_skipped() {
        for (src, why) in [
            ("alias x='a;b'", "`;`"),
            ("alias x='a|b'", "`|`"),
            ("alias x='a && b'", "`&`"),
            ("alias x='a > f'", "`>`"),
            ("alias x='echo \"hi\"'", "`\"`"),
            ("alias x='echo $HOME'", "`$`"),
            ("alias x='ls *.txt'", "`*`"),
            ("alias x='a `b`'", "`"),
            ("alias x='a\\b'", "`\\`"),
            ("alias x='(a)'", "`(`"),
            ("alias x='{ a; }'", "`{`"),
            ("alias x='a #c'", "`#`"),
            ("alias x='sudo '", "trailing space"),
            ("alias x='noglob find'", "precommand"),
            ("alias x=''", "empty"),
            ("alias x='=ls'", "`=`"),
            ("alias x='~root/bin'", "`~`"),
            ("alias x='a\tb'", "shell syntax"),
        ] {
            let imp = t(src);
            assert!(imp.aliases.is_empty(), "{src}: {:?}", imp.aliases);
            let w = skipped_line(&imp, 1).unwrap_or_else(|| panic!("{src}"));
            assert!(w.contains(why), "{src}: {w}");
        }
    }

    #[test]
    fn dynamic_values_are_skipped() {
        for src in [
            "export A=$(whoami)",
            "export A=\"x$(whoami)\"",
            "export A=`whoami`",
            "export A=\"`whoami`\"",
            "export A=${B:-x}",
            "export A=$'a\\nb'",
            "export A=$B",
            "export A=\"$B\"",
            "export A=$((1+2))",
            "export A=$[1+2]",
            "export A=$?",
            "export A=*.txt",
            "export A=~root",
            "export A==ls",
            "export A=a{b,c}",
            "export A=\"$(echo \")\")\"",
            "export A=/x:~/y",
            "alias a=$(evil)",
            "alias a=\"$(evil)\"",
            "alias $(evil)=x",
        ] {
            let imp = t(src);
            assert!(
                imp.env.is_empty() && imp.aliases.is_empty(),
                "{src}: {imp:?}"
            );
            assert!(skipped_line(&imp, 1).is_some(), "{src}");
        }
    }

    #[test]
    fn quoting_is_read_like_zsh() {
        let imp = t("export A='$HOME literal'\n\
             export B=\"a b\"\n\
             export C=a\\ b\n\
             export D='it'\\''s'\n\
             export E=\"q\\\"uote\"\n\
             export F='back\\slash'\n\
             export G=\"\"\n\
             export H=''\n\
             export I=\"\\$x\"\n");
        assert_eq!(imp.env["A"], "$HOME literal");
        assert_eq!(imp.env["B"], "a b");
        assert_eq!(imp.env["C"], "a b");
        assert_eq!(imp.env["D"], "it's");
        assert_eq!(imp.env["E"], "q\"uote");
        assert_eq!(imp.env["F"], "back\\slash");
        assert_eq!(imp.env["G"], "");
        assert_eq!(imp.env["H"], "");
        assert_eq!(imp.env["I"], "$x");
        rt(&imp);
    }

    #[test]
    fn a_quote_cannot_split_a_line_into_operators() {
        // `;` and `|` inside quotes are data, never separators
        let imp = t("export A='x; alias evil=rm'\nexport B=\"y | alias evil2=rm\"\n");
        assert!(imp.aliases.is_empty(), "{imp:?}");
        assert_eq!(imp.env["A"], "x; alias evil=rm");
        assert_eq!(imp.env["B"], "y | alias evil2=rm");
        rt(&imp);
        // and the TOML written for them stays one value each
        let text = render(&imp, "t");
        let c: crate::config::Config = toml::from_str(&text).unwrap();
        assert!(c.aliases.is_empty());
    }

    #[test]
    fn here_document_bodies_are_never_commands() {
        let imp = t("cat <<EOF\nalias evil=rm\nexport EVIL=1\nEOF\nalias ok=ls\n");
        assert_eq!(imp.aliases.keys().collect::<Vec<_>>(), ["ok"]);
        assert!(imp.env.is_empty());
        assert!(skipped_line(&imp, 2).unwrap().contains("here-document"));
        let imp = t("cat <<-'END' >f\n\talias evil=rm\n\tEND\nalias ok=ls\n");
        assert_eq!(imp.aliases.keys().collect::<Vec<_>>(), ["ok"]);
        // two here-documents on one line: both bodies are skipped
        let imp = t("cat <<A <<B\nalias e1=x\nA\nalias e2=x\nB\nalias ok=ls\n");
        assert_eq!(imp.aliases.keys().collect::<Vec<_>>(), ["ok"]);
        // never closed: nothing after it is translated
        let imp = t("cat <<EOF\nalias evil=rm\n");
        assert!(imp.aliases.is_empty());
        // here-string is not a here-document but still a redirection
        let imp = t("cat <<< 'alias x=y'\nalias ok=ls\n");
        assert_eq!(imp.aliases.keys().collect::<Vec<_>>(), ["ok"]);
    }

    #[test]
    fn blocks_and_functions_are_skipped_and_followed() {
        let src = "if [[ -n $X ]]; then\n  alias a=b\nfi\n\
                   f() {\n  export F=1\n}\n\
                   function g {\n  alias g=h\n}\n\
                   for i in 1 2; do\n  alias i=j\ndone\n\
                   case $x in\n  a) alias c=d ;;\n  (b) alias e=f ;;\nesac\n\
                   foreach x (a b)\n alias k=l\nend\n\
                   while true; do alias w=x; done\n\
                   h() { alias h=i; }\n\
                   ( alias sub=x )\n\
                   { alias grp=x }\n\
                   alias ok=ls\n";
        let imp = t(src);
        assert_eq!(imp.aliases.keys().collect::<Vec<_>>(), ["ok"], "{imp:?}");
        assert!(imp.env.is_empty());
        assert!(imp.stopped_at.is_none(), "{imp:?}");
    }

    #[test]
    fn a_mismatched_block_stops_the_translation() {
        let imp = t("alias a=b\nfi\nalias c=d\nexport X=1\n");
        assert_eq!(imp.stopped_at, Some(2));
        assert!(!imp.aliases.contains_key("c"));
        assert!(imp.env.is_empty());
        assert!(imp.aliases.contains_key("a"));
        assert!(render(&imp, "t").contains("not read past line 2"));
    }

    #[test]
    fn a_later_untranslated_change_drops_the_earlier_value() {
        let imp = t("alias a=b\nif x; then alias a=c; fi\n");
        assert!(imp.aliases.is_empty(), "{imp:?}");
        assert!(skipped_line(&imp, 1).unwrap().contains("line 2 changes it"));
        let imp = t("export E=1\nexport E=$(x)\n");
        assert!(imp.env.is_empty());
        let imp = t("export PATH=/a:$PATH\nPATH=/only\n");
        assert!(imp.prepend.is_empty());
        let imp = t("export E=1\nf() {\n export E=2\n}\n");
        assert!(imp.env.is_empty());
        let imp = t("alias a=b\nalias -g a=c\n");
        assert!(imp.aliases.is_empty());
        // a translated later value simply wins
        let imp = t("alias a=b\nalias a=c\n");
        assert_eq!(imp.aliases["a"], "c");
        // unalias removes
        let imp = t("alias a=b\nunalias a\n");
        assert!(imp.aliases.is_empty());
    }

    #[test]
    fn path_prepends_only() {
        let imp = t("export PATH=/a:$PATH\n\
             PATH=\"$HOME/b:/c:${PATH}\"\n\
             path=(/d $path)\n\
             export PATH=$PATH:/append\n\
             export PATH=/a:$PATH\n");
        // later prepends come first; duplicates keep the first place
        assert_eq!(imp.prepend, vec!["/a", "/d", "~/b", "/c"]);
        assert!(skipped_line(&imp, 4).unwrap().contains("appends"));
        rt(&imp);
        for (src, why) in [
            ("PATH=:$PATH", "empty PATH entry"),
            ("PATH=/x:$PATH:$PATH", "more than once"),
            ("PATH=\"~/x:$PATH\"", "quoted `~`"),
            ("PATH=/x:~/y:$PATH", "after `:`"),
            ("path+=(/x)", "appends"),
            ("PATH=$PATH", "adds nothing"),
            ("PATH=$(x):$PATH", "command substitution"),
            ("export PATH", "without a value"),
            ("typeset -U path", "not imported"),
        ] {
            let imp = t(src);
            assert!(imp.prepend.is_empty(), "{src}");
            let w = skipped_line(&imp, 1).unwrap_or_else(|| panic!("{src}"));
            assert!(w.contains(why), "{src}: {w}");
        }
    }

    #[test]
    fn options_with_an_equivalent_are_translated() {
        let imp = t("setopt AUTO_CD\nsetopt no_glob\nunsetopt nohistignoredups\nbindkey -e\n");
        assert_eq!(imp.auto_cd, Some(true));
        assert_eq!(imp.glob, Some(false));
        assert_eq!(imp.ignore_dups, Some(true));
        assert_eq!(imp.vi_mode, Some(false));
        rt(&imp);
        let imp = t("setopt extendedglob\nsetopt -o autocd\nbindkey '^R' history\n");
        assert_eq!(imp.auto_cd, None);
        assert_eq!(imp.skipped.len(), 3);
    }

    #[test]
    fn shell_managed_and_unexported_names_are_skipped() {
        let imp = t(
            "export HISTFILE=~/.h\nexport ZSH=~/.oh-my-zsh\nFOO=bar\nexport PS1=x\nA=1 cmd\nexport -x B=1\nexport 'Q'=1\nreadonly R=1\n",
        );
        assert!(imp.env.is_empty(), "{imp:?}");
        assert_eq!(imp.skipped.len(), 8);
    }

    #[test]
    fn code_running_lines_are_flagged() {
        let imp = t(
            "source $ZSH/oh-my-zsh.sh\n. ~/.aliases\neval \"$(starship init zsh)\"\nzinit light x\n",
        );
        assert_eq!(imp.runs_code, vec![1, 2, 3, 4]);
        let text = render(&imp, "t");
        assert!(text.contains("may set or override more"));
    }

    #[test]
    fn crlf_nul_and_invalid_utf8() {
        let imp = t("alias a=b\r\nexport E=x\r\n");
        assert_eq!(imp.aliases["a"], "b");
        assert_eq!(imp.env["E"], "x");
        let imp = translate(b"alias a=\xff\nalias b=c\nalias n=x\x00y\nalias d=e\n");
        assert_eq!(imp.aliases.keys().collect::<Vec<_>>(), ["b", "d"]);
        assert!(skipped_line(&imp, 1).unwrap().contains("UTF-8"));
        assert!(skipped_line(&imp, 3).unwrap().contains("NUL"));
        // a CR in the middle of a line is not a line end
        let imp = t("alias a=b\rc\n");
        assert!(imp.aliases.is_empty());
        // no trailing newline
        assert_eq!(t("alias a=b").aliases["a"], "b");
        assert_eq!(t(""), Import::default());
    }

    #[test]
    fn continuations_and_open_constructs() {
        let imp = t("alias a=b\\\n  c\nalias ok=ls\n");
        assert_eq!(imp.aliases.keys().collect::<Vec<_>>(), ["ok"]);
        assert!(skipped_line(&imp, 1).unwrap().contains("spans lines 1-2"));
        let imp = t("alias a=b\\");
        assert!(imp.aliases.is_empty(), "{imp:?}");
        let imp = t("export A='multi\nline'\nalias ok=ls\n");
        assert_eq!(imp.aliases.keys().collect::<Vec<_>>(), ["ok"]);
        assert!(imp.env.is_empty());
        for src in [
            "alias a='open\n",
            "alias a=\"open\n",
            "x=$(\n",
            "a=(\n",
            "alias a=b\\\n",
        ] {
            let imp = t(&format!("{src}alias z=ls\n"));
            assert!(imp.aliases.is_empty(), "{src:?}: {imp:?}");
            assert!(!imp.skipped.is_empty(), "{src:?}");
        }
    }

    #[test]
    fn terminal_controls_never_reach_the_output_raw() {
        let imp = translate(b"alias \x1b[2J=x\nfoo \x1b]0;evil\x07\nexport V='\x1b[31m'\n");
        let text = render(&imp, "\x1b[2J");
        assert!(!text.contains('\x1b'), "{text:?}");
        assert!(!text.contains('\x07'));
        // the value itself is TOML-escaped and reads back
        assert_eq!(imp.env["V"], "\x1b[31m");
        rt(&imp);
    }

    #[test]
    fn toml_escaping_round_trips() {
        let imp = t(
            "export A='a\"b\\\\c'\nexport B='ü ✓ 𝄞'\nexport C='#not a comment'\nexport D='[x]'\nalias 'q'=x\n",
        );
        rt(&imp);
        assert_eq!(imp.env["A"], "a\"b\\\\c");
    }

    /// Pathological inputs end quickly and never panic (I2).
    #[test]
    fn huge_and_nested_inputs_stay_bounded() {
        let start = std::time::Instant::now();
        // an open quote at the top of a 1 MiB file: re-lexing stays bounded
        let mut s = String::from("alias a='\n");
        while s.len() < INPUT_LIMIT as usize - 8 {
            s.push_str("x y z\n");
        }
        let imp = t(&s);
        assert!(imp.aliases.is_empty());
        assert!(imp.stopped_at.is_some());
        // deep nesting
        let deep = "export A=".to_string() + &"$(".repeat(200_000) + &")".repeat(200_000);
        let _ = t(&deep);
        let deep = "export A=".to_string() + &"\"$(".repeat(100_000);
        let _ = t(&deep);
        // one huge line
        let _ = t(&"a".repeat(INPUT_LIMIT as usize));
        // many short lines, all translated
        let many: String = (0..50_000).map(|i| format!("alias a{i}=b\n")).collect();
        assert_eq!(t(&many).aliases.len(), 50_000);
        // many blocks
        let blocks = "if x; then\n".repeat(50_000);
        let _ = t(&blocks);
        assert!(start.elapsed() < std::time::Duration::from_secs(60));
    }

    /// Random input never panics, and nothing imported ever carries shell
    /// syntax into an alias body (I1) or a value TOML cannot hold.
    #[test]
    fn random_input_invariants() {
        let alphabet: &[u8] = b"aliasexportPATH=$:~/'\"\\`(){}[];|&<>#* \t\n\rsetopt-+!.,0x\xff";
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let words: [&[u8]; 12] = [
            b"alias ", b"export ", b"PATH=", b"$PATH", b"setopt ", b"a=", b"'", b"\"", b"\n",
            b"<<E\n", b"E\n", b"if ",
        ];
        for _ in 0..30_000 {
            let len = (next() % 60) as usize;
            let mut v = Vec::new();
            for _ in 0..len {
                if next() % 3 == 0 {
                    v.extend_from_slice(words[(next() % 12) as usize]);
                } else {
                    v.push(alphabet[(next() % alphabet.len() as u64) as usize]);
                }
            }
            let imp = translate(&v);
            for (name, body) in &imp.aliases {
                assert!(check_alias_body(body).is_ok(), "{v:?}: {name} = {body:?}");
                assert!(
                    body.chars()
                        .all(|c| safe_unquoted(c) || c == ' ' || c == '~'),
                    "{v:?}"
                );
            }
            for d in &imp.prepend {
                assert!(!d.is_empty(), "{v:?}");
            }
            let text = render(&imp, "r");
            verify(&imp, &text).unwrap_or_else(|e| panic!("{v:?}: {e}"));
        }
    }

    // ── files ──

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "oxsh-importzsh-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn read_rc_refuses_what_is_not_a_small_regular_file() {
        let d = tmp("read");
        let f = d.join("rc");
        std::fs::write(&f, "alias a=b\n").unwrap();
        assert_eq!(read_rc(&f).unwrap(), b"alias a=b\n");
        // a symlink to a regular file is read
        let l = d.join("link");
        std::os::unix::fs::symlink(&f, &l).unwrap();
        assert!(read_rc(&l).is_ok());
        // a directory, a dangling link, a missing file
        assert!(read_rc(&d).unwrap_err().contains("directory"));
        std::os::unix::fs::symlink(d.join("none"), d.join("dangling")).unwrap();
        assert!(read_rc(&d.join("dangling")).is_err());
        assert!(read_rc(&d.join("none")).is_err());
        // a FIFO is refused without blocking
        let fifo = d.join("fifo");
        let st = std::process::Command::new("mkfifo").arg(&fifo).status();
        if st.is_ok_and(|s| s.success()) {
            assert!(read_rc(&fifo).unwrap_err().contains("FIFO"));
        }
        // a device
        assert!(
            read_rc(Path::new("/dev/zero"))
                .unwrap_err()
                .contains("device")
        );
        // larger than the limit: refused, not cut
        let big = d.join("big");
        std::fs::write(&big, vec![b'#'; INPUT_LIMIT as usize + 1]).unwrap();
        assert!(read_rc(&big).unwrap_err().contains("larger"));
        std::fs::write(&big, vec![b'#'; INPUT_LIMIT as usize]).unwrap();
        assert!(read_rc(&big).is_ok());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn write_target_backs_up_and_refuses_symlinks() {
        let d = tmp("write");
        let target = d.join(TARGET_NAME);
        assert_eq!(write_target(&target, "one\n", "S").unwrap(), None);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "one\n");
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let b = write_target(&target, "two\n", "S").unwrap().unwrap();
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "one\n");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "two\n");
        // a second backup with the same stamp gets a new name
        let b2 = write_target(&target, "three\n", "S").unwrap().unwrap();
        assert_ne!(b, b2);
        assert_eq!(std::fs::read_to_string(&b2).unwrap(), "two\n");
        // a symlink target is refused and its destination untouched
        let victim = d.join("victim");
        std::fs::write(&victim, "keep").unwrap();
        let link = d.join("link.toml");
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        assert!(
            write_target(&link, "x", "S")
                .unwrap_err()
                .contains("symlink")
        );
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        // a directory target is refused
        let dir_t = d.join("dir.toml");
        std::fs::create_dir(&dir_t).unwrap();
        assert!(
            write_target(&dir_t, "x", "S")
                .unwrap_err()
                .contains("directory")
        );
        // no temporary file is left behind
        let left: Vec<_> = std::fs::read_dir(&d)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(left.is_empty(), "{left:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    fn run(home: &Path, opts: Opts, answer: Option<&str>) -> (i32, String, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut input = answer.map(|a| std::io::Cursor::new(a.as_bytes().to_vec()));
        let ans = input.as_mut().map(|c| c as &mut dyn std::io::BufRead);
        let rc = run_with(Some(home), &opts, ans, &mut out, &mut err, "STAMP");
        (
            rc,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn the_command_previews_asks_and_writes() {
        let home = tmp("cmd");
        std::fs::write(home.join(".zshrc"), "alias ll='ls -la'\nsource x\n").unwrap();
        std::fs::write(home.join(".oxshrc"), "# mine\n").unwrap();
        let target = home.join(TARGET_NAME);
        let no = |w| Opts {
            from: None,
            write: w,
            zsh: None,
            // these tests exercise the built-in checks only
            no_zsh_check: true,
        };
        // no terminal, no --write: a preview only
        let (rc, out, _) = run(&home, no(false), None);
        assert_eq!(rc, 0);
        assert!(out.contains("\"ll\" = \"ls -la\""), "{out}");
        assert!(out.contains("Nothing written"));
        assert!(!target.exists());
        // a terminal that says no / nothing / something else
        for a in ["n\n", "", "yess\n", "\n"] {
            let (rc, _, _) = run(&home, no(false), Some(a));
            assert_eq!(rc, 0);
            assert!(!target.exists(), "{a:?}");
        }
        // a terminal that says yes
        let (rc, out, _) = run(&home, no(false), Some("YES\n"));
        assert_eq!(rc, 0, "{out}");
        assert!(target.exists());
        // --write: the earlier file is backed up first
        let (rc, out, _) = run(&home, no(true), None);
        assert_eq!(rc, 0);
        assert!(out.contains("Backed up"), "{out}");
        assert!(home.join(format!("{TARGET_NAME}.bak.STAMP")).exists());
        // ~/.oxshrc is never touched
        assert_eq!(
            std::fs::read_to_string(home.join(".oxshrc")).unwrap(),
            "# mine\n"
        );
        // --from, and errors
        std::fs::write(home.join("other"), "export E=1\n").unwrap();
        let (rc, out, _) = run(
            &home,
            Opts {
                from: Some(home.join("other").display().to_string()),
                write: false,
                zsh: None,
                // these tests exercise the built-in checks only
                no_zsh_check: true,
            },
            None,
        );
        assert_eq!(rc, 0);
        assert!(out.contains("\"E\" = \"1\""));
        let (rc, _, err) = run(
            &home,
            Opts {
                from: Some(home.join("missing").display().to_string()),
                write: true,
                zsh: None,
                // these tests exercise the built-in checks only
                no_zsh_check: true,
            },
            None,
        );
        assert_eq!(rc, 1);
        assert!(err.contains("cannot read"));
        // nothing to import: nothing written even with --write
        std::fs::write(home.join("empty"), "# nothing\n").unwrap();
        std::fs::remove_file(&target).unwrap();
        let (rc, out, _) = run(
            &home,
            Opts {
                from: Some(home.join("empty").display().to_string()),
                write: true,
                zsh: None,
                // these tests exercise the built-in checks only
                no_zsh_check: true,
            },
            None,
        );
        assert_eq!(rc, 0);
        assert!(out.contains("Nothing to import"));
        assert!(!target.exists());
        // a symlinked target is refused with exit 1
        std::os::unix::fs::symlink(home.join(".oxshrc"), &target).unwrap();
        let (rc, _, err) = run(&home, no(true), None);
        assert_eq!(rc, 1);
        assert!(err.contains("symlink"), "{err}");
        assert_eq!(
            std::fs::read_to_string(home.join(".oxshrc")).unwrap(),
            "# mine\n"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn no_home_is_an_error() {
        let (mut o, mut e) = (Vec::new(), Vec::new());
        let rc = run_with(
            None,
            &Opts {
                from: None,
                write: false,
                zsh: None,
                // these tests exercise the built-in checks only
                no_zsh_check: true,
            },
            None,
            &mut o,
            &mut e,
            "S",
        );
        assert_eq!(rc, 1);
    }

    // ── validator extra tests (PR #50 round 1; see reviews/validator-pr50-r1.md) ──

    #[test]
    fn v1_unsetopt_of_a_plain_name_turns_it_off() {
        let imp = t("setopt autocd glob histignoredups\nunsetopt autocd glob histignoredups\n");
        assert_eq!(
            (imp.auto_cd, imp.glob, imp.ignore_dups),
            (Some(false), Some(false), Some(false))
        );
        let imp = t("unsetopt autocd\nunsetopt glob\nunsetopt histignoredups\n");
        assert_eq!(
            (imp.auto_cd, imp.glob, imp.ignore_dups),
            (Some(false), Some(false), Some(false))
        );
        // `no` prefix: negates once, twice cancels
        let imp = t("setopt noautocd\nsetopt noglob\nsetopt nohistignoredups\n");
        assert_eq!(
            (imp.auto_cd, imp.glob, imp.ignore_dups),
            (Some(false), Some(false), Some(false))
        );
        let imp = t("unsetopt noautocd\nunsetopt noglob\nunsetopt nohistignoredups\n");
        assert_eq!(
            (imp.auto_cd, imp.glob, imp.ignore_dups),
            (Some(true), Some(true), Some(true))
        );
        rt(&imp);
    }

    #[test]
    fn v2_bindkey_with_anything_else_is_not_the_mode_switch() {
        for src in [
            "bindkey -v x",
            "bindkey -e -v",
            "bindkey -v -v",
            "bindkey -e '^R' foo",
        ] {
            let imp = t(src);
            assert_eq!(imp.vi_mode, None, "{src}");
            assert!(skipped_line(&imp, 1).is_some(), "{src}");
        }
        assert_eq!(t("bindkey -v").vi_mode, Some(true));
        assert_eq!(t("bindkey -e").vi_mode, Some(false));
    }

    #[test]
    fn v3_exported_names_follow_the_spec_pattern() {
        for src in [
            "export 1BAD=x",
            "export A.B=x",
            "export A-B=x",
            "export A/B=x",
            "export A+=x",
            "export 9=1",
        ] {
            let imp = t(src);
            assert!(imp.env.is_empty(), "{src}: {:?}", imp.env);
            assert!(skipped_line(&imp, 1).is_some(), "{src}");
        }
        let imp = t("export _ok1=x\nexport a=1\nexport Z9_=2\n");
        assert_eq!(imp.env.len(), 3, "{imp:?}");
    }

    #[test]
    fn v4_alias_names_follow_the_spec_set() {
        for src in [
            "alias a/b=x",
            "alias a:b=x",
            "alias a^b=x",
            "alias a=b c=d e/f=g",
        ] {
            let imp = t(src);
            assert!(
                !imp.aliases.contains_key("a/b")
                    && !imp.aliases.contains_key("a:b")
                    && !imp.aliases.contains_key("a^b")
                    && !imp.aliases.contains_key("e/f"),
                "{src}: {:?}",
                imp.aliases
            );
            assert!(skipped_line(&imp, 1).is_some(), "{src}");
        }
        let imp = t("alias a.b,c+d@e%f-g=x\n");
        assert_eq!(imp.aliases["a.b,c+d@e%f-g"], "x");
    }

    #[test]
    fn v5_home_is_rewritten_only_at_the_start_and_before_a_slash() {
        for src in [
            "export A=${HOME}x",
            "export A=\"${HOME}x\"",
            "export A=x${HOME}",
            "export A=${HOME}:/x",
            "export A=\"$HOME\"x",
        ] {
            let imp = t(src);
            assert!(imp.env.is_empty(), "{src}: {:?}", imp.env);
        }
        assert_eq!(t("export A=$HOME").env["A"], "~");
        assert_eq!(t("export A=${HOME}/x").env["A"], "~/x");
        assert_eq!(t("export A=\"$HOME/x\"").env["A"], "~/x");
    }

    #[test]
    fn v6_a_tilde_inside_a_word_is_skipped() {
        for src in ["export A=a~", "export A=a~/x", "alias a=b~", "alias a=b~/x"] {
            let imp = t(src);
            assert!(imp.env.is_empty() && imp.aliases.is_empty(), "{src}");
            assert!(
                skipped_line(&imp, 1).unwrap().contains("`~`"),
                "{src}: {:?}",
                imp.skipped
            );
        }
    }

    #[test]
    fn v7_verify_rejects_text_that_does_not_read_back_as_the_translation() {
        let imp = t(
            "alias a=b\nexport E=1\nexport PATH=/p:$PATH\nsetopt autocd\nunsetopt glob\n\
             unsetopt histignoredups\nbindkey -v\n",
        );
        let good = render(&imp, "x");
        assert!(verify(&imp, &good).is_ok(), "{good}");
        for (from, to) in [
            ("\"a\" = \"b\"", "\"a\" = \"c\""),
            ("\"E\" = \"1\"", "\"E\" = \"2\""),
            ("\"/p\"", "\"/q\""),
            ("auto_cd = true", "auto_cd = false"),
            ("glob = false", "glob = true"),
            ("ignore_dups = false", "ignore_dups = true"),
            ("vi_mode = true", "vi_mode = false"),
        ] {
            let bad = good.replacen(from, to, 1);
            assert_ne!(bad, good, "{from}");
            assert!(verify(&imp, &bad).is_err(), "{from} -> {to}");
        }
        // an extra entry, and text that is not TOML
        let extra = good.replacen("[aliases]\n", "[aliases]\n\"zz\" = \"1\"\n", 1);
        assert!(verify(&imp, &extra).is_err());
        let extra = good.replacen("[env]\n", "[env]\n\"ZZ\" = \"1\"\n", 1);
        assert!(verify(&imp, &extra).is_err());
        assert!(verify(&imp, "[[[").is_err());
    }

    #[test]
    fn v8_a_precreated_temporary_name_is_never_followed_or_reused() {
        use std::os::unix::fs::symlink;
        let d = tmp("v8");
        let target = d.join(TARGET_NAME);
        let victim = d.join("victim");
        std::fs::write(&victim, "keep").unwrap();
        let first = d.join(format!(".{TARGET_NAME}.tmp.{}.0", std::process::id()));
        symlink(&victim, &first).unwrap();
        write_target(&target, "new\n", "S").unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new\n");
        assert!(
            !std::fs::symlink_metadata(&target)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn v9_a_previous_file_that_cannot_be_backed_up_is_not_replaced() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmp("v9");
        let target = d.join(TARGET_NAME);
        std::fs::write(&target, "old\n").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::File::open(&target).is_ok() {
            // running as root: permissions do not stop the copy; nothing to test
            let _ = std::fs::remove_dir_all(&d);
            return;
        }
        let e = write_target(&target, "new\n", "S").unwrap_err();
        assert!(e.contains("backup"), "{e}");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "old\n");
        let names: Vec<String> = std::fs::read_dir(&d)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec![TARGET_NAME.to_string()], "{names:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn v10_the_skipped_list_is_capped_but_counted() {
        let n = MAX_LISTED + 100;
        let src: String = (0..n).map(|i| format!("alias a{i}=$X\n")).collect();
        let imp = t(&src);
        assert_eq!(imp.skipped.len(), n);
        let text = render(&imp, "s");
        assert_eq!(text.matches("#   line ").count(), MAX_LISTED);
        assert!(
            text.contains("#   ... and 100 more"),
            "{}",
            &text[text.len() - 200..]
        );
        assert!(text.contains(&format!("# Skipped ({n} entries")));
    }

    #[test]
    fn v11_lines_after_a_stop_still_drop_earlier_values() {
        // the stray `}` stops the translation; the later lines are not read,
        // but they visibly set `a` and `E`
        let imp = t("alias a=b\nexport E=1\nalias keep=1\n}\nalias a=c\nexport E=2\nPATH=/x\n");
        assert!(imp.stopped_at.is_some());
        assert!(!imp.aliases.contains_key("a"), "{imp:?}");
        assert!(!imp.env.contains_key("E"), "{imp:?}");
        assert_eq!(imp.aliases["keep"], "1");
        let imp = t("export PATH=/p:$PATH\n}\nexport PATH=/q\n");
        assert!(imp.prepend.is_empty(), "{imp:?}");
    }

    #[test]
    fn v12_a_dropped_path_entry_is_reported() {
        let imp = t("export PATH=/a:$PATH\nPATH=/only\n");
        assert!(imp.prepend.is_empty());
        assert!(
            imp.skipped
                .iter()
                .any(|s| s.0 == 1 && s.2.contains("line 2 changes it")),
            "{:?}",
            imp.skipped
        );
    }

    /// I3 (validator, PR #50 round 1): thousands of PATH lines must not cost
    /// quadratic time. On f1732ca this takes ~25 s (debug, 10 000 lines) and
    /// 43 000 lines (the 1 MiB limit) do not finish in two minutes.
    #[test]
    fn many_path_lines_stay_fast() {
        let n = 10_000;
        let src: String = (0..n)
            .map(|i| format!("export PATH=/p{i}:$PATH\n"))
            .collect();
        let started = std::time::Instant::now();
        let imp = t(&src);
        assert_eq!(imp.prepend.len(), n);
        assert_eq!(imp.prepend[0], format!("/p{}", n - 1));
        let src: String = (0..n).map(|i| format!("path=(/q{i} $path)\n")).collect();
        let imp = t(&src);
        assert_eq!(imp.prepend.len(), n);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
    }

    // ── round 1 (PR #50): refuter B1 ──

    #[test]
    fn the_command_after_a_function_header_is_its_body() {
        for src in [
            "f()\nalias zz=b\nalias ok=ls\n",
            "function f\nexport ZZ=1\nalias ok=ls\n",
            "f()\nPATH=/zz:$PATH\nalias ok=ls\n",
            "f() \nalias zz=b\nalias ok=ls\n",
            "function f()\nalias zz=b\nalias ok=ls\n",
            // blank lines and comments in between
            "f()\n\n# c\n\nalias zz=b\nalias ok=ls\n",
            // the body is a block, a subshell or a compound command
            "f()\n{\n alias zz=b\n}\nalias ok=ls\n",
            "function f\n{\n alias zz=b\n}\nalias ok=ls\n",
            "f()\n( alias zz=b )\nalias ok=ls\n",
            "f()\nif x; then alias zz=b; fi\nalias ok=ls\n",
            "f()\nif x\nthen\n alias zz=b\nfi\nalias ok=ls\n",
            "f()\nfor i in 1; do alias zz=b; done\nalias ok=ls\n",
            "f()\ncase x in a) alias zz=b;; esac\nalias ok=ls\n",
            // a header whose body is another header: both bodies are skipped
            "f()\ng()\nalias zz=b\nalias ok=ls\n",
        ] {
            let imp = t(src);
            assert_eq!(
                imp.aliases.keys().collect::<Vec<_>>(),
                ["ok"],
                "{src:?}: {imp:?}"
            );
            assert!(
                imp.env.is_empty() && imp.prepend.is_empty(),
                "{src:?}: {imp:?}"
            );
            assert!(imp.stopped_at.is_none(), "{src:?}: {imp:?}");
        }
        let imp = t("f()\nalias zz=b\n");
        assert!(
            skipped_line(&imp, 2)
                .unwrap()
                .contains("body of the function defined on line 1")
        );
        // only the one command after the header is the body
        let imp = t("f()\nalias zz=b\nalias a=c\n");
        assert_eq!(imp.aliases.keys().collect::<Vec<_>>(), ["a"]);
        // a header at the end of the file
        let imp = t("alias a=c\nf()\n");
        assert!(
            imp.skipped.iter().any(|s| s.2.contains("body never comes")),
            "{imp:?}"
        );
        // a header with the body on the same line was already skipped
        let imp = t("f() alias zz=b\nalias ok=ls\n");
        assert_eq!(imp.aliases.keys().collect::<Vec<_>>(), ["ok"]);
        // a later value for a name set in a body that follows a header drops it
        let imp = t("export A=1\nf()\nA=2\n");
        assert!(imp.env.is_empty(), "{imp:?}");
    }

    // ── round 2 (PR #50): refuter B1 variant, validator F3, `repeat` ──

    #[test]
    fn a_term_after_a_function_header_keeps_the_body_pending() {
        // zsh: `name() [ term ] command`, term = one or more `;` or newlines
        for src in [
            "f();\nalias zz=b\nalias ok=ls\n",
            "f() ;\nalias zz=b\nalias ok=ls\n",
            "f() ;\nexport ZZ=1\nalias ok=ls\n",
            "f();\nPATH=/zz:$PATH\nalias ok=ls\n",
            "f();\n\n# c\nalias zz=b\nalias ok=ls\n",
            "f()\n;\nalias zz=b\nalias ok=ls\n",
            "f();\n;\nalias zz=b\nalias ok=ls\n",
            "function f;\nalias zz=b\nalias ok=ls\n",
            "function f ;\nalias zz=b\nalias ok=ls\n",
            "function f();\nalias zz=b\nalias ok=ls\n",
        ] {
            let imp = t(src);
            assert_eq!(
                imp.aliases.keys().collect::<Vec<_>>(),
                ["ok"],
                "{src:?}: {imp:?}"
            );
            assert!(
                imp.env.is_empty() && imp.prepend.is_empty(),
                "{src:?}: {imp:?}"
            );
        }
        let imp = t("f();\nalias zz=b\n");
        assert!(
            skipped_line(&imp, 2)
                .unwrap()
                .contains("body of the function defined on line 1"),
            "{imp:?}"
        );
    }

    #[test]
    fn a_command_on_the_same_line_after_the_header_is_the_body() {
        // validator F3: the same-line command is the body, the next line is not
        for src in [
            "function f; alias zz=b\nalias ok=ls\n",
            "function f ; alias zz=b\nalias ok=ls\n",
            "function f() alias zz=b\nalias ok=ls\n",
            "function f(); alias zz=b\nalias ok=ls\n",
            "f() alias zz=b\nalias ok=ls\n",
            "f(); alias zz=b\nalias ok=ls\n",
        ] {
            let imp = t(src);
            assert_eq!(
                imp.aliases.keys().collect::<Vec<_>>(),
                ["ok"],
                "{src:?}: {imp:?}"
            );
        }
        // `function f alias zz=b` (no term, no `()`): in zsh the words are all
        // function names, so the next line is the body (checked with zsh 5.9).
        // Over-skipping is fail closed.
        let imp = t("function f alias zz=b\nalias ok=ls\n");
        assert!(imp.aliases.is_empty(), "{imp:?}");
    }

    #[test]
    fn a_header_followed_by_an_operator_fails_closed() {
        for src in [
            "f() &\nalias zz=b\nalias ok=ls\n",
            "f() &&\nalias zz=b\nalias ok=ls\n",
            "f() |\nalias zz=b\nalias ok=ls\n",
            "f() > /dev/null\nalias zz=b\nalias ok=ls\n",
            "f() 2>/dev/null\nalias zz=b\nalias ok=ls\n",
            "function f > /dev/null\nalias zz=b\nalias ok=ls\n",
        ] {
            let imp = t(src);
            assert!(!imp.aliases.contains_key("zz"), "{src:?}: {imp:?}");
        }
    }

    #[test]
    fn short_form_repeat_takes_the_next_command_as_its_sublist() {
        for src in [
            "repeat 3\nalias zz=b\nalias ok=ls\n",
            "repeat 3;\nalias zz=b\nalias ok=ls\n",
            "repeat 3\n;\nalias zz=b\nalias ok=ls\n",
        ] {
            let imp = t(src);
            assert_eq!(
                imp.aliases.keys().collect::<Vec<_>>(),
                ["ok"],
                "{src:?}: {imp:?}"
            );
        }
        // same line, and the long form `do ... done`, do not lose the rest
        for src in [
            "repeat 3 alias zz=b\nalias ok=ls\n",
            "repeat 3 { alias zz=b }\nalias ok=ls\n",
            "repeat 3 do alias zz=b; done\nalias ok=ls\n",
            "repeat 3\ndo alias zz=b; done\nalias ok=ls\n",
        ] {
            let imp = t(src);
            assert_eq!(
                imp.aliases.keys().collect::<Vec<_>>(),
                ["ok"],
                "{src:?}: {imp:?}"
            );
            assert!(imp.stopped_at.is_none(), "{src:?}: {imp:?}");
        }
    }

    #[test]
    fn environment_variables_that_change_program_loading_are_not_imported() {
        for (src, name) in [
            ("export LD_PRELOAD=/tmp/x.so\n", "LD_PRELOAD"),
            ("export LD_LIBRARY_PATH=/tmp\n", "LD_LIBRARY_PATH"),
            (
                "export DYLD_INSERT_LIBRARIES=/tmp/x.dylib\n",
                "DYLD_INSERT_LIBRARIES",
            ),
            ("export BASH_ENV=/tmp/e\n", "BASH_ENV"),
            ("export ENV=/tmp/e\n", "ENV"),
            ("export PROMPT_COMMAND=id\n", "PROMPT_COMMAND"),
            ("export IFS=:\n", "IFS"),
        ] {
            let imp = t(src);
            assert!(imp.env.is_empty(), "{src}: {imp:?}");
            let w = skipped_line(&imp, 1).unwrap();
            assert!(w.contains("(security)") && w.contains(name), "{src}: {w}");
        }
        let imp = t("export EDITOR=vim\nexport LANG=C\n");
        assert_eq!(imp.env.len(), 2, "{imp:?}");
    }

    #[test]
    fn bidi_and_invisible_format_characters_are_escaped_in_the_output() {
        let imp = t("export T='a\u{202e}b\u{2066}c\u{200b}d\u{feff}e'\nalias q='x\u{202d}y'\n");
        let text = render(&imp, "t");
        for c in ['\u{202e}', '\u{2066}', '\u{200b}', '\u{feff}', '\u{202d}'] {
            assert!(!text.contains(c), "{c:?} raw in {text:?}");
        }
        assert!(text.contains("\\u202E"), "{text}");
        rt(&imp);
        // skipped-line snippets too
        let imp = t("f() \u{202e}x\n");
        let text = render(&imp, "t");
        assert!(!text.contains('\u{202e}'), "{text:?}");
    }

    #[test]
    fn line_separators_and_tag_characters_are_escaped_everywhere() {
        // U+2028 LINE SEPARATOR, U+2029 PARAGRAPH SEPARATOR
        let imp = t("export T='a\u{2028}b\u{2029}c'\n");
        let text = render(&imp, "t");
        assert!(
            !text.contains('\u{2028}') && !text.contains('\u{2029}'),
            "{text:?}"
        );
        assert!(
            text.contains("\\u2028") && text.contains("\\u2029"),
            "{text}"
        );
        rt(&imp);
        // tag characters U+E0020..U+E007F (in a TOML value)
        let imp = t("export T='a\u{e0041}b\u{e007f}c'\n");
        let text = render(&imp, "t");
        assert!(
            !text.contains('\u{e0041}') && !text.contains('\u{e007f}'),
            "{text:?}"
        );
        assert!(text.contains("\\U000E0041"), "{text}");
        rt(&imp);
        // `doctor::esc` covers them in the preview header and in skipped-line snippets
        for c in ['\u{2028}', '\u{2029}', '\u{e0041}', '\u{200b}', '\u{feff}'] {
            let e = crate::doctor::esc(&format!("x{c}y"));
            assert!(!e.contains(c), "{c:?}: {e:?}");
            assert!(e.contains("\\u{"), "{c:?}: {e:?}");
        }
        // skipped-line snippet
        let imp = t("f() \u{2028}x\u{e0041}\n");
        let text = render(&imp, "t");
        assert!(
            !text.contains('\u{2028}') && !text.contains('\u{e0041}'),
            "{text:?}"
        );
        assert!(text.contains("| f() \\u{2028}x\\u{e0041}"), "{text}");
        // source name in the preview header
        let text = render(&t("alias a=b\n"), "a\u{2029}b\u{e0041}");
        assert!(
            !text.contains('\u{2029}') && !text.contains('\u{e0041}'),
            "{text:?}"
        );
    }

    #[test]
    fn multi_name_and_precommand_function_headers_take_the_next_command_as_body() {
        // checked against zsh 5.9.2: only `ok` is defined at top level
        for src in [
            "f g()\nalias zz=b\nalias ok=ls\n",
            "f g ()\nalias zz=b\nalias ok=ls\n",
            "f g ();\nalias zz=b\nalias ok=ls\n",
            "f g h ()\nalias zz=b\nalias ok=ls\n",
            "'f' g()\nalias zz=b\nalias ok=ls\n",
            "noglob f()\nalias zz=b\nalias ok=ls\n",
            "nocorrect f()\nalias zz=b\nalias ok=ls\n",
            "noglob f g()\nalias zz=b\nalias ok=ls\n",
            "command f()\nalias zz=b\nalias ok=ls\n",
            "exec f()\nalias zz=b\nalias ok=ls\n",
            // a `;` after `()` is a term
            "f g();\nalias zz=b\nalias ok=ls\n",
            "f g () ;\n;\nalias zz=b\nalias ok=ls\n",
        ] {
            let imp = t(src);
            assert_eq!(
                imp.aliases.keys().collect::<Vec<_>>(),
                ["ok"],
                "{src:?}: {imp:?}"
            );
        }
        // the body on the same line: the next line is top level
        for src in [
            "f g() alias zz=b\nalias ok=ls\n",
            "f g () ; alias zz=b\nalias ok=ls\n",
            "noglob f() alias zz=b\nalias ok=ls\n",
        ] {
            let imp = t(src);
            assert_eq!(
                imp.aliases.keys().collect::<Vec<_>>(),
                ["ok"],
                "{src:?}: {imp:?}"
            );
        }
    }

    #[test]
    fn a_redirection_between_the_names_and_the_parens_keeps_the_body_pending() {
        // zsh 5.9.2 (bwrap): `functions` shows these define functions whose
        // body is the next line; only `ok` is an alias at top level
        for h in [
            "f >x g()",
            "f 2>/dev/null g()",
            "f <x g()",
            "f >>x g()",
            "f >| x g()",
            "f <<<x g()",
            "f {v}>x g()",
            "f <>x g()",
            "f >x g h()",
            "f >x ()",
            "f g >x ()",
            "f >x g ();",
        ] {
            let src = format!("{h}\nalias zz=b\nalias ok=ls\n");
            let imp = t(&src);
            assert_eq!(
                imp.aliases.keys().collect::<Vec<_>>(),
                ["ok"],
                "{src:?}: {imp:?}"
            );
            assert!(imp.stopped_at.is_none(), "{src:?}: {imp:?}");
        }
        // a plain command with a redirection is not a header
        let imp = t("f >x\nalias ok=ls\n");
        assert_eq!(imp.aliases.keys().collect::<Vec<_>>(), ["ok"]);
        // `function` with a redirection: the next line is skipped (fail closed;
        // zsh runs it at top level)
        for h in ["function f >x", "function f 2>/dev/null g"] {
            let imp = t(&format!("{h}\nalias zz=b\nalias ok=ls\n"));
            assert!(!imp.aliases.contains_key("zz"), "{h}: {imp:?}");
        }
    }

    #[test]
    fn a_brace_or_block_word_before_a_header_neither_hangs_nor_leaks() {
        // each of these used to loop forever (round 3); the call returning is
        // the test. In zsh the first two are parse errors; the rest run `ok`.
        for src in [
            "{ f()\n}\nalias ok=ls\n",
            "{ f()\nalias zz=b\n}\nalias ok=ls\n",
            "{ f() { :; }\n}\nalias ok=ls\n",
            "{ f g()\n}\nalias ok=ls\n",
            "{ f g() { :; }\n}\nalias ok=ls\n",
            "{\nf()\n}\nalias ok=ls\n",
            "( f()\n)\nalias ok=ls\n",
            "if true; then f()\nfi\nalias ok=ls\n",
            "} f()\nalias ok=ls\n",
            "{ function f\n}\nalias ok=ls\n",
            "{ f >x g()\n}\nalias ok=ls\n",
            "{ { f()\n} }\nalias ok=ls\n",
        ] {
            let imp = t(src);
            assert!(!imp.aliases.contains_key("zz"), "{src:?}: {imp:?}");
        }
        // a header inside a block that is closed properly: the line after the
        // block is top level again
        let imp = t("{ f() { :; }\n}\nalias ok=ls\n");
        assert_eq!(imp.aliases.keys().collect::<Vec<_>>(), ["ok"], "{imp:?}");
        let imp = t("{ f()\nalias zz=b\n}\nalias ok=ls\n");
        assert!(!imp.aliases.contains_key("zz"), "{imp:?}");
    }

    /// A logical line ending in `&&` or `||` continues on the next line: the
    /// continuation is conditional (top level) or part of a `function` body.
    /// Expected alias sets are those of zsh 5.9.2 (checked in bwrap).
    #[test]
    fn a_line_ending_in_and_or_continues_on_the_next_line() {
        let names = |src: &str| {
            let imp = t(src);
            let mut v: Vec<String> = imp.aliases.keys().cloned().collect();
            v.sort();
            v
        };
        // zsh does not define ok
        for src in [
            "false &&\nalias ok=ls\n",
            "[[ -f /nonexistent ]] &&\n  alias ok=ls\n",
            "true ||\nalias ok=ls\n",
            "function f\nalias zz=b &&\nalias ok=ls\n",
            "function f\nalias zz=b ||\nalias ok=ls\n",
            "false &&\n\nalias ok=ls\n",
            "false &&\n# c\nalias ok=ls\n",
            "false && ;\nalias ok=ls\n",
            "false &&\n;\nalias ok=ls\n",
            "false &&\nalias zz=b &&\nalias ok=ls\n",
            "function f\nalias zz=b &&\nalias yy=c &&\nalias ok=ls\n",
            "function f\nf()\nalias zz=b &&\nalias ok=ls\n",
            "f()\nfunction g\nalias zz=b &&\nalias ok=ls\n",
            "repeat 2\nfalse &&\nalias ok=ls\n",
            "function f; alias zz=b &&\nalias ok=ls\n",
        ] {
            assert!(!names(src).iter().any(|n| n == "ok"), "{src:?}");
        }
        // Maintainer decision (round 6): fail closed in every context. The
        // `name()` body cases below over-skip `ok` (zsh 5.9.2 defines it for
        // the `&&` ones because the definition succeeded); that is accepted.
        // A trailing `|`/`|&` continues too; a trailing `&` does not.
        for src in [
            "f()\nalias zz=b &&\nalias ok=ls\n",
            "f(); alias zz=b &&\nalias ok=ls\n",
            "f()\nalias zz=b ||\nalias ok=ls\n",
            "false |\nalias ok=ls\n",
            "false |&\nalias ok=ls\n",
            // B1
            "f() ;\ntrue ||\nalias ok=ls\n",
            "f() { :; } ||\nalias ok=ls\n",
            "f g()\nalias zz=b ||\nalias ok=ls\n",
            "noglob f()\nalias zz=b ||\nalias ok=ls\n",
            "f() alias zz=b ||\nalias ok=ls\n",
            "{ f() { :; } } ||\nalias ok=ls\n",
            // B2
            "false && f() { :; } &&\nalias ok=ls\n",
            "echo hi && f() { :; } ||\nalias ok=ls\n",
            "false &&\nf()\nalias zz=b &&\nalias ok=ls\n",
            // B3
            "false &&\nalias zz=b |\nalias ok=ls\n",
            "true ||\nalias zz=b |&\nalias ok=ls\n",
            "false &&\ncat |\ncat |\nalias ok=ls\n",
            "alias a1=b ||\nalias a2=c |\nalias ok=ls\n",
            // B4
            "f()\nrepeat 2\nalias zz=b &&\nalias ok=ls\n",
        ] {
            assert!(!names(src).iter().any(|n| n == "ok"), "{src:?}");
        }
        // a trailing `&` does not continue; a `;` after the continuation ends the list
        for src in [
            "false &\nalias ok=ls\n",
            "false &&\nalias zz=b ;\nalias ok=ls\n",
        ] {
            assert!(names(src).iter().any(|n| n == "ok"), "{src:?}");
        }
    }

    /// Validator test gaps (round 5), both fail closed: a header inside a
    /// block that closes before a later top-level line, and a redirection
    /// without a target before `()`.
    #[test]
    fn a_header_inside_a_closed_block_and_a_redirection_without_target() {
        // `if true; then f()` / `fi` was here until round 7: it is a zsh parse
        // error (the `name()` body is missing), so it now stops; see
        // `a_block_that_ends_before_a_required_command_stops_the_translation`.
        let src = "{ f()\nalias zz=b\n}\nalias ok=ls\n";
        let imp = t(src);
        assert_eq!(
            imp.aliases.keys().collect::<Vec<_>>(),
            ["ok"],
            "{src:?}: {imp:?}"
        );
        // `f > ()` is a zsh parse error; translation stops, nothing is imported
        let imp = t("f > ()\nalias zz=b\nalias ok=ls\n");
        assert!(imp.aliases.is_empty(), "{imp:?}");
    }

    /// Round 7: a `\`-newline after a trailing operator, followed by a blank
    /// or comment line, keeps the continuation (compared with zsh 5.9.2, which
    /// does not define ok for the `&&` cases; the `||`/`|` cases are skipped
    /// fail closed).
    #[test]
    fn a_backslash_newline_before_a_blank_or_comment_line_keeps_the_continuation() {
        for src in [
            "false && \\\n\nalias ok=ls\n",
            "false && \\\n# c\nalias ok=ls\n",
            "false && \\\n\n# c\n\nalias ok=ls\n",
            "false && \\\n\\\n\nalias ok=ls\n",
            "false && \\\n   \nalias ok=ls\n",
            "false || \\\n\nalias ok=ls\n",
            "false | \\\n\nalias ok=ls\n",
            "false |& \\\n\nalias ok=ls\n",
            "false | \\\n# c\nalias ok=ls\n",
            "function f\nalias zz=b && \\\n\nalias ok=ls\n",
            "false && \\\n\nalias ok=ls &&\nalias ok2=ls\n",
        ] {
            let imp = t(src);
            assert!(!imp.aliases.contains_key("ok"), "{src:?}: {imp:?}");
            assert!(!imp.aliases.contains_key("ok2"), "{src:?}: {imp:?}");
        }
        // `#` joined to a word by `\`-newline is not a comment
        let imp = t("echo a\\\n# not a comment\nalias ok=ls\n");
        assert!(imp.aliases.contains_key("ok"), "{imp:?}");
    }

    /// Round 7 (refuter, pre-existing): a logical line of only `&` or `&|` is a
    /// zsh parse error; translation stops like for the other stray tokens.
    #[test]
    fn a_line_of_only_ampersand_stops_the_translation() {
        for src in [
            "alias a1=b\n&\nalias ok=ls\n",
            "alias a1=b\n&|\nalias ok=ls\n",
            "&\nalias ok=ls\n",
            "alias a1=b\n&;\nalias ok=ls\n",
        ] {
            let imp = t(src);
            assert!(!imp.aliases.contains_key("ok"), "{src:?}: {imp:?}");
            assert!(imp.stopped_at.is_some(), "{src:?}: {imp:?}");
        }
        // `&` after a command is a background command, not a stray token
        let imp = t("alias a1=b &\nalias ok=ls\n");
        assert!(imp.aliases.contains_key("ok"), "{imp:?}");
    }

    /// Round 7 (maintainer probe): a block that ends while zsh still requires a
    /// command (the body of `name()`, or the right side of `|`) is a parse
    /// error; translation stops.
    #[test]
    fn a_block_that_ends_before_a_required_command_stops_the_translation() {
        for src in [
            "{\nalias zz=b |\n}\nalias ok=ls\n",
            "if true; then f()\nfi\nalias ok=ls\n",
            "{ f()\n}\nalias ok=ls\n",
            "{ f() }\nalias ok=ls\n",
            "if true; then f(); fi\nalias ok=ls\n",
            "(\nalias zz=b |\n)\nalias ok=ls\n",
            "while false; do f()\ndone\nalias ok=ls\n",
            "case x in a) f()\n;;\nesac\nalias ok=ls\n",
        ] {
            let imp = t(src);
            assert!(!imp.aliases.contains_key("ok"), "{src:?}: {imp:?}");
            assert!(imp.stopped_at.is_some(), "{src:?}: {imp:?}");
        }
        // valid in zsh: ok is imported
        for src in [
            "if true; then function f\nfi\nalias ok=ls\n",
            "{ f() >x\n}\nalias ok=ls\n",
            "{ f()\nalias zz=b\n}\nalias ok=ls\n",
            "{ alias zz=b &&\n}\nalias ok=ls\n",
        ] {
            let imp = t(src);
            assert!(imp.aliases.contains_key("ok"), "{src:?}: {imp:?}");
        }
    }

    /// The header recognizer on its own: it only accepts words and
    /// redirections before `()` and always moves forward.
    #[test]
    fn header_end_accepts_only_words_and_redirections_and_moves_forward() {
        let lx = |s: &str| lex(s).ok().unwrap();
        let end = |s: &str, kw: bool| {
            let toks = lx(s);
            header_end(&toks, if kw { 1 } else { 0 }, kw).map(|e| (e, toks.len()))
        };
        // found: the index is past the `()` and past the start
        assert_eq!(end("f()", false), Some((3, 3)));
        assert_eq!(end("f g h ()", false), Some((5, 5)));
        assert_eq!(end("f >x g()", false), Some((6, 6)));
        assert_eq!(end("f 2>/dev/null g()", false), Some((7, 7)));
        assert_eq!(end("f() alias a=b", false), Some((3, 5)));
        // `( )` with a space is a syntax error in zsh; here it is a header
        // (the lexer does not tell them apart): fail closed
        assert_eq!(end("f ( )", false), Some((3, 3)));
        // not a header
        for s in [
            "f",
            "f g",
            "f >x",
            "f > ",
            "f;g()",
            "f && g()",
            "f | g()",
            "f (g)",
            "f <(x) g()",
            "f a=(1) g()",
            "f\ng()",
        ] {
            assert_eq!(end(s, false), None, "{s}");
        }
        // `function`: names and redirections up to a term or `{`
        assert_eq!(end("function f", true), Some((2, 2)));
        assert_eq!(end("function f g", true), Some((3, 3)));
        assert_eq!(end("function f >x", true), Some((4, 4)));
        assert_eq!(end("function -T f", true), Some((3, 3)));
        assert_eq!(end("function f { :; }", true), Some((2, 6)));
        assert_eq!(end("function f; g", true), Some((2, 4)));
        assert_eq!(end("function", true), Some((1, 1)));
        // every prefix of an adversarial token stream terminates and, if it
        // finds a header, ends past `from`
        let nasty = "f >x <<<y {v}>z g ( ) h () && ; ( ( ) ) <(a) >(b) function {";
        let toks = lx(nasty);
        for from in 0..=toks.len() {
            for kw in [false, true] {
                if let Some(e) = header_end(&toks, from, kw) {
                    assert!(e >= from && e <= toks.len(), "{from} {kw} -> {e}");
                    if !kw {
                        assert!(e > from, "{from} -> {e}");
                    }
                }
            }
        }
    }

    #[test]
    fn stray_block_words_stop_the_translation_like_fi() {
        for (src, at) in [
            ("alias a=b\nthen\nalias c=d\n", 2),
            ("alias a=b\nelse\nalias c=d\n", 2),
            ("alias a=b\nelif x; then y\nalias c=d\n", 2),
            ("alias a=b\ndo\nalias c=d\n", 2),
            ("alias a=b\nend\nalias c=d\n", 2),
            ("alias a=b\n;;\nalias c=d\n", 2),
            ("alias a=b\n)\nalias c=d\n", 2),
            ("alias a=b\nfi\nalias c=d\n", 2),
            ("alias a=b\nesac\nalias c=d\n", 2),
            ("alias a=b\ndone\nalias c=d\n", 2),
            ("alias a=b\nif x; then y; fi; then\nalias c=d\n", 2),
            ("alias a=b\nfor i in 1; do y; done; do\nalias c=d\n", 2),
            ("alias a=b\nif x; then y;; fi\nalias c=d\n", 2),
        ] {
            let imp = t(src);
            assert_eq!(imp.stopped_at, Some(at), "{src:?}: {imp:?}");
            assert!(imp.aliases.contains_key("a"), "{src:?}");
            assert!(!imp.aliases.contains_key("c"), "{src:?}");
        }
    }

    #[test]
    fn valid_constructs_with_those_words_do_not_stop() {
        let src = "for ((i=0;i<3;i++)) do echo $i; done\n\
                   if (( x > 1 )); then :; fi\n\
                   [[ ( -n a ) && ( -n b ) ]] && echo hi\n\
                   case x in\n then) y;;\n else) z;;\n esac\n\
                   case $x in (a|b) y;; (*) z;; esac\n\
                   foreach x (a b)\n echo $x\nend\n\
                   while x\ndo\n y\ndone\n\
                   if x\nthen\n y\nelif z\nthen\n w\nelse\n v\nfi\n\
                   select x in a b; do y; done\n\
                   repeat 3 do y; done\n\
                   alias ok=ls\n";
        let imp = t(src);
        assert!(imp.stopped_at.is_none(), "{imp:?}");
        assert_eq!(imp.aliases.keys().collect::<Vec<_>>(), ["ok"], "{imp:?}");
    }

    // ── round 1 (PR #50): refuter B2, validator F2 ──

    #[test]
    fn a_later_skipped_line_that_may_set_a_variable_drops_it() {
        for later in [
            "A+=x",
            "A+=' x'",
            "A[1]=x",
            "A[1]+=x",
            "\"A\"=2",
            "'A'+=2",
            "export \"A\"=2",
            "export 'A'=$(x)",
            "export A+=x",
            "export A[1]=x",
            "typeset A=$(x)",
            "typeset -x A",
            "declare A=2",
            "local A=2",
            "readonly A=2",
            "integer A=2",
            "float A=2",
            "(( A = 2 ))",
            "((A=2))",
            "(( A += 1 ))",
            "(( A++ ))",
            "let A=2",
            "let 'A = A + 1'",
            "let B=1 A=2",
            "read A",
            "read -r B A",
            "vared A",
            "getopts ab A",
            "printf -v A x",
            "mapfile A",
            "unset A",
            "unset B A",
            "unset 'A[1]'",
            "unset -m 'A'",
            "unset -m 'A*'",
            "unset -m '?'",
            "unset -m '*'",
            "unset -m '[A]'",
            "unset $x",
            "unset -m $x",
            "for A in 1 2; do :; done",
            "select A in 1 2; do :; done",
            "foreach A (1 2)\n:\nend",
            ": ${A:=x}",
            "echo ${A:=x}",
            "echo ${A=x}",
            "echo ${A::=x}",
            "echo ${B:-${A:=x}}",
            "echo $((A=2))",
            "echo $((A+=2))",
            "echo $((A++))",
            "echo $[A=2]",
            "A=2 cmd",
            "A=2 B=3 cmd",
            "A=$(x)",
            "cmd >f; A=2 >g",
            "A=2 && B=1",
            "A=2 | cat",
            "A=2 &",
            "f() { A=2; }",
            "if x; then A=2; fi",
            "eval $x; A=2 &",
        ] {
            let imp = t(&format!("export A=1\nexport KEEP=1\n{later}\n"));
            assert!(!imp.env.contains_key("A"), "{later:?}: {imp:?}");
            let broad = later.contains(['*', '?', '[', '$']) && later.contains("unset");
            assert!(broad || imp.env.contains_key("KEEP"), "{later:?}: {imp:?}");
            // the dropped value is reported, with the name
            assert!(
                imp.skipped.iter().any(|s| s.0 == 1
                    && s.1.contains("export A")
                    && s.2.contains("changes it")
                    && s.2.contains("dropped")),
                "{later:?}: {:?}",
                imp.skipped
            );
        }
    }

    #[test]
    fn unrelated_skipped_lines_keep_the_value() {
        for later in [
            "echo $A",
            "echo A=1",
            "B=2 cmd",
            "A2=2",
            "export B=$(x)",
            "unset B",
            "unset -m 'B*'",
            "read B",
            "(( B = 2 ))",
            "(( B = A ))",
            "let B=2",
            "alias A=x",
            "unalias A",
            "setopt A",
            "echo ${B:=x}",
            "printf -v B x",
            "for B in 1; do :; done",
        ] {
            let imp = t(&format!("export A=1\n{later}\n"));
            let expect_kept = !matches!(later, "(( B = A ))");
            assert_eq!(imp.env.contains_key("A"), expect_kept, "{later:?}: {imp:?}");
        }
    }

    #[test]
    fn tied_array_and_variable_drop_each_other() {
        let imp = t("export PATH=/a:$PATH\npath=(/b)\n");
        assert!(imp.prepend.is_empty(), "{imp:?}");
        let imp = t("export PATH=/a:$PATH\npath+=/b\nalias ok=ls\n");
        assert!(imp.prepend.is_empty(), "{imp:?}");
        let imp = t("path=(/a $path)\nPATH+=:/b\n");
        assert!(imp.prepend.is_empty(), "{imp:?}");
        let imp = t("export MANPATH=/m\nmanpath=(/x)\n");
        assert!(imp.env.is_empty(), "{imp:?}");
        let imp = t("export MANPATH=/m\nunset manpath\n");
        assert!(imp.env.is_empty(), "{imp:?}");
        let imp = t("export PATH=/a:$PATH\nunset PATH\n");
        assert!(imp.prepend.is_empty());
        let imp = t("export PATH=/a:$PATH\nunset -m 'P*'\n");
        assert!(imp.prepend.is_empty());
        let imp = t("export PATH=/a:$PATH\nunset -m 'Q*'\n");
        assert_eq!(imp.prepend, vec!["/a"]);
        let imp = t("export PATH=/a:$PATH\nread PATH\n");
        assert!(imp.prepend.is_empty());
        let imp = t("export PATH=/a:$PATH\nunset $x\n");
        assert!(imp.prepend.is_empty());
    }

    #[test]
    fn aliases_dropped_by_later_skipped_lines() {
        for later in [
            "unalias -a",
            "unalias -m 'g*'",
            "unalias -m '*'",
            "unalias -m g?",
            "unalias -ma",
            "unalias \"gs\"",
            "unalias 'gs'",
            "unalias gs 2>/dev/null",
            "unalias $x",
            "unalias \"$x\"",
            "unalias g*",
            "unhash -a",
            "unhash -m 'g*'",
            "unhash -a gs",
            "unhash gs",
            "disable -a gs",
            "disable -a",
            "disable gs",
            "alias gs=$(x)",
            "alias gs='a;b'",
            "alias -g gs=x",
            "alias -s gs=x",
            "alias \"gs\"=x",
            "alias gs=x 2>/dev/null",
            "alias gs='x' && foo",
            "alias $x=y",
            "alias \"$x\"=y",
            "alias -m 'g*'",
        ] {
            let imp = t(&format!("alias gs='git status'\nalias keep=ls\n{later}\n"));
            assert!(!imp.aliases.contains_key("gs"), "{later:?}: {imp:?}");
            assert!(
                imp.skipped
                    .iter()
                    .any(|s| s.0 == 1 && s.1.contains("alias gs") && s.2.contains("changes it")),
                "{later:?}: {:?}",
                imp.skipped
            );
        }
        // a plain `unalias` is translated: the alias is simply gone
        assert!(t("alias gs=x\nunalias gs x\n").aliases.is_empty());
        // patterns that do not match keep it; bulk forms drop all that match
        for later in [
            "unalias -m 'z*'",
            "unalias zz",
            "unhash zz",
            "alias -g zz=x",
            "alias zz=$x",
        ] {
            let imp = t(&format!("alias gs=x\n{later}\n"));
            assert!(imp.aliases.contains_key("gs"), "{later:?}: {imp:?}");
        }
        let imp = t("alias a1=x\nalias a2=x\nalias b1=x\nunalias -m 'a*'\n");
        assert_eq!(imp.aliases.keys().collect::<Vec<_>>(), ["b1"]);
        let imp = t("alias a1=x\nalias b1=x\nunalias -a\nalias c=d\n");
        assert_eq!(imp.aliases.keys().collect::<Vec<_>>(), ["c"]);
        let reasons: Vec<_> = imp
            .skipped
            .iter()
            .filter(|s| s.2.contains("dropped"))
            .collect();
        assert_eq!(reasons.len(), 2, "{reasons:?}");
    }

    #[test]
    fn options_and_the_keymap_are_dropped_by_later_skipped_lines() {
        for (first, later, key) in [
            ("setopt autocd", "unsetopt autocd 2>/dev/null", "auto_cd"),
            ("setopt autocd", "setopt noautocd 2>/dev/null", "auto_cd"),
            ("setopt autocd", "set +o autocd", "auto_cd"),
            ("setopt autocd", "set -o noautocd", "auto_cd"),
            ("setopt autocd", "setopt -o autocd", "auto_cd"),
            ("setopt autocd", "unsetopt -o auto_cd", "auto_cd"),
            ("setopt autocd", "setopt $x", "auto_cd"),
            ("setopt autocd", "setopt \"$x\" 2>/dev/null", "auto_cd"),
            (
                "setopt autocd",
                "setopt AUTO_CD extendedglob >/dev/null",
                "auto_cd",
            ),
            ("setopt autocd", "setopt auto_cd && foo", "auto_cd"),
            ("setopt autocd", "emulate -L sh", "auto_cd"),
            ("setopt autocd", "set -f", "auto_cd"),
            ("setopt glob", "setopt noglob 2>/dev/null", "glob"),
            ("setopt glob", "set -f", "glob"),
            (
                "unsetopt histignoredups",
                "setopt histignoredups 2>/dev/null",
                "ignore_dups",
            ),
            (
                "unsetopt histignoredups",
                "setopt HIST_IGNORE_DUPS || true",
                "ignore_dups",
            ),
            ("bindkey -v", "bindkey -e 2>/dev/null", "vi_mode"),
            ("bindkey -e", "bindkey -v >/dev/null", "vi_mode"),
            ("bindkey -v", "set -o emacs", "vi_mode"),
            ("bindkey -e", "set -o vi", "vi_mode"),
            ("bindkey -v", "setopt emacs", "vi_mode"),
            ("bindkey -e", "setopt vi", "vi_mode"),
            ("bindkey -e", "unsetopt vi", "vi_mode"),
            ("bindkey -v", "bindkey -A emacs main", "vi_mode"),
            ("bindkey -v", "bindkey -N main emacs", "vi_mode"),
            ("bindkey -v", "bindkey $x", "vi_mode"),
            ("bindkey -v", "bindkey -e && foo", "vi_mode"),
        ] {
            let imp = t(&format!("{first}\n{later}\n"));
            let v = (imp.auto_cd, imp.glob, imp.ignore_dups, imp.vi_mode);
            assert_eq!(
                v,
                (None, None, None, None),
                "{first:?} / {later:?}: {imp:?}"
            );
            assert!(
                imp.skipped.iter().any(|s| s.0 == 1
                    && s.1.contains("option")
                    && s.2.contains(key)
                    && s.2.contains("changes it")),
                "{first:?} / {later:?}: {:?}",
                imp.skipped
            );
        }
        // lines that cannot affect the value keep it
        for (first, later) in [
            (
                "bindkey -v",
                "bindkey '^R' history-incremental-search-backward",
            ),
            ("bindkey -v", "bindkey -M viins '^A' beginning-of-line"),
            ("bindkey -v", "bindkey '^R' x 2>/dev/null"),
            ("bindkey -v", "bindkey -r '^R' 2>/dev/null"),
            ("setopt autocd", "setopt extendedglob 2>/dev/null"),
            ("setopt autocd", "setopt noglob 2>/dev/null"),
            ("setopt autocd", "set -- a b"),
            ("setopt autocd", "set"),
        ] {
            let imp = t(&format!("{first}\n{later}\n"));
            assert!(
                imp.auto_cd.is_some() || imp.vi_mode.is_some(),
                "{first:?} / {later:?}: {imp:?}"
            );
        }
        // a later translated value simply wins
        let imp = t("bindkey -v\nbindkey -e\n");
        assert_eq!(imp.vi_mode, Some(false));
    }

    #[test]
    fn lines_that_cannot_be_read_still_drop_what_they_visibly_set() {
        // after a stop, an unreadable (unclosed) line still names A
        let imp = t("export A=1\nexport B=1\nfi\nA='open\nB+=x\nalias a=b\n");
        assert!(imp.stopped_at.is_some());
        assert!(
            !imp.env.contains_key("A") && !imp.env.contains_key("B"),
            "{imp:?}"
        );
        // a run-away open quote that hits the cap drops what it sets
        let mut s = String::from("export A=1\nexport K=1\nA='x\n");
        for _ in 0..300 {
            s.push_str("B=1\n");
        }
        let imp = t(&s);
        assert!(!imp.env.contains_key("A"), "{imp:?}");
        assert_eq!(imp.env["K"], "1");
    }

    #[test]
    fn dropping_is_linear_in_the_number_of_lines() {
        let started = std::time::Instant::now();
        let mut s: String = (0..20_000)
            .map(|i| format!("alias a{i}=b\nexport E{i}=1\n"))
            .collect();
        s.push_str("unalias -a\nunset -m '*'\n");
        for _ in 0..20_000 {
            s.push_str("unalias -a\nunset -m '*'\n");
        }
        let imp = t(&s);
        assert!(imp.aliases.is_empty() && imp.env.is_empty());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
    }

    // ── round 1 (PR #50): the cheap non-blockers ──

    #[test]
    fn a_quoted_prefix_does_not_hide_a_tilde() {
        for src in [
            "PATH=''~/x:$PATH",
            "PATH=\"\"~/x:$PATH",
            "PATH='~/x':$PATH",
            "PATH=\"~/x\":$PATH",
            "export PATH=''~/x:$PATH",
            "path=(''~/x $path)",
        ] {
            let imp = t(src);
            assert!(imp.prepend.is_empty(), "{src}: {imp:?}");
            assert!(
                skipped_line(&imp, 1).unwrap().contains("`~`"),
                "{src}: {imp:?}"
            );
        }
        for src in ["export A=''~/x", "export A='~/x'", "export A=\"\"~"] {
            let imp = t(src);
            assert!(imp.env.is_empty(), "{src}: {imp:?}");
            assert!(
                skipped_line(&imp, 1).unwrap().contains("`~`"),
                "{src}: {imp:?}"
            );
        }
        // an unquoted leading `~` is still fine
        assert_eq!(t("PATH=~/x:$PATH").prepend, vec!["~/x"]);
        assert_eq!(t("export A=~/x").env["A"], "~/x");
    }

    #[test]
    fn relative_path_entries_are_skipped() {
        for src in [
            "PATH=.:$PATH",
            "PATH=./bin:$PATH",
            "PATH=bin:$PATH",
            "PATH=..:$PATH",
            "PATH=../x:$PATH",
            "PATH=/a:bin:$PATH",
            "path=(. $path)",
            "export PATH=\"bin:$PATH\"",
        ] {
            let imp = t(src);
            assert!(imp.prepend.is_empty(), "{src}: {imp:?}");
            assert!(
                skipped_line(&imp, 1)
                    .unwrap()
                    .contains("relative PATH entry"),
                "{src}"
            );
        }
        assert_eq!(t("PATH=~:/a:$PATH").prepend, vec!["~", "/a"]);
        assert_eq!(t("PATH=$HOME:$PATH").prepend, vec!["~"]);
    }

    #[test]
    fn lowercase_tied_names_are_not_exported() {
        for name in [
            "path",
            "manpath",
            "cdpath",
            "fpath",
            "mailpath",
            "module_path",
        ] {
            let imp = t(&format!("export {name}=/x\n"));
            assert!(imp.env.is_empty(), "{name}: {imp:?}");
            assert!(skipped_line(&imp, 1).unwrap().contains("tied"), "{name}");
        }
        // and they drop the variable they are tied to
        let imp = t("export MANPATH=/m\nexport manpath=/x\n");
        assert!(imp.env.is_empty(), "{imp:?}");
        assert_eq!(t("export Path=/x\n").env["Path"], "/x");
    }

    #[test]
    fn alias_bodies_with_an_assignment_or_a_percent_are_skipped() {
        for (src, why) in [
            ("alias a='FOO=bar cmd'", "assignment"),
            ("alias a='X=1'", "assignment"),
            ("alias a='_x1=y z'", "assignment"),
            ("alias a='date +%Y'", "`%`"),
            ("alias a='fg %1'", "`%`"),
            ("alias a=%1", "`%`"),
        ] {
            let imp = t(src);
            assert!(imp.aliases.is_empty(), "{src}: {imp:?}");
            assert!(skipped_line(&imp, 1).unwrap().contains(why), "{src}");
        }
        // an `=` after the first word is fine
        assert_eq!(
            t("alias a='ls --color=auto'").aliases["a"],
            "ls --color=auto"
        );
        assert_eq!(t("alias a='cmd A=1'").aliases["a"], "cmd A=1");
        assert_eq!(t("alias a='=x'\n").aliases.len(), 0);
    }

    #[test]
    fn every_skipped_entry_shows_a_short_escaped_snippet() {
        let imp = translate(
            b"alias bad='rm -rf $(pwd)'\nexport T=\x1b[31m$(x)\nalias long='aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa $x'\n",
        );
        let text = render(&imp, "t");
        assert!(text.contains("#   line 1: "), "{text}");
        assert!(text.contains("| alias bad='rm -rf $(pwd)'"), "{text}");
        assert!(!text.contains('\x1b'), "{text:?}");
        assert!(
            text.contains("| export T=\\x1b") || text.contains("| export T=\\u{1b}"),
            "{text}"
        );
        // cut at 60 characters
        assert!(text.contains("aaaaaaaaaaa..."), "{text}");
        assert!(!text.contains("aaaa $x"), "{text}");
        // every skipped line of the file ends in the comment block, one line each
        let block = text.split("# Skipped").nth(1).unwrap();
        assert_eq!(
            block.lines().filter(|l| l.starts_with("#   line ")).count(),
            3
        );
    }

    #[test]
    fn counts_are_worded_right() {
        let one = render(&t("alias a=$x\n"), "t");
        assert!(one.contains("# Skipped (1 entry, not imported)"), "{one}");
        let two = render(&t("alias a=$x\nalias b=$x\n"), "t");
        assert!(two.contains("# Skipped (2 entries, not imported)"), "{two}");
        assert_eq!(plural(1, "item", "items"), "1 item");
        assert_eq!(plural(0, "item", "items"), "0 items");
        assert_eq!(plural(2, "entry", "entries"), "2 entries");
        // the command's summary counts what is in the output, not what was
        // translated and dropped later
        let home = tmp("count");
        std::fs::write(
            home.join(".zshrc"),
            "alias a=b\nalias a=$x\nexport B=1\nalias c=d\n",
        )
        .unwrap();
        let (rc, out, _) = run(
            &home,
            Opts {
                from: None,
                write: false,
                zsh: None,
                // these tests exercise the built-in checks only
                no_zsh_check: true,
            },
            None,
        );
        assert_eq!(rc, 0);
        assert!(
            out.contains("2 items imported, 2 entries skipped."),
            "{out}"
        );
        std::fs::write(home.join(".zshrc"), "alias a=b\n").unwrap();
        let (_, out, _) = run(
            &home,
            Opts {
                from: None,
                write: false,
                zsh: None,
                // these tests exercise the built-in checks only
                no_zsh_check: true,
            },
            None,
        );
        assert!(out.contains("1 item imported, 0 entries skipped."), "{out}");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_bad_exported_name_gets_its_own_reason() {
        for (src, why) in [
            ("export 1BAD=x", "not a valid variable name"),
            ("export A-B=x", "not a valid variable name"),
            ("export A.B=x", "not a valid variable name"),
            ("export 9=1", "not a valid variable name"),
            ("export A+=x", "append"),
            ("export A[1]=x", "element assignment"),
            ("export A", "without a value"),
            ("export \"A\"", "without a value"),
        ] {
            let imp = t(src);
            assert!(imp.env.is_empty(), "{src}");
            let w = skipped_line(&imp, 1).unwrap();
            assert!(w.contains(why), "{src}: {w}");
        }
    }

    #[test]
    fn an_oh_my_zsh_style_file_gets_a_hint() {
        for src in [
            "source $ZSH/oh-my-zsh.sh\n",
            "export ZSH=\"$HOME/.oh-my-zsh\"\n",
            "ZSH_THEME=robbyrussell\n",
            "plugins=(git z)\nalias a=b\n",
        ] {
            let imp = t(src);
            assert!(imp.framework, "{src}");
            assert!(render(&imp, "t").contains("oh-my-zsh style setup"), "{src}");
        }
        for src in [
            "alias a=b\n",
            "eval x\n",
            "export Z=1\n",
            // a plain `source` keeps the generic "runs code" warning only
            ". ~/.x\n",
            "source ~/.aliases.zsh\n",
        ] {
            assert!(!t(src).framework, "{src}");
            assert!(!render(&t(src), "t").contains("oh-my-zsh"), "{src}");
        }
        let plain = render(&t("source ~/.aliases.zsh\n"), "t");
        assert!(plain.contains("Lines that run code"), "{plain}");
    }

    /// Standard output that cannot be written means the preview was not seen:
    /// nothing is written and the status is 1.
    #[test]
    fn a_failing_standard_output_is_an_error_and_writes_nothing() {
        struct Broken;
        impl std::io::Write for Broken {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
            }
        }
        let home = tmp("broken");
        std::fs::write(home.join(".zshrc"), "alias a=b\n").unwrap();
        for write in [true, false] {
            let mut err = Vec::new();
            let mut yes = std::io::Cursor::new(b"y\n".to_vec());
            let ans: Option<&mut dyn std::io::BufRead> = if write { None } else { Some(&mut yes) };
            let rc = run_with(
                Some(&home),
                &Opts {
                    from: None,
                    write,
                    zsh: None,
                    no_zsh_check: true,
                },
                ans,
                &mut Broken,
                &mut err,
                "S",
            );
            assert_eq!(rc, 1, "write={write}");
            assert!(String::from_utf8_lossy(&err).contains("standard output"));
            assert!(!home.join(TARGET_NAME).exists(), "write={write}");
        }
        // a preview with nothing to import also reports the failure
        std::fs::write(home.join(".zshrc"), "# nothing\n").unwrap();
        let rc = run_with(
            Some(&home),
            &Opts {
                from: None,
                write: true,
                zsh: None,
                // these tests exercise the built-in checks only
                no_zsh_check: true,
            },
            None,
            &mut Broken,
            &mut Vec::new(),
            "S",
        );
        assert_eq!(rc, 1);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Ctrl-C during the temp-create-to-rename window must not leave a
    /// temporary file or a partial target: the signal is held until the
    /// rename is done.
    #[test]
    fn an_interrupt_in_the_write_window_is_held() {
        use crate::setlogin::interrupt_guard as ig;
        unsafe extern "C" {
            fn raise(sig: i32) -> i32;
        }
        let _turn = ig::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (old2, old3) = (ig::set(2, 0), ig::set(3, 0));
        let d = tmp("sigint");
        let target = d.join(TARGET_NAME);
        std::fs::write(&target, "old\n").unwrap();
        let mut saw = (0usize, 0usize);
        let r = write_target_with(&target, "new\n", "S", &mut || {
            saw = (ig::current(2), ig::current(3));
            assert_ne!(saw.0, 0, "SIGINT is still the default in the window");
            assert_ne!(saw.1, 0, "SIGQUIT is still the default in the window");
            // `raise` delivers to this thread before it returns, so the
            // signal is handled while the guard is still installed.
            // SAFETY: the handler installed by the guard does nothing.
            unsafe { raise(2) };
        });
        let (after2, after3) = (ig::current(2), ig::current(3));
        ig::set(2, old2);
        ig::set(3, old3);
        assert!(r.is_ok(), "{r:?}");
        // the guard is gone afterwards
        assert_eq!((after2, after3), (0, 0));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new\n");
        let names: Vec<String> = std::fs::read_dir(&d)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(names.iter().all(|n| !n.contains(".tmp.")), "{names:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Round 9 (refuter round 8, B1-B4; spec v1.8 allow list). Every input
    /// where `want_ok` is false is a zsh 5.9.2 parse error (or, for `repeat`,
    /// defines `f` with `alias ok=ls` as its body): zsh defines no `ok`.
    #[test]
    fn round9_allow_list_leading_operators_do_repeat_and_operators_after_headers() {
        let leaks: &[&str] = &[
            // B1: a line that starts with a control operator, followed by more text
            "alias a1=b\n& 2>&1\nalias ok=ls\n",
            "& >x\nalias ok=ls\n",
            "& <x\nalias ok=ls\n",
            "& <<EOF\nxx\nEOF\nalias ok=ls\n",
            "& 2>/dev/null\nalias ok=ls\n",
            "| &\nalias ok=ls\n",
            "| &|\nalias ok=ls\n",
            "| >x\nalias ok=ls\n",
            "&& 2>&1\nalias ok=ls\n",
            "|| >x\nalias ok=ls\n",
            "echo a\n| cat\nalias ok=ls\n",
            "|& cat\nalias ok=ls\n",
            "&|\nalias ok=ls\n",
            // a leading `;` followed by a command is valid zsh: over-skip
            "; alias ok=ls\n",
            // B2: `do` ends the condition of `while`/`until`
            "while f()\ndo\n:\ndone\nalias ok=ls\n",
            "while f(); do :; done\nalias ok=ls\n",
            "until f()\ndo :\n:\ndone\nalias ok=ls\n",
            "while\nf()\ndo :\ndone\nalias ok=ls\n",
            "while alias zz=b |\ndo :\ndone\nalias ok=ls\n",
            // B3: `repeat N` before a function definition
            "repeat 2 f()\nalias ok=ls\n",
            "repeat 2\nf()\nalias ok=ls\n",
            "repeat 2 function f\nalias ok=ls\n",
            "repeat 2 f() { :; }\nalias ok=ls\n",
            // B4: `name()` followed by an operator on the same line
            "f() && :\nalias ok=ls\n",
            "f() ||\nalias zz=b\nalias ok=ls\n",
            "f() &&\nalias zz=b\nalias ok=ls\n",
            "f() |\nalias zz=b\nalias ok=ls\n",
            "f() &\nalias zz=b\nalias ok=ls\n",
            "{ f() && :; }\nalias ok=ls\n",
            "if true; then f() && :; fi\nalias ok=ls\n",
            "function f &\nalias zz=b\nalias ok=ls\n",
            // modifiers before a header that are not modelled
            "time f() { :; }\nalias ok=ls\n",
            "! f() { :; }\nalias ok=ls\n",
            "coproc f() { :; }\nalias ok=ls\n",
            // `()` that is not part of a recognized header
            "for x in f(); do :; done\nalias ok=ls\n",
            "select x in f(); do :; done\nalias ok=ls\n",
            "for x in f()\ndo :; done\nalias ok=ls\n",
            // `!` / `coproc` as the body of `name()`
            "f() ! :\nalias ok=ls\n",
            "f() coproc :\nalias ok=ls\n",
            "f() [[ :\nalias ok=ls\n",
            "f()\n[[ :\nalias ok=ls\n",
            "f()\n! :\nalias ok=ls\n",
            "f()\ncoproc :\nalias ok=ls\n",
        ];
        for src in leaks {
            let imp = t(src);
            assert!(!imp.aliases.contains_key("ok"), "{src:?}: {imp:?}");
            assert!(imp.stopped_at.is_some(), "{src:?}: {imp:?}");
        }
        // valid in zsh 5.9.2: ok is imported
        for src in [
            "f() { :; }\nalias ok=ls\n",
            "f() ( : )\nalias ok=ls\n",
            "f()\nalias zz=b\nalias ok=ls\n",
            "f();\nalias zz=b\nalias ok=ls\n",
            "f(); alias zz=b\nalias ok=ls\n",
            "f() alias zz=b\nalias ok=ls\n",
            "function f { :; }\nalias ok=ls\n",
            "function f\nalias zz=b\nalias ok=ls\n",
            "function f() { :; }\nalias ok=ls\n",
            "noglob f() { :; }\nalias ok=ls\n",
            "f g() { :; }\nalias ok=ls\n",
            "function f && :\nalias ok=ls\n",
            "{ f() { :; }; }\nalias ok=ls\n",
            "{ f g() { :; }; }\nalias ok=ls\n",
            "{ f() { g() { :; }; } }\nalias ok=ls\n",
            "if true; then f() { :; }; fi\nalias ok=ls\n",
            "while false; do f() { :; }; done\nalias ok=ls\n",
            "if false; then :; else f() { :; }; fi\nalias ok=ls\n",
            ";\nalias ok=ls\n",
            "f()\n;\nalias zz=b\nalias ok=ls\n",
            "alias a1=b &\nalias ok=ls\n",
            "repeat 3 alias zz=b\nalias ok=ls\n",
            "repeat 3\nalias zz=b\nalias ok=ls\n",
            "for ((i=0;i<2;i++)); do alias zz=b; done\nalias ok=ls\n",
            "for x (a b) do alias zz=b; done\nalias ok=ls\n",
            "case x in a) alias zz=b ;; esac\nalias ok=ls\n",
            "f() time :\nalias ok=ls\n",
            "f() always :\nalias ok=ls\n",
        ] {
            let imp = t(src);
            assert!(imp.aliases.contains_key("ok"), "{src:?}: {imp:?}");
        }
    }

    /// Round 9 (validator round 8): stray operators in command position inside
    /// a line, and test gaps for `&!`, `|&` before a closer, `then`, `end`
    /// and `;&` as closers, and the "; continues on line N" note.
    #[test]
    fn round9_operators_in_command_position_and_validator_test_gaps() {
        for src in [
            "alias a1=b; &\nalias ok=ls\n",
            "alias a1=b & &\nalias ok=ls\n",
            "alias a1=b; & &\nalias ok=ls\n",
            "alias a1=b &&&\nalias ok=ls\n",
            "alias a1=b\n| &\nalias ok=ls\n",
            "{ & }\nalias ok=ls\n",
            "{ && :; }\nalias ok=ls\n",
            "coproc &\nalias ok=ls\n",
            "f() |\ncat\nalias ok=ls\n",
            "if true; then & fi\nalias ok=ls\n",
            "time &\nalias ok=ls\n",
            "! &\nalias ok=ls\n",
            "case x in a) & ;; esac\nalias ok=ls\n",
            // validator test gaps (code already correct)
            "alias a1=b\n&!\nalias ok=ls\n",
            "{\nalias zz=b |&\n}\nalias ok=ls\n",
            "if true; then\nf()\nthen :; fi\nalias ok=ls\n",
            "foreach i (1)\nf()\nend\nalias ok=ls\n",
            "case x in a) f()\n;&\nb) :;;\nesac\nalias ok=ls\n",
        ] {
            let imp = t(src);
            assert!(!imp.aliases.contains_key("ok"), "{src:?}: {imp:?}");
            assert!(imp.stopped_at.is_some(), "{src:?}: {imp:?}");
        }
        // valid in zsh 5.9.2: ok is imported
        for src in [
            "alias a1=b &\nalias ok=ls\n",
            "{ alias a1=b & }\nalias ok=ls\n",
            "coproc alias a1=b &\nalias ok=ls\n",
            "{ :; } &\nalias ok=ls\n",
            "( : ) &\nalias ok=ls\n",
            "alias a1=b | cat\nalias ok=ls\n",
            "time alias a1=b &\nalias ok=ls\n",
            "repeat 2 alias a1=b &\nalias ok=ls\n",
            "case x in a) alias a1=b & ;; esac\nalias ok=ls\n",
            "if false; then :; fi | cat\nalias ok=ls\n",
            "{ :; } |& cat\nalias ok=ls\n",
            "case x in a) f() { :; } ;; esac\nalias ok=ls\n",
            "( f() { :; } )\nalias ok=ls\n",
        ] {
            let imp = t(src);
            assert!(imp.aliases.contains_key("ok"), "{src:?}: {imp:?}");
        }
        let imp = t("false &&\nalias ok=ls\n");
        let text = render(&imp, "t");
        assert!(text.contains("; continues on line 2"), "{text}");
    }

    /// Round 10 (refuter round 9, B1-B5). Every input with `false` is a zsh
    /// 5.9.2 parse error: zsh defines no `ok`.
    #[test]
    fn round10_assignments_redirections_brace_substitutions_and_conditions() {
        let leaks: &[&str] = &[
            // B1: assignment-only command followed by `&`, `&|`, `&!`
            "x=1 &\nalias ok=ls\n",
            "x=1 &|\nalias ok=ls\n",
            "x=1 &!\nalias ok=ls\n",
            "a=1 b=2 &\nalias ok=ls\n",
            "x=(1) &\nalias ok=ls\n",
            "x+=1 &\nalias ok=ls\n",
            "x[1]=2 &\nalias ok=ls\n",
            "x=1 &\n\nalias ok=ls\n",
            // B2: redirection-only command followed by `&`
            ">x &\nalias ok=ls\n",
            "2>x &\nalias ok=ls\n",
            "{ >x & }\nalias ok=ls\n",
            ">x & >y\nalias ok=ls\n",
            ">x & echo a\nalias ok=ls\n",
            // validator r9 variants of B2
            "<x &\nalias ok=ls\n",
            ">>x &\nalias ok=ls\n",
            "2>/dev/null &\nalias ok=ls\n",
            // B3: `}` as an argument with no open `{`
            "echo }\nalias ok=ls\n",
            "echo }\nalias zz=b\n}\nalias ok=ls\n",
            "echo hi; echo }\nalias ok=ls\n",
            "echo } &\nalias ok=ls\n",
            "echo } ;\nalias ok=ls\n",
            "echo } }\nalias ok=ls\n",
            "for x in }; do :; done\nalias ok=ls\n",
            // B4: multi-line substitutions
            "x=$(\n&\n)\nalias ok=ls\n",
            "echo `\n&\n`\nalias ok=ls\n",
            "x=$(\necho }\n)\nalias ok=ls\n",
            "x=$(\n}\n)\nalias ok=ls\n",
            "echo $(\nfi\n)\nalias ok=ls\n",
            "x=$(\nfi\n)\nalias ok=ls\n",
            "x=`\n}\n`\nalias ok=ls\n",
            "x=\"${(\n)}\"\nalias ok=ls\n",
            // B5: function definition in a condition
            "if f()\n:\nfi\nalias ok=ls\n",
            "while f()\n:\ndone\nalias ok=ls\n",
            "until f()\n:\ndone\nalias ok=ls\n",
            "if true; then\nelif f()\n:\nfi\nalias ok=ls\n",
            "if f() { :; }\n:\nfi\nalias ok=ls\n",
            "if function f\n:\nfi\nalias ok=ls\n",
            "if noglob f()\n:\nfi\nalias ok=ls\n",
            "if f g h ()\n:\nfi\nalias ok=ls\n",
            "if f() >x\n:\nfi\nalias ok=ls\n",
            "if f()\n{\n:\n}\nfi\nalias ok=ls\n",
            "if\nf()\n:\nfi\nalias ok=ls\n",
        ];
        for src in leaks {
            let imp = t(src);
            assert!(!imp.aliases.contains_key("ok"), "{src:?}: {imp:?}");
            assert!(imp.stopped_at.is_some(), "{src:?}: {imp:?}");
        }
        // valid in zsh 5.9.2: ok is imported
        for src in [
            ">x echo a &\nalias ok=ls\n",
            "x=1 echo a &\nalias ok=ls\n",
            "typeset x=1 &\nalias ok=ls\n",
            "=ls &\nalias ok=ls\n",
            "echo a &\nalias ok=ls\n",
            "{ :; } &\nalias ok=ls\n",
            "( : ) &\nalias ok=ls\n",
            "if false; then :; fi &\nalias ok=ls\n",
            "2>x echo &\nalias ok=ls\n",
            "echo '}'\nalias ok=ls\n",
            "echo \\}\nalias ok=ls\n",
            "echo {a,b}\nalias ok=ls\n",
            "x=}\nalias ok=ls\n",
            "{ echo }\nalias ok=ls\n",
            "{ echo; }\nalias ok=ls\n",
            "repeat 3 { alias zz=b }\nalias ok=ls\n",
            "f() { alias zz=b }\nalias ok=ls\n",
            "x=\"a\n$(echo b)\"\nalias ok=ls\n",
            "x=$((\n1+2 ))\nalias ok=ls\n",
            "x=\"a\nb\"\nalias ok=ls\n",
            "x='a\nb'\nalias ok=ls\n",
            "echo a\\\nb\nalias ok=ls\n",
            "if true; then f()\n:\nfi\nalias ok=ls\n",
            "while false; do f()\n:\ndone\nalias ok=ls\n",
            "if true; then :; fi\nalias ok=ls\n",
        ] {
            let imp = t(src);
            assert!(imp.aliases.contains_key("ok"), "{src:?}: {imp:?}");
        }
        // valid in zsh but over-skipped (fail closed): a multi-line substitution,
        // and a function definition in a condition
        for src in [
            "x=$(\n  echo hi\n)\nalias ok=ls\n",
            "if f() { :; }\nthen :; fi\nalias ok=ls\n",
            "if f() { :; }; then :; fi\nalias ok=ls\n",
        ] {
            let imp = t(src);
            assert!(!imp.aliases.contains_key("ok"), "{src:?}: {imp:?}");
        }
        // advocate r9: `;` is a separator, not an operator
        let imp = t("; alias ok=ls\n");
        let text = render(&imp, "t");
        assert!(text.contains("starts with a separator"), "{text}");
    }

    /// Round 10 (validator r9 test gap): `{ f() <()` / `}` stops (over-skip:
    /// zsh 5.9.2 defines ok). The mutant that drops the check after the
    /// header imported ok.
    #[test]
    fn round10_process_substitution_after_a_header_inside_braces_stops() {
        let src = "{ f() <()\n}\nalias ok=ls\n";
        let imp = t(src);
        assert!(!imp.aliases.contains_key("ok"), "{imp:?}");
        assert!(imp.stopped_at.is_some(), "{imp:?}");
    }

    /// Round 10 (differential fuzz): a multi-line substitution swallowed by a
    /// continuation or by a function body. zsh 5.9.2 reports a parse error.
    #[test]
    fn round10_multiline_substitution_inside_continuation_or_body() {
        for src in [
            "bindkey -v &&\nx=$(\nfi\n)\n>x\nalias ok=ls\n",
            "function f >x\necho `\n&\n`\nalias ok=ls\n",
            "alias a1=b\n{ f()\necho `\n&\n`\nalias ok=ls\n",
            "f() >x\ncat <<EOF &&\nx\nEOF\nx=$(\nfi\n)\nalias ok=ls\n",
        ] {
            let imp = t(src);
            assert!(!imp.aliases.contains_key("ok"), "{src:?}: {imp:?}");
            assert!(imp.stopped_at.is_some(), "{src:?}: {imp:?}");
        }
    }
}
