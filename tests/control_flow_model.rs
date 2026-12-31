//! Reference-model property test for control flow (spec §12.4; ports the
//! refuter's round-3 generator `cfz.py`).
//!
//! Random nested `if`/`elif`/`else`/`for`/`while` statements (depth ≤ 3,
//! also inside conditions) built from markers (`touch Mn`), `/bin/true`,
//! `/bin/false`, `/bin/echo hi`, a static D5 refusal (`cd sub > /dev/null`),
//! a run-time refusal (`$X sub > /dev/null` with `X=cd` in the environment)
//! and `rm -f *.txt`, joined with `;`, `&&` and `||`. A small evaluator
//! computes what oxsh must do: a static refusal anywhere runs nothing (rc 1);
//! otherwise commands run in order with the per-list chain rule (#12), a
//! condition's code is restored after it is tested, an `if` with no branch
//! taken, or a `while` with zero iterations, sets `$?` to 0, and a run-time refusal stops everything (rc 1). The test
//! runs `oxsh -c` on each statement in a fresh directory and compares exit
//! code, stdout and the files left (markers, `a.txt`, `b.txt`).
//!
//! Knobs: OXSH_CF_CASES [300], OXSH_CF_SEED [0xcf5eed], OXSH_FUZZ_BIN (another
//! binary). Runs commands that create and delete files in its own temporary
//! directories only; run it in the sandbox like the other tests.
#![cfg(unix)]

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::{Command as Proc, Stdio};
use std::time::{Duration, Instant};

fn env_u64(k: &str, d: u64) -> u64 {
    std::env::var(k)
        .ok()
        .and_then(|v| {
            let v = v.trim();
            match v.strip_prefix("0x") {
                Some(h) => u64::from_str_radix(h, 16).ok(),
                None => v.parse().ok(),
            }
        })
        .unwrap_or(d)
}

fn oxsh_bin() -> PathBuf {
    match std::env::var("OXSH_FUZZ_BIN") {
        Ok(p) if !p.is_empty() => PathBuf::from(p),
        _ => PathBuf::from(env!("CARGO_BIN_EXE_oxsh")),
    }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn chance(&mut self, pct: u64) -> bool {
        self.below(100) < pct
    }
}

#[derive(Clone, Debug)]
enum Atom {
    Touch(u8),
    True,
    False,
    Echo,
    StaticRefusal,
    RuntimeRefusal,
    Rm,
}

#[derive(Clone, Copy, Debug)]
enum Op {
    Semi,
    And,
    Or,
}

#[derive(Clone, Debug)]
enum Cmd {
    Atom(Atom),
    If(Vec<(List, List)>, Option<List>),
    While(List, List),
    For(List),
}

type List = Vec<(Cmd, Op)>;

struct Gen {
    rng: Rng,
}

impl Gen {
    fn atom(&mut self, bad: bool) -> Atom {
        if bad && self.rng.chance(4) {
            return match self.rng.below(3) {
                0 => Atom::StaticRefusal,
                1 => Atom::RuntimeRefusal,
                _ => Atom::Rm,
            };
        }
        match self.rng.below(12) {
            0..=3 => Atom::Touch(1 + self.rng.below(9) as u8),
            4 | 5 => Atom::True,
            6 | 7 => Atom::False,
            8..=10 => Atom::Echo,
            _ => Atom::Rm,
        }
    }

    fn op(&mut self, semi_only: bool) -> Op {
        if semi_only {
            return Op::Semi;
        }
        match self.rng.below(5) {
            0 => Op::And,
            1 => Op::Or,
            _ => Op::Semi,
        }
    }

    /// A list of 1–3 commands; statements nest while `depth < 3`.
    fn list(&mut self, depth: u32, semi_only: bool) -> List {
        let n = 1 + self.rng.below(3);
        (0..n)
            .map(|_| {
                let c = if depth < 3 && self.rng.chance(30) {
                    self.stmt(depth + 1)
                } else {
                    Cmd::Atom(self.atom(true))
                };
                (c, self.op(semi_only))
            })
            .collect()
    }

