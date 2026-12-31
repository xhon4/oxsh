//! Word expansion (issue #10): parameters, command substitution, field
//! splitting, tilde, brace and glob, on lexer [`Word`]s.
//!
//! The output type is [`Field`]. A `Field` is data only: it has no
//! conversion into a lexer token, so an expansion result can never become an
//! operator (invariant I1). Each character of a field keeps
//! its provenance, so quoted characters are never globbed, brace-expanded or
//! tilde-expanded (D8a). See `docs/design/expansion.md`.
// Lexing and expansion must not panic on any input (I3); tests may.
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic
    )
)]

use crate::syntax::lex::{OpKind, ParamOp, Quoting, Segment, Word};

/// Where a character of a field came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prov {
    /// Unquoted literal source text.
    Literal,
    /// Quoted or escaped source text, or a quoted expansion result.
    Quoted,
    /// The result of an unquoted expansion.
    Expanded,
}

impl Prov {
    /// Unquoted literal text and unquoted expansion results take part in
    /// tilde, brace and glob expansion (D8b keeps main for results).
    fn active(self) -> bool {
        !matches!(self, Prov::Quoted)
    }
}

/// One expanded field (an argument). Fields are never re-lexed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Field {
    text: String,
}

impl Field {
    fn new(text: String) -> Self {
        Field { text }
    }
    /// An operator kept as a literal argument (its own source spelling).
    pub fn op_text(kind: OpKind) -> Self {
        Field {
            text: kind.spelling().to_string(),
        }
    }
    pub fn as_str(&self) -> &str {
        &self.text
    }
    pub fn into_string(self) -> String {
        self.text
    }
}

/// Raised when a command substitution was interrupted by Ctrl-C (I4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Interrupted;

/// Why an expansion failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExpandError {
    /// Ctrl-C during a command substitution: abandon the line (D12).
    Interrupted,
    /// A redirect target did not expand to exactly one field (D4).
    Ambiguous,
    /// `$((...))` is not supported yet (D-AR).
    ArithUnsupported,
    /// An unimplemented or malformed ${...} parameter expansion (#35).
    ParamUnsupported(String),
    /// Brace expansion would exceed `MAX_BRACE_FIELDS` words for one word,
    /// or `MAX_BRACE_BYTES` of output for one command (D-BR).
    BraceLimit,
}

impl From<Interrupted> for ExpandError {
    fn from(_: Interrupted) -> Self {
        ExpandError::Interrupted
    }
}

/// What the expander needs from the shell.
pub trait ExpandCtx {
    /// The value of a parameter. `braced` is true for `${name}`.
    fn var(&self, name: &str, braced: bool) -> Option<String>;
    /// Run a command substitution and return its output with trailing
    /// newlines removed.
    fn run_cmdsub(&mut self, src: &str) -> Result<String, Interrupted>;
    /// The home directory for `~`.
    fn home(&self) -> Option<String>;
    /// Whether globbing is enabled (config `shell.glob`).
    fn glob_enabled(&self) -> bool;
}

/// A redirect target: exactly one field (D4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedirectTarget(String);

impl RedirectTarget {
    pub fn from_fields(mut fields: Vec<Field>) -> Result<Self, ExpandError> {
        if fields.len() == 1
            && let Some(f) = fields.pop()
        {
            return Ok(RedirectTarget(f.into_string()));
        }
        Err(ExpandError::Ambiguous)
    }
    pub fn into_string(self) -> String {
        self.0
    }
}

#[derive(Clone, Copy)]
struct Ch {
    c: char,
    prov: Prov,
}

/// Collects characters and splits them into raw fields.
struct Builder {
    cur: Vec<Ch>,
    /// The current field must be produced even if empty (D3).
    keep: bool,
    out: Vec<Vec<Ch>>,
}

impl Builder {
    fn push_str(&mut self, s: &str, prov: Prov, split: bool) {
        for c in s.chars() {
            if split && matches!(c, ' ' | '\t' | '\n') {
                if !self.cur.is_empty() || self.keep {
                    self.out.push(std::mem::take(&mut self.cur));
                }
                self.keep = false;
            } else {
                self.cur.push(Ch { c, prov });
            }
        }
    }
    fn finish(mut self) -> Vec<Vec<Ch>> {
        if !self.cur.is_empty() || self.keep {
            self.out.push(self.cur);
        }
        self.out
    }
}

