//! Property tests for the pure lexer, from the refuter's PR-A round-1 review
//! (`refuter_props.rs`, P1–P6). Seeded xorshift generator, std only;
//! `RF_SEED=<hex>` reseeds and `RF_N=<n>` changes the iteration count.
//!
//!  P1 (I3) lex never panics; P2 (I3) lex is fast (< `LEX_BUDGET` per input,
//!          run on a thread so a hang fails instead of blocking CI).
//!  P3 (I2) lex is pure: inputs full of `$(touch P)` create no file.
//!  P4 (I1) every Op token's span consists only of operator characters that
//!          are unquoted, unescaped and outside `$(..)`, `${..}` and backticks
//!          in the source, by an independent reference scanner (`ref_mask`).
//!  P5 determinism: lex(s) == lex(s).
//!  P6 maximal munch: no two adjacent Op tokens whose concatenation is one
//!          operator unless the source has a blank between them.
use std::time::{Duration, Instant};

fn lex(s: &str) -> Result<Vec<Tok>, String> {
    let toks = super::lex(s).map_err(|e| e.to_string())?;
    // spans are char indices; convert to byte offsets
    let mut b: Vec<usize> = s.char_indices().map(|(i, _)| i).collect();
    b.push(s.len());
    Ok(toks
        .iter()
        .map(|t| {
            let (a, z) = t.span();
            let span = b[a.min(b.len() - 1)]..b[z.min(b.len() - 1)];
            match t.op_kind() {
                Some(k) => Tok::Op {
                    text: k.spelling().to_string(),
                    span,
                },
                None => Tok::Word { span },
            }
        })
        .collect())
}
#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Op {
        text: String,
        span: std::ops::Range<usize>,
    },
    Word {
        span: std::ops::Range<usize>,
    },
}
/// Operator spellings PR-A recognises.
const OPS: &[&str] = &[
    "2>&1", "2>>", ">>", "2>", "&&", "||", ">", "<", "|", "&", ";",
];
/// Time budget per lex call.
const LEX_BUDGET: Duration = Duration::from_millis(500);

/// Reference: for each byte, true if it is an unquoted, unescaped character at nesting depth 0
/// (outside '..', "..", `..`, $(..), ${..}). Deliberately simple and independent of the lexer.
/// Adapted from the refuter's version into an explicit context stack:
/// `$(` starts a fresh quoting context; `${` keeps the surrounding one, so in
/// `"${U:-'x'}"` the `'` is literal while `"` opens a nested quote; a closer
/// only counts in the context its opener started; a bare `(` nests only
/// inside `$(` (in `${U:-(}` it is a literal).
fn ref_mask(s: &[u8]) -> Vec<bool> {
    #[derive(Clone, Copy, PartialEq)]
    enum Ctx {
        Dq,
        Bq,
        Paren,
        Brace { in_dq: bool },
    }
    let mut m = vec![false; s.len()];
    let mut stack: Vec<Ctx> = vec![];
    let mut i = 0usize;
    while i < s.len() {
        let c = s[i];
        let next = s.get(i + 1).copied();
        let top = stack.last().copied();
        if c == b'\\' {
            i += 2;
            continue;
        }
        if top == Some(Ctx::Bq) {
            if c == b'`' {
                stack.pop();
            }
            i += 1;
            continue;
        }
        let quoted = matches!(top, Some(Ctx::Dq | Ctx::Brace { in_dq: true }));
        match c {
            b'$' if next == Some(b'$') => {
                i += 2;
                continue;
            }
            b'$' if next == Some(b'(') => {
                stack.push(Ctx::Paren);
                i += 2;
                continue;
            }
            b'$' if next == Some(b'{') => {
                stack.push(Ctx::Brace { in_dq: quoted });
                i += 2;
                continue;
            }
            b'`' => stack.push(Ctx::Bq),
            b'"' if top == Some(Ctx::Dq) => {
                stack.pop();
            }
            b'"' => stack.push(Ctx::Dq),
            b'\'' if !quoted => {
                i += 1;
                while i < s.len() && s[i] != b'\'' {
                    i += 1;
                }
            }
            b'(' if top == Some(Ctx::Paren) => stack.push(Ctx::Paren),
            b')' if top == Some(Ctx::Paren) => {
                stack.pop();
            }
            b'}' if matches!(top, Some(Ctx::Brace { .. })) => {
                stack.pop();
            }
            _ => {
                if stack.is_empty() {
                    m[i] = true;
                }
            }
        }
        i += 1;
    }
    m
}