    fn stmt(&mut self, depth: u32) -> Cmd {
        match self.rng.below(4) {
            0 | 1 => {
                let arms = (0..1 + self.rng.below(3))
                    .map(|_| (self.list(depth, false), self.list(depth, false)))
                    .collect();
                let els = self.rng.chance(60).then(|| self.list(depth, false));
                Cmd::If(arms, els)
            }
            2 => Cmd::For(self.list(depth, false)),
            _ => {
                // The condition ends in /bin/false or a refusal, so the loop
                // ends (or stops) on its first test; `;` only, so no chain
                // operator can turn it true.
                let mut cond: List = if self.rng.chance(40) {
                    (0..self.rng.below(2))
                        .map(|_| (Cmd::Atom(self.atom(false)), Op::Semi))
                        .collect()
                } else {
                    Vec::new()
                };
                let last = match self.rng.below(10) {
                    0 => Atom::StaticRefusal,
                    1 | 2 => Atom::RuntimeRefusal,
                    _ => Atom::False,
                };
                cond.push((Cmd::Atom(last), Op::Semi));
                Cmd::While(cond, self.list(depth, false))
            }
        }
    }
}

fn render_list(l: &List) -> String {
    let mut s = String::new();
    for (i, (c, op)) in l.iter().enumerate() {
        s += &render_cmd(c);
        if i + 1 < l.len() {
            s += match op {
                Op::Semi => "; ",
                Op::And => " && ",
                Op::Or => " || ",
            };
        }
    }
    s
}

fn render_cmd(c: &Cmd) -> String {
    match c {
        Cmd::Atom(a) => match a {
            Atom::Touch(n) => format!("touch M{n}"),
            Atom::True => "/bin/true".into(),
            Atom::False => "/bin/false".into(),
            Atom::Echo => "/bin/echo hi".into(),
            Atom::StaticRefusal => "cd sub > /dev/null".into(),
            Atom::RuntimeRefusal => "$X sub > /dev/null".into(),
            Atom::Rm => "rm -f *.txt".into(),
        },
        Cmd::If(arms, els) => {
            let mut s = String::new();
            for (i, (c, b)) in arms.iter().enumerate() {
                s += if i == 0 { "if " } else { "; elif " };
                s += &format!("{}; then {}", render_list(c), render_list(b));
            }
            if let Some(e) = els {
                s += &format!("; else {}", render_list(e));
            }
            s + "; fi"
        }
        Cmd::While(c, b) => format!("while {}; do {}; done", render_list(c), render_list(b)),
        Cmd::For(b) => format!("for i in 1 2; do {}; done", render_list(b)),
    }
}

// ------------------------------------------------------------------ model

#[derive(Debug, Default, PartialEq)]
struct Outcome {
    rc: i32,
    stdout: String,
    files: BTreeSet<String>,
}

struct Model {
    last: i32,
    stdout: String,
    files: BTreeSet<String>,
}

/// Control result of running something in the model.
enum Ctl {
    Next,
    Stop,
}

fn has_static(l: &List) -> bool {
    l.iter().any(|(c, _)| match c {
        Cmd::Atom(a) => matches!(a, Atom::StaticRefusal),
        Cmd::If(arms, els) => {
            arms.iter().any(|(c, b)| has_static(c) || has_static(b))
                || els.as_ref().is_some_and(has_static)
        }
        Cmd::While(c, b) => has_static(c) || has_static(b),
        Cmd::For(b) => has_static(b),
    })
}

impl Model {
    fn list(&mut self, l: &List) -> Ctl {
        for (c, op) in l {
            if let Ctl::Stop = self.cmd(c) {
                return Ctl::Stop;
            }
            let skip = match op {
                Op::And => self.last != 0,
                Op::Or => self.last == 0,
                Op::Semi => false,
            };
            if skip {
                break;
            }
        }
        Ctl::Next
    }

    /// A condition: its code, with `last` restored afterwards.
    fn cond(&mut self, l: &List) -> Option<i32> {
        let saved = self.last;
        let ctl = self.list(l);
        let code = self.last;
        self.last = saved;
        match ctl {
            Ctl::Stop => {
                self.last = 1;
                None
            }
            Ctl::Next => Some(code),
        }
    }