/// Push the expansion of `segs` into `b`. `in_operand` marks the operand of
/// an unquoted `${name:-word}`, whose unquoted literal text is an expansion
/// result (D8b), and whose command substitutions are not split (D2).
fn push_segments(
    segs: &[Segment],
    ctx: &mut dyn ExpandCtx,
    b: &mut Builder,
    in_operand: bool,
) -> Result<(), ExpandError> {
    for seg in segs {
        match seg {
            Segment::Lit { text, q } => {
                let prov = match q {
                    Quoting::Unquoted if in_operand => Prov::Expanded,
                    Quoting::Unquoted => Prov::Literal,
                    _ => Prov::Quoted,
                };
                if *q != Quoting::Unquoted {
                    b.keep = true;
                }
                b.push_str(text, prov, false);
                if !text.is_empty() {
                    b.keep = true;
                }
            }
            Segment::Param {
                name,
                braced,
                op,
                operand,
                q,
                raw,
            } => {
                check_param(*braced, name, raw)?;
                b.keep = true;
                let prov = if *q == Quoting::Unquoted {
                    Prov::Expanded
                } else {
                    Prov::Quoted
                };
                let val = ctx.var(name, *braced);
                match (op, operand) {
                    (ParamOp::UseDefault, Some(w)) if val.as_deref().is_none_or(str::is_empty) => {
                        if *q == Quoting::Unquoted {
                            push_segments(w.segments(), ctx, b, true)?;
                        } else {
                            // Inside double quotes the whole operand is quoted data.
                            let mut inner = Builder {
                                cur: Vec::new(),
                                keep: false,
                                out: Vec::new(),
                            };
                            push_segments(w.segments(), ctx, &mut inner, true)?;
                            for f in inner.finish() {
                                for ch in f {
                                    b.cur.push(Ch {
                                        c: ch.c,
                                        prov: Prov::Quoted,
                                    });
                                }
                            }
                        }
                    }
                    _ => b.push_str(val.as_deref().unwrap_or(""), prov, false),
                }
            }
            Segment::CmdSub { src, q, .. } => {
                let out = ctx.run_cmdsub(src)?;
                if *q == Quoting::Unquoted {
                    b.push_str(&out, Prov::Expanded, !in_operand);
                } else {
                    b.keep = true;
                    b.push_str(&out, Prov::Quoted, false);
                }
            }
            Segment::Arith { .. } => return Err(ExpandError::ArithUnsupported),
        }
    }
    Ok(())
}

/// Plain parameter names that oxsh looks up: identifiers (the lexer's rule),
/// positional numbers, and the one-character special parameters.
fn supported_param_name(name: &str) -> bool {
    if matches!(name, "?" | "$" | "!" | "#" | "@" | "*" | "-") {
        return true;
    }
    if !name.is_empty() && name.chars().all(|c| c.is_ascii_digit()) {
        return true;
    }
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| (c.is_alphanumeric() || c == '_') && !c.is_ascii_digit())
        && chars.all(|c| c.is_alphanumeric() || c == '_')
}

pub(crate) fn check_param(braced: bool, name: &str, raw: &str) -> Result<(), ExpandError> {
    if braced && !supported_param_name(name) {
        return Err(ExpandError::ParamUnsupported(raw.to_string()));
    }
    Ok(())
}

/// Check the braced parameters that this expansion will evaluate, without
/// running any command substitution. Defaults remain lazy (D9): an unused
/// default operand is not evaluated and therefore is not refused.
pub fn check_params(segs: &[Segment], ctx: &dyn ExpandCtx) -> Result<(), ExpandError> {
    for seg in segs {
        if let Segment::Param {
            name,
            braced,
            op,
            operand,
            raw,
            ..
        } = seg
        {
            check_param(*braced, name, raw)?;
            if let (ParamOp::UseDefault, Some(w)) = (op, operand)
                && ctx.var(name, *braced).as_deref().is_none_or(str::is_empty)
            {
                check_params(w.segments(), ctx)?;
            }
        }
    }
    Ok(())
}

/// A diagnostic-safe, bounded rendering of the refused expansion.
pub fn param_diagnostic(raw: &str) -> String {
    const LIMIT: usize = 80;
    let mut shown = String::new();
    for c in raw.chars().take(LIMIT) {
        if c.is_control() {
            shown.extend(c.escape_default());
        } else {
            shown.push(c);
        }
    }
    if raw.chars().count() > LIMIT {
        shown.push_str("...");
    }
    shown
}