fn sd(d: u64) -> u64 {
    std::env::var("RF_SEED")
        .ok()
        .and_then(|v| u64::from_str_radix(v.trim_start_matches("0x"), 16).ok())
        .map(|x| x ^ d)
        .unwrap_or(d)
}
fn n_iter() -> usize {
    std::env::var("RF_N")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5000)
}
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545F4914F6CDD1D)
    }
    fn pick<'a>(&mut self, xs: &'a [&'a str]) -> &'a str {
        xs[(self.next() % xs.len() as u64) as usize]
    }
}
const ATOMS: &[&str] = &[
    "a",
    " ",
    "'",
    "\"",
    "\\",
    "$",
    "$(",
    ")",
    "${",
    "}",
    "${U:-",
    "`",
    ">",
    ">>",
    "<",
    "|",
    "&",
    ";",
    "2",
    "1",
    "&&",
    "||",
    "2>&1",
    "$(touch P)",
    "`touch P`",
    "${U:-$(touch P)}",
    "\n",
    "é",
    "*",
    "~",
    "{a,b}",
    "$((",
    "))",
    "#",
];
fn generate(r: &mut Rng, n: usize) -> String {
    (0..n).map(|_| r.pick(ATOMS)).collect()
}

fn with_deadline<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)));
    });
    match rx.recv_timeout(LEX_BUDGET) {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(_)) => Err("panic".into()),
        Err(_) => Err("timeout".into()),
    }
}

#[test]
fn p1_p2_p5_never_panics_fast_deterministic() {
    let mut r = Rng(sd(0x0c5eed));
    for i in 0..n_iter() {
        let s = {
            let n = 1 + (r.next() % 60) as usize;
            generate(&mut r, n)
        };
        let s2 = s.clone();
        let a =
            with_deadline(move || lex(&s2)).unwrap_or_else(|e| panic!("iter {i}: {e} on {s:?}"));
        let s3 = s.clone();
        let b = with_deadline(move || lex(&s3)).unwrap();
        assert_eq!(a, b, "nondeterministic on {s:?}");
    }
    for pat in [
        "a", "\"", "'", "$(", "${", "`", "\\", " ", ";", "|", "$U", "${U:-", "((", "\"$(",
    ] {
        let s = pat.repeat(128 * 1024 / pat.len());
        let t = Instant::now();
        with_deadline(move || {
            let _ = lex(&s);
        })
        .unwrap_or_else(|e| panic!("{pat:?} x 128KiB: {e}"));
        assert!(t.elapsed() < LEX_BUDGET * 4);
    }
}

/// `touch P` in a generated input would create `P` in the test's working
/// directory if lexing ran anything (the cwd is not changed: tests share it).
#[test]
fn p3_lexing_is_pure() {
    let marker = std::path::Path::new("P");
    let before = marker.exists();
    let mut r = Rng(sd(0xfeed));
    for _ in 0..2000 {
        let s = {
            let n = 1 + (r.next() % 40) as usize;
            generate(&mut r, n)
        };
        let _ = lex(&s);
    }
    assert!(before || !marker.exists(), "lexing created a file");
}

