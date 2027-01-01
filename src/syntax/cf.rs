//! Control-flow parsing over lexer tokens (spec §12, PR-N folded into PR-A).
//!
//! A recursive-descent parser turns the token list of one line into a
//! [`List`] of commands, where a command is a simple command (a chain
//! segment, still tokens) or an `if`/`while`/`for` statement whose
//! condition and bodies are lists themselves. Reserved words are recognised
//! only from unquoted literal words in command position, so expansion
//! results and quoted words never become keywords (I1), and every closing
//! keyword matches the innermost open statement by construction.
//!
//! Pure (I2): nothing here runs, reads variables or touches files. Total
//! (I3): every input gives a `List` or a `ParseError`, and nesting is
//! bounded by [`MAX_NESTING`].

use std::fmt;

use super::lex::{OpKind, Quoting, Segment, Token};
use super::parse::ChainOp;

/// Maximum nesting of control-flow statements (CF3). Deeper input is a
/// syntax error; nothing on the line runs.
pub const MAX_NESTING: usize = 64;

/// A list of commands, each with the chain operator that follows it. The
/// list runs with main's chain rule (#12), scoped to this list.
#[derive(Clone, Debug, Default)]
pub struct List {
    pub items: Vec<(Command, ChainOp)>,
}

/// One command of a list.
#[derive(Clone, Debug)]
pub enum Command {
    /// A chain segment: words, pipes, redirects and `&`. Aliases and the
    /// pipeline structure are applied when it runs (D10, `parse_pipeline`).
    Simple(Vec<Token>),
    /// POSIX pipeline negation (`! command`, issue #34): inverts exit status
    /// (`0` <-> `1`, non-zero -> `0`) on normal completion.
    Not(Box<Command>),
    /// `if` and every `elif` arm as (condition, body), then `else`.
    If {
        arms: Vec<(List, List)>,
        else_body: Option<List>,
    },
    While {
        cond: List,
        body: List,
    },
    /// `items` are main's: the raw item text split on blanks (§12.2).
    For {
        var: String,
        items: Vec<String>,
        /// Original list words, used only to refuse unsupported braced
        /// parameters (#35). The items themselves keep their raw text.
        list_words: Vec<super::lex::Word>,
        body: List,
    },
}

/// A control-flow syntax error: the line is rejected as a whole (rc 2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError {
    msg: String,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.msg)
    }
}

fn err<T>(msg: impl Into<String>) -> Result<T, ParseError> {
    Err(ParseError { msg: msg.into() })
}

const KEYWORDS: [&str; 10] = [
    "if", "then", "elif", "else", "fi", "while", "do", "done", "for", "!",
];

/// The keyword a token spells, if it is one unquoted literal segment equal
/// to a reserved word (CF4). Position is checked by the caller.
fn keyword(tok: &Token) -> Option<&'static str> {
    let Token::Word(w) = tok else { return None };
    let [
        Segment::Lit {
            text,
            q: Quoting::Unquoted,
        },
    ] = w.segments()
    else {
        return None;
    };
    KEYWORDS.iter().copied().find(|k| k == text)
}

fn is_name(s: &str) -> bool {
    let mut c = s.chars();
    c.next()
        .is_some_and(|f| f.is_ascii_alphabetic() || f == '_')
        && c.all(|x| x.is_ascii_alphanumeric() || x == '_')
}

/// Parse one lexed line. `src` is the line the tokens came from (their
/// spans index its characters); it is used only for `for` items.
///
/// The line is parsed strictly first. Only if that fails it is parsed once
/// more in legacy mode, which also accepts main's forms without `;`
/// (§12.2); if that fails too, the strict error is returned.
pub fn parse(tokens: &[Token], src: &str) -> Result<List, ParseError> {
    match Parser::new(tokens, src, false).top() {
        Ok(l) => Ok(l),
        Err(e) => Parser::new(tokens, src, true).top().map_err(|_| e),
    }
}