/// `expand_word_in` with a budget of its own (tests).
#[cfg(test)]
pub fn expand_word(w: &Word, ctx: &mut dyn ExpandCtx) -> Result<Vec<Field>, ExpandError> {
    expand_word_in(w, ctx, &mut BraceBudget::default())
}

/// Expand a word in argument position: parameters and substitutions, then
/// field splitting of unquoted substitution output, then tilde, brace and
/// glob on unquoted characters. `budget` holds the command's brace output
/// so far (D-BR: the byte limit is per command).
pub fn expand_word_in(
    w: &Word,
    ctx: &mut dyn ExpandCtx,
    budget: &mut BraceBudget,
) -> Result<Vec<Field>, ExpandError> {
    let mut b = Builder {
        cur: Vec::new(),
        keep: false,
        out: Vec::new(),
    };
    check_params(w.segments(), ctx)?;
    push_segments(w.segments(), ctx, &mut b, false)?;
    let home = ctx.home();
    let glob_on = ctx.glob_enabled();
    let mut fields = Vec::new();
    for raw in b.finish() {
        let raw = tilde(raw, home.as_deref());
        let mut out = BraceOut {
            fields: &mut fields,
            words: 0,
            budget,
            glob_on,
            depth: 0,
            live: 0,
        };
        brace_into(raw, false, &mut out).map_err(|BraceLimit| ExpandError::BraceLimit)?;
    }
    Ok(fields)
}

/// Expand an assignment value (D11): no field splitting, no brace or glob;
/// a leading unquoted `~` is expanded as on main.
pub fn expand_assignment_value(
    segs: &[Segment],
    ctx: &mut dyn ExpandCtx,
) -> Result<String, ExpandError> {
    let mut b = Builder {
        cur: Vec::new(),
        keep: false,
        out: Vec::new(),
    };
    check_params(segs, ctx)?;
    push_segments(segs, ctx, &mut b, true)?;
    let mut chars: Vec<Ch> = Vec::new();
    for f in b.finish() {
        chars.extend(f);
    }
    // The operand-style push above marks unquoted literal text as Expanded;
    // restore Literal for the leading-tilde check on plain literal values.
    if let Some(Segment::Lit {
        q: Quoting::Unquoted,
        ..
    }) = segs.first()
        && let Some(first) = chars.first_mut()
    {
        first.prov = Prov::Literal;
    }
    let home = ctx.home();
    Ok(tilde(chars, home.as_deref()).iter().map(|c| c.c).collect())
}

/// `~` or `~/...` at the start of a field, from an active character.
fn tilde(raw: Vec<Ch>, home: Option<&str>) -> Vec<Ch> {
    let Some(first) = raw.first() else { return raw };
    if first.c != '~' || !first.prov.active() {
        return raw;
    }
    if raw.get(1).is_some_and(|c| c.c != '/') {
        return raw;
    }
    let Some(home) = home else { return raw };
    let mut out: Vec<Ch> = home
        .chars()
        .map(|c| Ch {
            c,
            prov: Prov::Expanded,
        })
        .collect();
    out.extend(raw.into_iter().skip(1));
    out
}

/// Upper bound on the fields one word's brace expansion may produce (D-BR,
/// I3). Reaching it is an explicit error: nothing is partially expanded or
/// left unexpanded, and the command does not run.
pub const MAX_BRACE_FIELDS: usize = 1 << 18;

/// Upper bound on the total brace-expansion output of one command, in
/// bytes counted as execve counts them against ARG_MAX (each word's UTF-8
/// length + 1 for its NUL + 8 for its argv pointer). 16 MiB is 8 times
/// Linux's default ARG_MAX (2 MiB, a quarter of the default 8 MiB stack)
/// and 16 times macOS's (1 MiB), so no external command that could run is
/// refused at default limits; it bounds memory, where the word limit alone
/// did not (round-2 R2-B2: 150,000 words of 2,000 characters). D-BR.
pub const MAX_BRACE_BYTES: usize = 1 << 24;

/// Upper bound on brace nesting along one expansion path (D-BR, I3): each
/// level is a stack frame, so `{a,` repeated 10,000 times overflowed the
/// stack on main and in v4 (refuter R3-N1). Reaching it is the D-BR error.
pub const MAX_BRACE_DEPTH: usize = 1024;