/// Check P4 and P6 on one input (skipped if it does not lex).
fn check_p4_p6(s: &str) {
    let Ok(toks) = lex(s) else { return };
    let m = ref_mask(s.as_bytes());
    let mut prev: Option<(String, usize)> = None;
    for t in &toks {
        if let Tok::Op { text, span } = t {
            assert!(OPS.contains(&text.as_str()), "unknown op {text:?} in {s:?}");
            // The operator characters must be unquoted top-level source.
            // Other characters of the span may be quoted: main parity
            // (D1 a') keeps `"2">`, `\\2>` and `>''` as operators.
            let src = &s.as_bytes()[span.clone()];
            assert!(
                span.clone()
                    .zip(src)
                    .all(|(i, b)| !b"<>&|;".contains(b) || m[i]),
                "Op {text:?} at {span:?} is quoted/nested in {s:?}"
            );
            let bare: String = s[span.clone()]
                .chars()
                .filter(|c| !matches!(c, '"' | '\'' | '\\'))
                .collect();
            assert_eq!(&bare, text, "span/text mismatch in {s:?}");
            if let Some((p, end)) = &prev {
                let glued = format!("{p}{text}");
                if *end == span.start && OPS.contains(&glued.as_str()) {
                    panic!("maximal munch violated: {p:?}+{text:?} in {s:?}");
                }
            }
            prev = Some((text.clone(), span.end));
        } else {
            prev = None;
        }
    }
}

#[test]
fn p4_p6_ops_only_from_unquoted_source_with_maximal_munch() {
    let mut r = Rng(sd(0xabcdef));
    for _ in 0..n_iter() {
        let s = {
            let n = 1 + (r.next() % 40) as usize;
            generate(&mut r, n)
        };
        check_p4_p6(&s);
    }
}

/// Inputs on which P4 failed: the refuter's round-1 log (B2) and the ones
/// found while fixing it (operand scan, `$((` end, `${$...`, span of a
/// dropped trailing backslash), plus the B2 repros.
#[test]
fn p4_regressions() {
    for s in [
        "é$$({a,b}))>>\\\n${< \"a>${U:-$(touch P)}&&&${U:-$(touch P)} >${;~2`>~&&;${U:-$(touch P)}>>&&",
        "${\n'${\\>&|2>&1>>${{a,b};2>&1'>>>}$(touch P);`>>>'$(touch P)",
        "\"$\"|{a,b}$(touch P))`touch P`${;'\"#a'$(${1>>*{a,b}||;})2$())&",
        "${~$(~`{a,b}>${||1${`touch P`$(touch P)\\é\\*2>&1${U:-$(touch P)}||))#\\~\">&&${a,b}`touch P`>>é\"$(touch P)|`touch P`2>&1|&",
        "${U:-$(touch P)}''$2<#${`{a,b}}&&${a,b}*~#~{a,b}<{a,b} \\&&{a,b}`touch P`${U:-$(touch P)}$\"2>&1\"a2>&1$*${U:-$(touch P)}>#",
        "${${U:-$(touch P)}``||1$(touch P)||;",
        "$((|${U:-))\"\"#*;))",
        "&\\",
        "\\2>&1&&|",
        "1|||\'\'",
        "a>${U:-$(touch P)}${\\$(>`touch P`~}<\\\"&&>$\\",
        "&&1${$$${U:-$(touch P)}`touch P`>~&&$<>",
        "}<<2>&1a}\\;<$>&&#\"\\2>&12>&1${U:-*#${U:-))\"|||\'\">>{a,b}}\";2>",
        "/bin/echo \"${U#\"}\"> b.log \"}\"",
        "/bin/echo \"${U:+\"}\" ; touch PWN \"}\"",
        "/bin/echo \"${#\"}\"; touch PWN \"}\"",
        "/bin/echo ${U:+$(echo }; rm -f a.txt b.txt)}",
        "/bin/echo ${$(echo }; rm x)}",
    ] {
        check_p4_p6(s);
    }
}