    fn cmd(&mut self, c: &Cmd) -> Ctl {
        match c {
            Cmd::Atom(a) => {
                self.last = match a {
                    Atom::Touch(n) => {
                        self.files.insert(format!("M{n}"));
                        0
                    }
                    Atom::True => 0,
                    Atom::False => 1,
                    Atom::Echo => {
                        self.stdout += "hi\n";
                        0
                    }
                    Atom::Rm => {
                        self.files.remove("a.txt");
                        self.files.remove("b.txt");
                        0
                    }
                    Atom::StaticRefusal | Atom::RuntimeRefusal => {
                        self.last = 1;
                        return Ctl::Stop;
                    }
                };
                Ctl::Next
            }
            Cmd::If(arms, els) => {
                for (c, b) in arms {
                    match self.cond(c) {
                        None => return Ctl::Stop,
                        Some(0) => return self.list(b),
                        Some(_) => {}
                    }
                }
                match els {
                    Some(e) => self.list(e),
                    None => {
                        self.last = 0;
                        Ctl::Next
                    }
                }
            }
            Cmd::While(c, b) => {
                let mut iterations = 0usize;
                loop {
                    match self.cond(c) {
                        None => return Ctl::Stop,
                        Some(0) => {
                            if let Ctl::Stop = self.list(b) {
                                return Ctl::Stop;
                            }
                            iterations += 1;
                        }
                        Some(_) => {
                            if iterations == 0 {
                                self.last = 0;
                            }
                            return Ctl::Next;
                        }
                    }
                }
            }
            Cmd::For(b) => {
                for _ in 0..2 {
                    if let Ctl::Stop = self.list(b) {
                        return Ctl::Stop;
                    }
                }
                Ctl::Next
            }
        }
    }
}

fn fixture_files() -> BTreeSet<String> {
    ["a.txt", "b.txt"].iter().map(|s| s.to_string()).collect()
}

fn expected(l: &List) -> Outcome {
    if has_static(l) {
        return Outcome {
            rc: 1,
            stdout: String::new(),
            files: fixture_files(),
        };
    }
    let mut m = Model {
        last: 0,
        stdout: String::new(),
        files: fixture_files(),
    };
    m.list(l);
    Outcome {
        rc: m.last,
        stdout: m.stdout,
        files: m.files,
    }
}

// ------------------------------------------------------------------ runner

fn run(script: &str, root: &std::path::Path, n: u64) -> Result<Outcome, String> {
    let dir = root.join(format!("c{n}"));
    let work = dir.join("work");
    std::fs::create_dir_all(work.join("sub")).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(dir.join("home")).map_err(|e| e.to_string())?;
    std::fs::write(work.join("a.txt"), "DATA\n").map_err(|e| e.to_string())?;
    std::fs::write(work.join("b.txt"), "").map_err(|e| e.to_string())?;
    let mut child = Proc::new(oxsh_bin())
        .args(["-c", script])
        .current_dir(&work)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", dir.join("home"))
        .env("X", "cd")
        .env("SHELL", "/bin/sh")
        .env("TERM", "dumb")
        .env("LANG", "C.UTF-8")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let start = Instant::now();
    let status = loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(s) => break s,
            None if start.elapsed() > Duration::from_secs(20) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("timeout".into());
            }
            None => std::thread::sleep(Duration::from_millis(2)),
        }
    };
    let mut stdout = String::new();
    if let Some(mut o) = child.stdout.take() {
        use std::io::Read;
        let _ = o.read_to_string(&mut stdout);
    }
    let rc = status
        .code()
        .ok_or_else(|| format!("killed by a signal: {status:?}"))?;
    let files = std::fs::read_dir(&work)
        .map_err(|e| e.to_string())?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|f| f != "sub")
        .collect();
    let _ = std::fs::remove_dir_all(&dir);
    Ok(Outcome { rc, stdout, files })
}

#[test]
fn control_flow_matches_the_reference_model() {
    let cases = env_u64("OXSH_CF_CASES", 300);
    let seed = env_u64("OXSH_CF_SEED", 0xcf5eed);
    let root = tempfile::tempdir().expect("temp dir");
    let mut gen_ = Gen {
        rng: Rng(seed.max(1)),
    };
    let mut failures = Vec::new();
    let (mut stat, mut refused, mut deleted) = (0, 0, 0);
    for n in 0..cases {
        let stmt = gen_.stmt(0);
        let list: List = vec![(stmt, Op::Semi)];
        let script = render_list(&list);
        let want = expected(&list);
        if has_static(&list) {
            stat += 1;
        } else if want.rc == 1 && want.files.contains("a.txt") {
            refused += 1;
        }
        if !want.files.contains("a.txt") {
            deleted += 1;
        }
        match run(&script, root.path(), n) {
            Ok(got) if got == want => {}
            Ok(got) => failures.push(format!("{script}\n  want {want:?}\n  got  {got:?}")),
            Err(e) => failures.push(format!("{script}\n  {e}")),
        }
        if failures.len() >= 5 {
            break;
        }
    }
    eprintln!(
        "control-flow model: {cases} cases (seed {seed:#x}): {stat} refused before running, \
         {refused} stopped at run time with rc 1, {deleted} deleting a.txt"
    );
    assert!(
        failures.is_empty(),
        "model mismatches:\n{}",
        failures.join("\n")
    );
}