/// Upper bound on the characters held at once along one expansion path
/// (every level keeps its own copy of the word, so a long word with many
/// braces held depth × length characters: R3-N1, an OOM abort). At 8 bytes
/// per character this bounds that memory to 128 MiB. D-BR.
pub const MAX_BRACE_LIVE: usize = 1 << 24;

/// Brace output so far for one command (D-BR).
#[derive(Debug, Default)]
pub struct BraceBudget {
    bytes: usize,
}

/// Brace expansion would exceed `MAX_BRACE_FIELDS` or `MAX_BRACE_BYTES`.
#[derive(Debug, PartialEq)]
struct BraceLimit;

/// Where one word's brace expansion goes. Each produced word is globbed and
/// stored as a compact `Field` (UTF-8) at once, instead of being held as
/// per-character `Ch`s (8 bytes per character) until the word is done.
struct BraceOut<'a> {
    fields: &'a mut Vec<Field>,
    words: usize,
    budget: &'a mut BraceBudget,
    glob_on: bool,
    /// Current recursion depth and characters held along the path.
    depth: usize,
    live: usize,
}

/// One word of brace output. `expanded` is false for a word that had no
/// brace to expand (it is the source word; it is not charged).
fn emit(tok: Vec<Ch>, expanded: bool, out: &mut BraceOut<'_>) -> Result<(), BraceLimit> {
    if out.words >= MAX_BRACE_FIELDS {
        return Err(BraceLimit);
    }
    if expanded {
        let cost = tok
            .iter()
            .map(|c| c.c.len_utf8())
            .sum::<usize>()
            .saturating_add(1 + std::mem::size_of::<usize>());
        let total = out.budget.bytes.saturating_add(cost);
        if total > MAX_BRACE_BYTES {
            return Err(BraceLimit);
        }
        out.budget.bytes = total;
    }
    out.words += 1;
    glob_field(&tok, out.glob_on, out.fields);
    Ok(())
}

/// Brace expansion over active characters only (main's algorithm otherwise),
/// with the depth and live-size bounds of D-BR.
fn brace_into(tok: Vec<Ch>, expanded: bool, out: &mut BraceOut<'_>) -> Result<(), BraceLimit> {
    // The source word itself is not charged (it is the input); every copy
    // made for a brace alternative is.
    let charge = if out.depth == 0 { 0 } else { tok.len() };
    let live = out.live.saturating_add(charge);
    if out.depth >= MAX_BRACE_DEPTH || live > MAX_BRACE_LIVE {
        return Err(BraceLimit);
    }
    let (depth, held) = (out.depth, out.live);
    out.depth += 1;
    out.live = live;
    let r = brace_level(tok, expanded, out);
    out.depth = depth;
    out.live = held;
    r
}

fn brace_level(tok: Vec<Ch>, expanded: bool, out: &mut BraceOut<'_>) -> Result<(), BraceLimit> {
    let Some(open) = find_brace_open(&tok) else {
        return emit(tok, expanded, out);
    };
    let Some(close) = find_brace_close(&tok, open) else {
        return emit(tok, expanded, out);
    };
    let (prefix, rest) = tok.split_at(open);
    let inner = rest.get(1..close - open).unwrap_or(&[]);
    let suffix = rest.get(close - open + 1..).unwrap_or(&[]);
    let join = |mid: &[Ch]| -> Vec<Ch> {
        let mut v = prefix.to_vec();
        v.extend_from_slice(mid);
        v.extend_from_slice(suffix);
        v
    };
    if inner.iter().all(|c| c.prov.active()) {
        let s: String = inner.iter().map(|c| c.c).collect();
        if let Some(items) = try_range_expand(&s) {
            for it in items? {
                let mid: Vec<Ch> = it
                    .chars()
                    .map(|c| Ch {
                        c,
                        prov: Prov::Expanded,
                    })
                    .collect();
                brace_into(join(&mid), true, out)?;
            }
            return Ok(());
        }
    }
    if inner.iter().any(|c| c.c == ',' && c.prov.active()) {
        for part in split_brace_inner(inner) {
            brace_into(join(part), true, out)?;
        }
        return Ok(());
    }
    emit(tok, expanded, out)
}

fn find_brace_open(s: &[Ch]) -> Option<usize> {
    let mut in_single = false;
    for (i, ch) in s.iter().enumerate() {
        if !ch.prov.active() {
            continue;
        }
        match ch.c {
            '\'' => in_single = !in_single,
            '{' if !in_single => return Some(i),
            _ => {}
        }
    }
    None
}