struct Parser<'a> {
    toks: &'a [Token],
    src: &'a str,
    pos: usize,
    depth: usize,
    legacy: bool,
}

impl<'a> Parser<'a> {
    fn new(toks: &'a [Token], src: &'a str, legacy: bool) -> Self {
        Parser {
            toks,
            src,
            pos: 0,
            depth: 0,
            legacy,
        }
    }

    fn peek(&self) -> Option<&'a Token> {
        self.toks.get(self.pos)
    }

    fn peek_kw(&self) -> Option<&'static str> {
        self.peek().and_then(keyword)
    }

    fn top(mut self) -> Result<List, ParseError> {
        let list = self.list(&[], false)?;
        match self.peek() {
            None => Ok(list),
            Some(t) => unexpected(t),
        }
    }

    /// A list up to one of `ends` in command position (not consumed) or the
    /// end of the line.
    ///
    /// When `allow_legacy_end` is true (in legacy mode, §12.2), only the first
    /// command of the list (no preceding `;`, `&&`, or `||`) may close at a
    /// legacy keyword without a separator (issue #40).
    fn list(&mut self, ends: &[&str], allow_legacy_end: bool) -> Result<List, ParseError> {
        let mut items = Vec::new();
        while let Some(t) = self.peek() {
            if keyword(t).is_some_and(|k| ends.contains(&k)) {
                break;
            }
            let can_legacy_close = self.legacy && allow_legacy_end && items.is_empty();
            let cmd = self.command(ends, can_legacy_close)?;
            let compound = is_compound(&cmd);
            let Some(t) = self.peek() else {
                items.push((cmd, ChainOp::None));
                break;
            };
            let op = match t.op_kind() {
                Some(OpKind::Semi) => ChainOp::Semicolon,
                Some(OpKind::AndIf) => ChainOp::And,
                Some(OpKind::OrIf) => ChainOp::Or,
                _ => {
                    // After a statement only a separator, the end or a
                    // closing keyword may follow (`fi fi`); a simple command
                    // stops before anything else only at a legacy closer.
                    if keyword(t).is_some_and(|k| ends.contains(&k)) {
                        items.push((cmd, ChainOp::None));
                        break;
                    }
                    if compound {
                        return err(format!(
                            "unsupported `{}` after a control-flow statement (redirects, pipes and `&` on statements are not supported)",
                            spelling(t)
                        ));
                    }
                    return unexpected(t);
                }
            };
            self.pos += 1;
            items.push((cmd, op));
        }
        Ok(List { items })
    }

    fn command(&mut self, ends: &[&str], legacy_end: bool) -> Result<Command, ParseError> {
        match self.peek_kw() {
            Some("!") => self.negated(ends, legacy_end, true),
            Some("if") => self.if_clause(),
            Some("while") => self.while_clause(),
            Some("for") => self.for_clause(),
            Some(k) => err(format!("unexpected `{k}`")),
            None => self.simple(ends, legacy_end),
        }
    }

    /// POSIX pipeline negation (`! command`). Rejects bare `!`, chained `! !`,
    /// `!` followed by a separator/pipe/background/closing keyword, or an empty
    /// command (rc 2, nothing runs).
    fn negated(
        &mut self,
        ends: &[&str],
        legacy_end: bool,
        allow_compound: bool,
    ) -> Result<Command, ParseError> {
        self.pos += 1;
        match self.peek() {
            None => err("expected command after `!`"),
            Some(t) if keyword(t) == Some("!") => err("unexpected `!` after `!`"),
            Some(t) if allow_compound && keyword(t) == Some("if") => {
                self.if_clause().map(|c| Command::Not(Box::new(c)))
            }
            Some(t) if allow_compound && keyword(t) == Some("while") => {
                self.while_clause().map(|c| Command::Not(Box::new(c)))
            }
            Some(t) if allow_compound && keyword(t) == Some("for") => {
                self.for_clause().map(|c| Command::Not(Box::new(c)))
            }
            Some(t) if keyword(t).is_some() => {
                err(format!("unexpected `{}` after `!`", spelling(t)))
            }
            Some(t)
                if t.op_kind()
                    .is_some_and(|k| k.is_chain() || matches!(k, OpKind::Pipe | OpKind::Background)) =>
            {
                err(format!("unexpected `{}` after `!`", spelling(t)))
            }
            Some(_) => {
                let inner = self.simple(ends, legacy_end)?;
                if matches!(&inner, Command::Simple(t) if t.is_empty()) {
                    return err("expected command after `!`");
                }
                if matches!(
                    &inner,
                    Command::Simple(t) if t.iter().any(|tok| tok.op_kind() == Some(OpKind::Background))
                ) {
                    return err("background `&` in negated pipeline is not supported");
                }
                Ok(Command::Not(Box::new(inner)))
            }
        }
    }

    /// One chain segment. When `legacy_end` is true, it also stops before a
    /// `do` that ends a single-command `while` condition, or before a closing
    /// `done`/`fi` that is the last token of the line.
    fn simple(&mut self, ends: &[&str], legacy_end: bool) -> Result<Command, ParseError> {
        let mut toks: Vec<Token> = Vec::new();
        while let Some(t) = self.peek() {
            if toks.last().and_then(Token::op_kind) == Some(OpKind::Pipe)
                && matches!(keyword(t), Some("if" | "while" | "for"))
            {
                return err("control-flow statements in a pipeline are not supported");
            }
            if toks.last().and_then(Token::op_kind) == Some(OpKind::Pipe)
                && keyword(t) == Some("!")
            {
                return err("unexpected `!` after `|`");
            }
            if t.op_kind().is_some_and(OpKind::is_chain) {
                break;
            }
            if legacy_end
                && !toks.is_empty()
                && keyword(t).is_some_and(|k| {
                    ends.contains(&k)
                        && (k == "do"
                            || (matches!(k, "done" | "fi") && self.pos + 1 == self.toks.len()))
                })
            {
                break;
            }
            toks.push(t.clone());
            self.pos += 1;
        }
        Ok(Command::Simple(toks))
    }

    /// Parse a single simple (or negated simple) command that closes at
    /// `end_kw` (the last token of the line) without `;`. Rejects chain
    /// operators (`;`, `&&`, `||`) and compound statements inside a legacy
    /// loop body (issue #40).
    fn legacy_body(&mut self, end_kw: &'static str, empty_msg: &str) -> Result<List, ParseError> {
        let cmd = match self.peek_kw() {
            Some("!") => self.negated(&[end_kw], true, false)?,
            Some(k) if k == end_kw => return err(empty_msg),
            Some(k) => return err(format!("unexpected `{k}`")),
            None => self.simple(&[end_kw], true)?,
        };
        if matches!(&cmd, Command::Simple(t) if t.is_empty()) {
            return err(empty_msg);
        }
        Ok(List {
            items: vec![(cmd, ChainOp::None)],
        })
    }

    fn enter(&mut self) -> Result<(), ParseError> {
        self.depth += 1;
        if self.depth > MAX_NESTING {
            return err(format!(
                "control-flow statements nested deeper than {MAX_NESTING}"
            ));
        }
        Ok(())
    }

    fn expect(&mut self, kw: &str, stmt: &str) -> Result<(), ParseError> {
        match self.peek() {
            Some(t) if keyword(t) == Some(kw) => {
                self.pos += 1;
                Ok(())
            }
            None => err(format!("unterminated `{stmt}` (missing `{kw}`)")),
            Some(t) => err(format!(
                "expected `{kw}` in `{stmt}`, found `{}`",
                spelling(t)
            )),
        }
    }

    fn if_clause(&mut self) -> Result<Command, ParseError> {
        self.enter()?;
        self.pos += 1;
        let mut arms = Vec::new();
        loop {
            let cond = self.list(&["then"], false)?;
            non_empty(&cond, "empty `if` condition")?;
            self.expect("then", "if")?;
            let body = self.list(&["elif", "else", "fi"], true)?;
            non_empty(&body, "empty `then` body")?;
            arms.push((cond, body));
            if self.peek_kw() == Some("elif") {
                self.pos += 1;
            } else {
                break;
            }
        }
        let else_body = if self.peek_kw() == Some("else") {
            self.pos += 1;
            let b = self.list(&["fi"], true)?;
            non_empty(&b, "empty `else` body")?;
            Some(b)
        } else {
            None
        };
        self.expect("fi", "if")?;
        self.depth -= 1;
        Ok(Command::If { arms, else_body })
    }

    fn while_clause(&mut self) -> Result<Command, ParseError> {
        self.enter()?;
        self.pos += 1;
        let cond = self.list(&["do"], true)?;
        // Main's message for `while  do … done` (cli test).
        non_empty(&cond, "while: empty condition")?;
        self.expect("do", "while")?;
        let legacy_do = self.legacy
            && matches!(
                cond.items.as_slice(),
                [(cmd, ChainOp::None)] if !is_compound(cmd)
            );
        let body = if legacy_do {
            self.legacy_body("done", "empty loop body")?
        } else {
            let b = self.list(&["done"], false)?;
            non_empty(&b, "empty loop body")?;
            b
        };
        self.expect("done", "while")?;
        self.depth -= 1;
        Ok(Command::While { cond, body })
    }

    fn for_clause(&mut self) -> Result<Command, ParseError> {
        self.enter()?;
        self.pos += 1;
        let var = match self.peek() {
            Some(Token::Word(w)) if keyword(&Token::Word(w.clone())).is_none() => {
                match w.literal_text() {
                    Some(n) if is_name(&n) && !w.has_quoted() => n,
                    _ => return err("for: bad variable name"),
                }
            }
            _ => return err("for: missing variable name"),
        };
        self.pos += 1;
        match self.peek() {
            Some(Token::Word(w))
                if !w.has_quoted() && w.literal_text().as_deref() == Some("in") =>
            {
                self.pos += 1;
            }
            _ => return err("for: expected `in`"),
        }
        let first = self.pos;
        loop {
            match self.peek() {
                None => return err("unterminated `for` (missing `do`)"),
                Some(t) if t.op_kind() == Some(OpKind::Semi) => {
                    let items = self.items(first, self.pos);
                    let list_words = self.list_words(first, self.pos);
                    self.pos += 1;
                    self.expect("do", "for")?;
                    return self.for_body(var, items, list_words, false);
                }
                Some(t) if self.legacy && keyword(t) == Some("do") => {
                    let items = self.items(first, self.pos);
                    let list_words = self.list_words(first, self.pos);
                    self.pos += 1;
                    return self.for_body(var, items, list_words, true);
                }
                Some(Token::Word(_)) => self.pos += 1,
                Some(t) => {
                    return err(format!(
                        "for: unexpected `{}` in the item list",
                        spelling(t)
                    ));
                }
            }
        }
    }

    fn for_body(
        &mut self,
        var: String,
        items: Vec<String>,
        list_words: Vec<super::lex::Word>,
        legacy_clause: bool,
    ) -> Result<Command, ParseError> {
        let body = if legacy_clause {
            self.legacy_body("done", "empty loop body")?
        } else {
            let b = self.list(&["done"], false)?;
            non_empty(&b, "empty loop body")?;
            b
        };
        self.expect("done", "for")?;
        self.depth -= 1;
        Ok(Command::For {
            var,
            items,
            list_words,
            body,
        })
    }

    fn list_words(&self, a: usize, b: usize) -> Vec<super::lex::Word> {
        self.toks
            .get(a..b)
            .unwrap_or(&[])
            .iter()
            .filter_map(|t| match t {
                Token::Word(w) => Some(w.clone()),
                Token::Op(_) => None,
            })
            .collect()
    }

    /// Main's item semantics: the raw text of tokens `a..b`, split on blanks.
    fn items(&self, a: usize, b: usize) -> Vec<String> {
        let (Some(first), Some(last)) = (
            self.toks.get(a),
            b.checked_sub(1).and_then(|i| self.toks.get(i)),
        ) else {
            return Vec::new();
        };
        if b <= a {
            return Vec::new();
        }
        let (start, end) = (first.span().0, last.span().1);
        let raw: String = self
            .src
            .chars()
            .skip(start)
            .take(end.saturating_sub(start))
            .collect();
        raw.split_whitespace().map(str::to_string).collect()
    }
}