fn find_brace_close(s: &[Ch], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, ch) in s.iter().enumerate().skip(open) {
        if !ch.prov.active() {
            continue;
        }
        match ch.c {
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

fn split_brace_inner(inner: &[Ch]) -> Vec<&[Ch]> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    for (i, ch) in inner.iter().enumerate() {
        if !ch.prov.active() {
            continue;
        }
        match ch.c {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(inner.get(start..i).unwrap_or(&[]));
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(inner.get(start..).unwrap_or(&[]));
    parts
}

fn try_range_expand(inner: &str) -> Option<Result<Vec<String>, BraceLimit>> {
    let (start_str, end_str) = inner.split_once("..")?;
    if let (Ok(s), Ok(e)) = (start_str.parse::<i64>(), end_str.parse::<i64>()) {
        if s.abs_diff(e) >= MAX_BRACE_FIELDS as u64 {
            return Some(Err(BraceLimit));
        }
        return Some(Ok(if s <= e {
            (s..=e).map(|n| n.to_string()).collect()
        } else {
            (e..=s).rev().map(|n| n.to_string()).collect()
        }));
    }
    let mut sc = start_str.chars();
    let mut ec = end_str.chars();
    if let (Some(s), None, Some(e), None) = (sc.next(), sc.next(), ec.next(), ec.next()) {
        let (s, e) = (s as u32, e as u32);
        if s.abs_diff(e) as usize >= MAX_BRACE_FIELDS {
            return Some(Err(BraceLimit));
        }
        return Some(Ok(if s <= e {
            (s..=e)
                .filter_map(char::from_u32)
                .map(|c| c.to_string())
                .collect()
        } else {
            (e..=s)
                .rev()
                .filter_map(char::from_u32)
                .map(|c| c.to_string())
                .collect()
        }));
    }
    None
}

/// Glob one field if it has an active `*`, `?` or `[`; quoted glob
/// characters are escaped in the pattern (D8a). No match keeps the text.
fn glob_field(f: &[Ch], glob_on: bool, out: &mut Vec<Field>) {
    let text: String = f.iter().map(|c| c.c).collect();
    let has_glob = f
        .iter()
        .any(|c| c.prov.active() && matches!(c.c, '*' | '?' | '['));
    if !glob_on || !has_glob {
        out.push(Field::new(text));
        return;
    }
    let mut pat = String::with_capacity(text.len() + 8);
    for c in f {
        if !c.prov.active() && matches!(c.c, '*' | '?' | '[' | ']') {
            pat.push('[');
            pat.push(c.c);
            pat.push(']');
        } else {
            pat.push(c.c);
        }
    }
    match glob::glob(&pat) {
        Ok(paths) => {
            let mut matched: Vec<String> = paths
                .filter_map(|p| p.ok())
                .map(|p| p.display().to_string())
                .collect();
            if matched.is_empty() {
                out.push(Field::new(text));
            } else {
                matched.sort();
                out.extend(matched.into_iter().map(Field::new));
            }
        }
        Err(_) => out.push(Field::new(text)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::lex::{Token, lex};
    use std::collections::HashMap;

    struct T {
        vars: HashMap<String, String>,
        ran: Vec<String>,
    }
    impl ExpandCtx for T {
        fn var(&self, name: &str, _braced: bool) -> Option<String> {
            self.vars.get(name).cloned()
        }
        fn run_cmdsub(&mut self, src: &str) -> Result<String, Interrupted> {
            self.ran.push(src.to_string());
            if src == "INT" {
                return Err(Interrupted);
            }
            Ok(src.strip_prefix("echo ").unwrap_or("").to_string())
        }
        fn home(&self) -> Option<String> {
            Some("/h".into())
        }
        fn glob_enabled(&self) -> bool {
            false
        }
    }

    fn ctx(pairs: &[(&str, &str)]) -> T {
        T {
            vars: pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ran: vec![],
        }
    }

    fn ex(s: &str, c: &mut T) -> Vec<String> {
        let mut out = vec![];
        for t in lex(s).unwrap() {
            if let Token::Word(w) = t {
                out.extend(
                    expand_word(&w, c)
                        .unwrap()
                        .into_iter()
                        .map(Field::into_string),
                );
            }
        }
        out
    }

    #[test]
    fn quoted_data_round_trips() {
        let mut c = ctx(&[("X", "~/{a,b} * ; > $(x)")]);
        assert_eq!(ex("\"$X\"", &mut c), ["~/{a,b} * ; > $(x)"]);
        // Unquoted results keep main (D8b): tilde and brace apply.
        assert_eq!(ex("$X", &mut c), ["/h/a * ; > $(x)", "/h/b * ; > $(x)"]);
    }

    #[test]
    fn empties_follow_main() {
        let mut c = ctx(&[]);
        assert_eq!(ex("$U", &mut c), [""]);
        assert_eq!(ex("$(echo)", &mut c), Vec::<String>::new());
        assert_eq!(ex("\"$(echo)\"", &mut c), [""]);
        assert_eq!(ex("${U:-''}", &mut c), [""]);
        assert_eq!(ex("''", &mut c), [""]);
    }

    #[test]
    fn only_unquoted_cmdsub_output_is_split() {
        let mut c = ctx(&[("X", "a b")]);
        assert_eq!(ex("$X", &mut c), ["a b"]);
        assert_eq!(ex("$(echo a b)", &mut c), ["a", "b"]);
        assert_eq!(ex("\"$(echo a b)\"", &mut c), ["a b"]);
        assert_eq!(ex("x$(echo  a)", &mut c), ["x", "a"]);
        assert_eq!(ex("${U:-a b}", &mut c), ["a b"]);
    }

    #[test]
    fn default_operand_is_lazy() {
        let mut c = ctx(&[("S", "set")]);
        assert_eq!(ex("${S:-$(echo no)}", &mut c), ["set"]);
        assert!(c.ran.is_empty());
        assert_eq!(ex("${U:-$(echo yes)}", &mut c), ["yes"]);
        assert_eq!(c.ran, ["echo yes"]);
    }

    #[test]
    fn interrupt_stops_later_substitutions() {
        let mut c = ctx(&[]);
        let w = match lex("$(INT)$(echo later)").unwrap().remove(0) {
            Token::Word(w) => w,
            _ => panic!(),
        };
        assert_eq!(expand_word(&w, &mut c), Err(ExpandError::Interrupted));
        assert_eq!(c.ran, ["INT"]);
    }

    #[test]
    fn tilde_only_unquoted() {
        let mut c = ctx(&[]);
        assert_eq!(
            ex("~ ~/x \"~\" \\~ ~x", &mut c),
            ["/h", "/h/x", "~", "~", "~x"]
        );
    }

    #[test]
    fn brace_only_unquoted() {
        let mut c = ctx(&[]);
        assert_eq!(
            ex("{a,b} \"{a,b}\" '{'a,b} x{1..3}", &mut c),
            ["a", "b", "{a,b}", "{a,b}", "x1", "x2", "x3"]
        );
    }

    #[test]
    fn arithmetic_is_unsupported() {
        let mut c = ctx(&[]);
        let w = match lex("$((1+2))").unwrap().remove(0) {
            Token::Word(w) => w,
            _ => panic!(),
        };
        assert_eq!(expand_word(&w, &mut c), Err(ExpandError::ArithUnsupported));
        assert!(c.ran.is_empty());
    }

    #[test]
    fn redirect_target_needs_one_field() {
        assert!(RedirectTarget::from_fields(vec![]).is_err());
        assert!(
            RedirectTarget::from_fields(vec![Field::new("a".into()), Field::new("b".into())])
                .is_err()
        );
        assert_eq!(
            RedirectTarget::from_fields(vec![Field::new("a".into())])
                .unwrap()
                .into_string(),
            "a"
        );
    }

    // Ported from parser.rs (expand_braces) tests.
    fn brace_s(s: &str) -> Vec<String> {
        let raw: Vec<Ch> = s
            .chars()
            .map(|c| Ch {
                c,
                prov: Prov::Literal,
            })
            .collect();
        brace(&raw).expect("within the brace limit")
    }

    /// One word's brace expansion with its own budget, globbing off.
    fn brace(raw: &[Ch]) -> Result<Vec<String>, BraceLimit> {
        brace_with(raw, &mut BraceBudget::default())
    }

    fn brace_with(raw: &[Ch], budget: &mut BraceBudget) -> Result<Vec<String>, BraceLimit> {
        let mut fields = Vec::new();
        let mut out = BraceOut {
            fields: &mut fields,
            words: 0,
            budget,
            glob_on: false,
            depth: 0,
            live: 0,
        };
        brace_into(raw.to_vec(), false, &mut out)?;
        Ok(fields.into_iter().map(Field::into_string).collect())
    }

    #[test]
    fn brace_comma_expansion() {
        assert_eq!(brace_s("{a,b,c}"), ["a", "b", "c"]);
    }
    #[test]
    fn brace_prefix_suffix_applied() {
        assert_eq!(brace_s("pre{a,b}post"), ["preapost", "prebpost"]);
    }
    #[test]
    fn brace_numeric_range_both_directions() {
        assert_eq!(brace_s("{1..4}"), ["1", "2", "3", "4"]);
        assert_eq!(brace_s("{4..1}"), ["4", "3", "2", "1"]);
    }
    #[test]
    fn brace_char_range() {
        assert_eq!(brace_s("{a..d}"), ["a", "b", "c", "d"]);
    }
    #[test]
    fn brace_nested() {
        assert_eq!(brace_s("{a,b{c,d}}"), ["a", "bc", "bd"]);
    }
    #[test]
    fn brace_non_expression_is_literal() {
        assert_eq!(brace_s("{a}"), ["{a}"]);
    }
    #[test]
    #[ignore = "Known limitation (G4): stepped ranges {1..N..step} are unsupported (returned literal)."]
    fn brace_stepped_range() {
        assert_eq!(brace_s("{1..10..2}"), ["1", "3", "5", "7", "9"]);
    }
    #[test]
    #[ignore = "Known limitation (G4): zero-padded ranges {01..03} lose their padding."]
    fn brace_zero_padded_range() {
        assert_eq!(brace_s("{01..03}"), ["01", "02", "03"]);
    }

    fn lits(s: &str) -> Vec<Ch> {
        s.chars()
            .map(|c| Ch {
                c,
                prov: Prov::Literal,
            })
            .collect()
    }

    /// B3 (review round 1): up to `MAX_BRACE_FIELDS` words expand fully;
    /// beyond it the word is an error, never partly expanded or left literal.
    #[test]
    fn brace_limit_is_exact_and_explicit() {
        let n = MAX_BRACE_FIELDS;
        assert_eq!(brace(&lits(&format!("{{1..{n}}}"))).unwrap().len(), n);
        assert!(brace(&lits(&format!("{{1..{}}}", n + 1))).is_err());
        assert_eq!(brace(&lits("{1..70000}")).unwrap().len(), 70000);
        // 2^18 = n fields from a product is allowed, 2^19 is not.
        assert_eq!(brace(&lits(&"{a,b}".repeat(18))).unwrap().len(), n);
        assert!(brace(&lits(&"{a,b}".repeat(19))).is_err());
        assert!(brace(&lits(&"{a,b}".repeat(26))).is_err());
        // Products of ranges, and huge character ranges.
        assert!(brace(&lits("{1..1000}{1..1000}")).is_err());
        assert!(brace(&lits("{\u{1}..\u{10FFFF}}")).is_err());
        assert_eq!(brace(&lits("{a..z}")).unwrap().len(), 26);
    }

    /// R2-B2 (review round 2): the output of one command is bounded in
    /// bytes, not only in words. Each word costs its length + 9 (NUL and
    /// argv pointer, as execve counts); the limit is exact and explicit.
    #[test]
    fn brace_byte_limit_is_exact_and_explicit() {
        // rfb-0003: 150,000 words of about 2,000 characters.
        let big = format!("{}{{1..150000}}", "p".repeat(2000));
        assert!(brace(&lits(&big)).is_err());
        // 1024 words of L + 10 characters cost 1024 * (L + 19) bytes.
        let l = MAX_BRACE_BYTES / 1024 - 19;
        let word = |l: usize| format!("{}{}", "x".repeat(l), "{a,b}".repeat(10));
        assert_eq!(brace(&lits(&word(l))).unwrap().len(), 1024);
        assert!(brace(&lits(&word(l + 1))).is_err());
        // The budget is per command: two words of 60% each do not fit.
        let mut budget = BraceBudget::default();
        let half = word(l * 6 / 10);
        assert!(brace_with(&lits(&half), &mut budget).is_ok());
        assert!(brace_with(&lits(&half), &mut budget).is_err());
        // A word without an expanding brace is not charged.
        let mut budget = BraceBudget::default();
        assert!(brace_with(&lits(&"y".repeat(MAX_BRACE_BYTES + 1)), &mut budget).is_ok());
        assert!(brace_with(&lits(&word(l)), &mut budget).is_ok());
    }

    /// R3-N1: deep nesting and long words with many braces are the D-BR
    /// error, not a stack overflow or an OOM abort.
    #[test]
    fn brace_depth_and_live_size_are_bounded() {
        let nest = |n: usize| format!("{}a{}", "{a,".repeat(n), "}".repeat(n));
        assert_eq!(brace_s(&nest(3)), ["a", "a", "a", "a"]);
        assert!(brace(&lits(&nest(MAX_BRACE_DEPTH / 2))).is_ok());
        assert_eq!(brace(&lits(&nest(10_000))), Err(BraceLimit));
        let long = format!("{}{}", "x".repeat(60_000), "{a,b}".repeat(8_000));
        assert_eq!(brace(&lits(&long)), Err(BraceLimit));
    }

    // Ported from parser.rs tokenize_with_quote_flags tests (now lex + expand).
    #[test]
    fn splits_plain_words() {
        assert_eq!(ex("a b c", &mut ctx(&[])), ["a", "b", "c"]);
    }
    #[test]
    fn keeps_double_quoted_spaces() {
        assert_eq!(ex("\"a b\" c", &mut ctx(&[])), ["a b", "c"]);
    }
    #[test]
    fn single_quotes_are_literal() {
        assert_eq!(ex("'a b' '$X'", &mut ctx(&[("X", "v")])), ["a b", "$X"]);
    }
    #[test]
    fn concatenates_adjacent_quoted_and_unquoted() {
        assert_eq!(ex("a\"b\"c", &mut ctx(&[])), ["abc"]);
    }
    #[test]
    fn empty_quotes_produce_empty_token() {
        assert_eq!(ex("\"\"", &mut ctx(&[])), [""]);
    }
    #[test]
    fn backslash_escapes_space_outside_quotes() {
        assert_eq!(ex("a\\ b", &mut ctx(&[])), ["a b"]);
    }
    #[test]
    fn double_quote_char_is_literal_inside_single_quotes() {
        assert_eq!(ex("'\"'", &mut ctx(&[])), ["\""]);
    }
    /// Was `#[ignore]` (known limitation E1) on main; fixed by D-ESC.
    #[test]
    fn backslash_literal_in_double_quotes() {
        assert_eq!(ex("\"a\\nb\"", &mut ctx(&[])), ["a\\nb"]);
    }

    #[test]
    fn unsupported_braced_parameters_are_explicit_errors() {
        for bad in [
            "${X%/}", "${#X}", "${X:+w}", "${X:=d}", "${}", "${1x}", "${${X}}", "${#X:-d}",
        ] {
            for input in [bad.to_string(), format!("\"{bad}\""), format!("Y={bad}")] {
                let mut c = ctx(&[("X", "abc")]);
                let toks = lex(&input).unwrap();
                let Token::Word(w) = &toks[0] else {
                    panic!("no word")
                };
                let want = Err(ExpandError::ParamUnsupported(bad.to_string()));
                assert_eq!(expand_word(w, &mut c).map(|_| ()), want, "{input}");
                if let Some((_, value)) = w.assignment() {
                    assert_eq!(
                        expand_assignment_value(&value, &mut c).map(|_| ()),
                        want,
                        "{input}"
                    );
                }
                assert!(c.ran.is_empty(), "{input}");
            }
        }
    }

    #[test]
    fn parameter_precheck_prevents_substitutions_and_preserves_lazy_defaults() {
        let mut c = ctx(&[("X", "abc"), ("E", "")]);
        let toks = lex("Y=$(touch sub)${E:-${U:-${X%/}}}").unwrap();
        let Token::Word(w) = &toks[0] else {
            panic!("no word")
        };
        let want = Err(ExpandError::ParamUnsupported("${X%/}".into()));
        assert_eq!(check_params(w.segments(), &c), want);
        let (_, value) = w.assignment().unwrap();
        assert_eq!(check_params(&value, &c), want);
        assert_eq!(expand_word(w, &mut c).map(|_| ()), want);
        assert!(c.ran.is_empty());

        let toks = lex("${X:-${X%/}} '${X%/}' \\${X%/}").unwrap();
        for t in toks {
            if let Token::Word(w) = t {
                assert_eq!(check_params(w.segments(), &c), Ok(()));
            }
        }
        assert_eq!(ex("${X:-${X%/}}", &mut c), ["abc"]);
        assert_eq!(ex("'${X%/}' \\${X%/}", &mut c), ["${X%/}", "${X%/}"]);
    }
}