fn spelling(t: &Token) -> String {
    match t {
        Token::Op(o) => o.kind().spelling().to_string(),
        Token::Word(w) => w.source_text(),
    }
}

fn is_compound(cmd: &Command) -> bool {
    match cmd {
        Command::Simple(_) => false,
        Command::Not(inner) => is_compound(inner),
        Command::If { .. } | Command::While { .. } | Command::For { .. } => true,
    }
}

fn unexpected<T>(t: &Token) -> Result<T, ParseError> {
    err(format!("unexpected `{}`", spelling(t)))
}

/// A condition or body must contain a command (not only empty segments).
fn non_empty(l: &List, msg: &str) -> Result<(), ParseError> {
    let any = l
        .items
        .iter()
        .any(|(c, _)| !matches!(c, Command::Simple(t) if t.is_empty()));
    if any { Ok(()) } else { err(msg) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::lex;

    fn p(s: &str) -> Result<List, ParseError> {
        parse(&lex(s).unwrap(), s)
    }

    fn show_cmd(c: &Command) -> String {
        match c {
            Command::Simple(t) => format!(
                "S({})",
                t.iter().map(spelling).collect::<Vec<_>>().join(" ")
            ),
            Command::Not(inner) => format!("Not({})", show_cmd(inner)),
            Command::If { arms, else_body } => {
                let mut s = String::from("If[");
                for (c, b) in arms {
                    s += &format!("({}?{})", show(c), show(b));
                }
                if let Some(e) = else_body {
                    s += &format!("else {}", show(e));
                }
                s + "]"
            }
            Command::While { cond, body } => {
                format!("While[{}?{}]", show(cond), show(body))
            }
            Command::For {
                var, items, body, ..
            } => {
                format!("For[{var} in {}: {}]", items.join(","), show(body))
            }
        }
    }

    /// A compact rendering of the AST: S(words) for simple commands.
    fn show(l: &List) -> String {
        l.items
            .iter()
            .map(|(c, op)| {
                let c = show_cmd(c);
                let op = match op {
                    ChainOp::Semicolon => ";",
                    ChainOp::And => "&&",
                    ChainOp::Or => "||",
                    ChainOp::None => "",
                };
                format!("{c}{op}")
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn ok(s: &str) -> String {
        show(&p(s).unwrap_or_else(|e| panic!("{s}: {e}")))
    }

    fn bad(s: &str) -> String {
        p(s).map(|l| show(&l)).expect_err(s).to_string()
    }

    #[test]
    fn flat_lines_match_the_chain_split() {
        assert_eq!(ok("a; b && c || d"), "S(a); S(b)&& S(c)|| S(d)");
        assert_eq!(ok("a | b > f; ; c &"), "S(a | b > f); S(); S(c &)");
        assert_eq!(ok(""), "");
    }

    /// On lines without statements the parser gives exactly PR-A's flat
    /// chain split (§12.1: AndOr is the flat chain).
    #[test]
    fn flat_lines_equal_split_chain() {
        for s in [
            "a; b && c || d",
            "a && && b",
            ";;; a ; ; b ;",
            "a | b > f 2>&1 && c &; d",
            "echo 'if' \"fi\" $X; done=1 x",
            "",
            "&& a",
        ] {
            let toks = lex(s).unwrap();
            let want: Vec<(Vec<Token>, ChainOp)> = crate::syntax::parse::split_chain(toks.clone());
            let got: Vec<(Vec<Token>, ChainOp)> = parse(&toks, s)
                .unwrap()
                .items
                .into_iter()
                .map(|(c, op)| match c {
                    Command::Simple(t) => (t, op),
                    other => panic!("{s}: {other:?}"),
                })
                .collect();
            assert_eq!(got, want, "{s}");
        }
    }

    #[test]
    fn parses_for_while_if() {
        assert_eq!(
            ok("for i in 1 2 3; do echo $i; done"),
            "For[i in 1,2,3: S(echo $i);]"
        );
        assert_eq!(ok("while test; do echo; done"), "While[S(test);?S(echo);]");
        assert_eq!(ok("if c; then x; fi"), "If[(S(c);?S(x);)]");
        assert_eq!(
            ok("if c; then x; else y; fi"),
            "If[(S(c);?S(x);)else S(y);]"
        );
    }

    /// R3-B1: an inner `else` belongs to the inner `if`.
    #[test]
    fn nested_else_pairs_with_the_innermost_if() {
        assert_eq!(
            ok("if /bin/false; then if /bin/true; then A; else rm -f x; fi; fi"),
            "If[(S(/bin/false);?If[(S(/bin/true);?S(A);)else S(rm -f x);];)]"
        );
        assert_eq!(
            ok("if a; then if b; then c; fi fi"),
            "If[(S(a);?If[(S(b);?S(c);)])]"
        );
        assert_eq!(
            ok("for j in 1; do if a; then for i in 2; do b; done; else c; fi; done"),
            "For[j in 1: If[(S(a);?For[i in 2: S(b);];)else S(c);];]"
        );
    }

    #[test]
    fn elif_arms() {
        assert_eq!(
            ok("if a; then b; elif c; then d; elif e; then f; else g; fi"),
            "If[(S(a);?S(b);)(S(c);?S(d);)(S(e);?S(f);)else S(g);]"
        );
    }

    #[test]
    fn keywords_only_in_command_position_and_unquoted() {
        assert_eq!(ok("echo if then fi done"), "S(echo if then fi done)");
        assert_eq!(ok("if a; then echo fi; fi"), "If[(S(a);?S(echo fi);)]");
        assert_eq!(ok("'if' a; \\fi; \"done\""), "S(if a); S(fi); S(done)");
        assert_eq!(ok("$X a; ${Y}"), "S($X a); S(${Y})");
    }

    #[test]
    fn statements_anywhere_in_a_line() {
        assert_eq!(
            ok("echo a; for i in 1; do b; done && echo ok; c"),
            "S(echo a); For[i in 1: S(b);]&& S(echo ok); S(c)"
        );
        assert_eq!(ok("true; if a; then b; fi"), "S(true); If[(S(a);?S(b);)]");
    }

    #[test]
    fn for_items_are_mains_raw_split() {
        assert_eq!(
            ok("for f in \"a b\" c $X; do echo; done"),
            "For[f in \"a,b\",c,$X: S(echo);]"
        );
        assert_eq!(ok("for f in; do echo; done"), "For[f in : S(echo);]");
    }

    #[test]
    fn legacy_forms_without_semicolons() {
        assert_eq!(
            ok("for i in a b do echo $i done"),
            "For[i in a,b: S(echo $i)]"
        );
        assert_eq!(ok("while c do x done"), "While[S(c)?S(x)]");
        assert_eq!(ok("if c; then x fi"), "If[(S(c);?S(x))]");
        assert_eq!(ok("if c; then x; else y fi"), "If[(S(c);?S(x);)else S(y)]");
        assert_eq!(ok("for i in a do echo done done"), "For[i in a: S(echo done)]");
        assert_eq!(ok("for i in a do ! false done"), "For[i in a: Not(S(false))]");
        assert_eq!(ok("! for i in a do echo $i done"), "Not(For[i in a: S(echo $i)])");
        // A strictly valid line is never reparsed: `do` here is an argument.
        assert_eq!(ok("while echo do; do x; done"), "While[S(echo do);?S(x);]");
    }

    #[test]
    fn legacy_forms_reject_inner_chain_ops_mixed_delimiters_and_nesting() {
        for s in [
            // Issue #40 exact repro & variants
            "for i in a.txt do echo $i; rm -f $i done",
            "for i in a.txt b.txt do echo $i; rm -f $i done",
            "for i in a.txt do echo $i && rm -f $i done",
            "for i in a.txt do echo $i || rm -f $i done",
            "for i in a.txt do echo $i; rm -f $i; done",
            "for i in a.txt; do echo $i; rm -f $i done",
            "for i in a.txt do echo $i; done",
            "for i in a.txt; do echo $i done",
            "for i in a.txt do ; echo $i done",
            // while variants
            "while c do a; b done",
            "while c do a && b done",
            "while c do a || b done",
            "while a; b do c done",
            "while a && b do c done",
            "while a || b do c done",
            "while c; do a; b done",
            "while c do a; b; done",
            "while c; do a done",
            "while c do a; done",
            // if variants
            "if c; then a; b fi",
            "if c; then a && b fi",
            "if c; then a || b fi",
            "if c; then a; else b; d fi",
            "if c; then a; elif d; then e; f fi",
            "if c; then ; a fi",
            // nested / compound inside legacy loop body
            "for i in a do if c; then x; fi done",
            "for i in a do ! if c; then x; fi done",
            "for i in a do for j in b; do x; done done",
            "while c do if a; then b; fi done",
            // negated legacy errors stay syntax errors
            "! for i in a.txt do echo $i; rm -f $i done",
            "! while c do a; b done",
            "! if c; then a; b fi",
        ] {
            assert!(p(s).is_err(), "expected syntax error for: {s}");
        }
    }

    #[test]
    fn errors_run_nothing() {
        for (s, m) in [
            ("if a; then b", "unterminated `if`"),
            ("if a; then b; else c", "unterminated `if`"),
            ("while a; do b", "unterminated `while`"),
            ("for i in a; do b", "unterminated `for`"),
            ("echo a; fi", "unexpected `fi`"),
            ("then x", "unexpected `then`"),
            ("if a; fi", "unexpected `fi`"),
            ("while  do echo x done", "while: empty condition"),
            ("if; then x; fi", "empty `if` condition"),
            ("if a; then; fi", "empty `then` body"),
            ("for 1x in a; do b; done", "bad variable name"),
            ("for i a; do b; done", "expected `in`"),
            ("for i in a > b; do c; done", "unexpected `>`"),
            (
                "for i in 1; do b; done > f",
                "after a control-flow statement",
            ),
            ("if a; then b; fi | cat", "after a control-flow statement"),
            ("if a; then b; fi x", "after a control-flow statement"),
            (
                "ls | while a; do b; done",
                "in a pipeline are not supported",
            ),
        ] {
            let e = bad(s);
            assert!(e.contains(m), "{s}: {e}");
        }
    }

    /// Ported from main's `scripting.rs` parser tests.
    #[test]
    fn ported_scripting_cases() {
        assert!(bad("for x in").contains("unterminated `for`"));
        // Not a `for` (the keyword is the whole word); a stray `do` in
        // command position is then a syntax error (main ran `do` as a command).
        assert!(bad("forx in 1; do y; done").contains("unexpected `do`"));
    }

    #[test]
    #[ignore = "Known limitation (EC-Quote): for items should respect quotes; \
                'for f in \"a b\" c' must yield items [\"a b\", \"c\"]."]
    fn for_items_respect_quotes() {
        assert_eq!(
            ok("for f in \"a b\" c; do echo; done"),
            "For[f in a b,c: S(echo);]"
        );
    }

    #[test]
    #[ignore = "Known limitation (IN1): if should accept ' then ' like for/while accept ' do '."]
    fn if_accepts_bare_then() {
        assert!(p("if c then x fi").is_ok());
    }

    /// CF2: random soups of keywords, words and operators always give a
    /// list or an error (no panic), deterministically.
    #[test]
    fn bang_negation_parses_and_rejects_invalid_forms() {
        assert_eq!(ok("! /bin/false"), "Not(S(/bin/false))");
        assert_eq!(ok("! a | b"), "Not(S(a | b))");
        assert_eq!(ok("! a && b || ! c"), "Not(S(a))&& S(b)|| Not(S(c))");
        assert_eq!(
            ok("if ! a; then b; elif ! c; then d; else e; fi"),
            "If[(Not(S(a));?S(b);)(Not(S(c));?S(d);)else S(e);]"
        );
        assert_eq!(ok("while ! a; do b; done"), "While[Not(S(a));?S(b);]");
        assert_eq!(ok("! if a; then b; fi"), "Not(If[(S(a);?S(b);)])");
        assert_eq!(ok("! while a; do b; done"), "Not(While[S(a);?S(b);])");
        assert_eq!(ok("! for i in 1; do b; done"), "Not(For[i in 1: S(b);])");
        // Legacy forms without semicolons
        assert_eq!(ok("if ! a; then b fi"), "If[(Not(S(a));?S(b))]");
        assert_eq!(ok("while ! a do b done"), "While[Not(S(a))?S(b)]");
        // Non-keyword ! positions
        assert_eq!(ok("'!' a"), "S(! a)");
        assert_eq!(ok(r#""!" a"#), "S(! a)");
        assert_eq!(ok(r"\! a"), "S(! a)");
        assert_eq!(ok("!a"), "S(!a)");
        assert_eq!(ok("echo !"), "S(echo !)");
        assert_eq!(ok("test ! -f x"), "S(test ! -f x)");
        assert_eq!(ok("[ ! -f x ]"), "S([ ! -f x ])");
        assert_eq!(ok("for i in !; do echo $i; done"), "For[i in !: S(echo $i);]");
        // Quoted & inside ! is an ordinary word, not background
        assert_eq!(ok("! echo '&'"), "Not(S(echo &))");
        // Plain background command without ! stays accepted
        assert_eq!(ok("a &"), "S(a &)");
        // Syntax errors
        for s in [
            "!",
            "!; a",
            "! && a",
            "! || a",
            "! | a",
            "! &",
            "! ! a",
            "! ! ! a",
            "if !; then a; fi",
            "if ! then a; fi",
            "while !; do a; done",
            "while ! do a; done",
            "a | ! b",
            "a | !",
            "! if a; then b; fi > f",
            "for ! in a; do b; done",
            "! a &",
            "! a | b &",
            "if ! a &; then b; else c; fi",
            "! a & | b",
            "! a & b",
        ] {
            assert!(p(s).is_err(), "expected syntax error for: {s}");
        }
    }

    #[test]
    fn keyword_soups_never_panic() {
        const V: [&str; 21] = [
            "if", "then", "elif", "else", "fi", "while", "do", "done", "for", "in", "i", ";", "&&",
            "||", "|", ">", "f", "'fi'", "$X", "&", "!",
        ];
        let mut x: u64 = 0x5eed;
        for _ in 0..3000 {
            let mut s = String::new();
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            for _ in 0..(x % 40) {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                s += V[(x % V.len() as u64) as usize];
                s += " ";
            }
            let toks = lex(&s).unwrap();
            let a = parse(&toks, &s).map(|l| show(&l));
            assert_eq!(a, parse(&toks, &s).map(|l| show(&l)), "{s}");
        }
    }

    #[test]
    fn nesting_is_bounded() {
        let nest = |n: usize| format!("{}x{}", "if a; then ".repeat(n), "; fi".repeat(n));
        assert!(p(&nest(MAX_NESTING)).is_ok());
        assert!(bad(&nest(MAX_NESTING + 1)).contains("nested deeper than 64"));
        assert!(bad(&nest(3000)).contains("nested deeper than 64"));
    }
}
