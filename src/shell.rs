use crate::expand::{self, BraceBudget, ExpandCtx, ExpandError, Field, Interrupted, RedirectTarget};
use crate::syntax::parse::{self as sparse, Arg, ChainOp, Item, RedirKind, Stage, StageItem};
use crate::syntax::{self, OpKind, Token, cf};
use crate::{builtins, config::Config, context, executor, parser, prompt::OxshPrompt, scripting, structured};
use reedline::{Reedline, Signal};
use std::collections::HashMap;
use std::time::Instant;

// Maximum entries to keep in the back/next directory history
const DIR_HISTORY_MAX: usize = 256;

/// Suggest a correction for a mistyped command using Damerau-Levenshtein distance.
/// Returns the best match if close enough (distance <= 2).
/// Uses only in-memory data — no filesystem scan on the hot path.
fn suggest_correction(cmd: &str, known_commands: &[String]) -> Option<String> {
    if cmd.len() < 2 || cmd.contains('/') {
        return None;
    }

    let threshold = if cmd.len() <= 3 { 1 } else { 2 };
    let mut best: Option<(&str, usize)> = None;

    // Iterate by reference — no per-candidate allocation; only the winner is owned.
    let all = builtins::BUILTIN_NAMES
        .iter()
        .copied()
        .chain(structured::STRUCTURED_COMMANDS.iter().copied())
        .chain(known_commands.iter().map(|s| s.as_str()));

    for name in all {
        let dist = strsim::damerau_levenshtein(cmd, name);
        if dist > 0 && dist <= threshold {
            let is_better = best.is_none_or(|(_, d)| dist < d);
            if is_better {
                let stop_early = dist == 1;
                best = Some((name, dist));
                if stop_early {
                    break;
                }
            }
        }
    }

    best.map(|(name, _)| name.to_string())
}

/// The shell side of word expansion (see `expand`).
struct ShellCtx<'a> {
    vars: &'a scripting::ShellVars,
    glob: bool,
    /// Status of the last command substitution run through this context
    /// (`None` if none ran), for a command that expands to nothing (#34).
    last_cmdsub: std::cell::Cell<Option<i32>>,
}

impl ShellCtx<'_> {
    fn new(vars: &scripting::ShellVars, glob: bool) -> ShellCtx<'_> {
        ShellCtx {
            vars,
            glob,
            last_cmdsub: std::cell::Cell::new(None),
        }
    }
}

impl ExpandCtx for ShellCtx<'_> {
    fn var(&self, name: &str, braced: bool) -> Option<String> {
        if braced {
            // `${name}` looks the name up as written, as main did.
            return self.vars.resolve(name);
        }
        match name {
            "?" => Some(self.vars.resolve("?").unwrap_or_else(|| "0".into())),
            "$" => Some(std::process::id().to_string()),
            "!" => {
                let pid = executor::LAST_BG_PID.load(std::sync::atomic::Ordering::Relaxed);
                Some(if pid > 0 {
                    pid.to_string()
                } else {
                    String::new()
                })
            }
            "#" => Some(self.vars.resolve("#").unwrap_or_else(|| "0".into())),
            "@" | "*" => self.vars.resolve("@"),
            "0" => Some(self.vars.resolve("0").unwrap_or_else(|| "oxsh".into())),
            _ => self.vars.resolve(name),
        }
    }

    fn run_cmdsub(&mut self, src: &str) -> Result<String, Interrupted> {
        let (out, status) = run_cmdsub(src)?;
        self.last_cmdsub.set(Some(status));
        Ok(out)
    }

    fn home(&self) -> Option<String> {
        let h = shellexpand::tilde("~").to_string();
        if h == "~" { None } else { Some(h) }
    }

    fn glob_enabled(&self) -> bool {
        self.glob
    }
}

/// Run a command substitution with `$SHELL -c` (fallback `sh`), as main did,
/// and return its stdout without trailing newlines. A Ctrl-C before or
/// during the child is reported as `Interrupted` (I4, D12).
fn run_cmdsub(src: &str) -> Result<(String, i32), Interrupted> {
    if executor::was_interrupted() {
        return Err(Interrupted);
    }
    let cmd = src.trim();
    if cmd.is_empty() {
        return Ok((String::new(), 0));
    }
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "sh".to_string());
    // The substitution text is data for `-c`. When it starts with `-`, end
    // the options first (`-c -- TEXT`; bash, dash, zsh and oxsh all take it),
    // so `$(--version)` or `$(-x)` is a command that is not found, never an
    // option of the shell (#38).
    let mut shell_cmd = std::process::Command::new(&shell);
    shell_cmd.arg("-c");
    if cmd.starts_with('-') {
        shell_cmd.arg("--");
    }
    let out = shell_cmd
        .arg(cmd)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .output();
    if executor::was_interrupted() {
        return Err(Interrupted);
    }
    match out {
        Ok(o) => {
            let status = cmdsub_status(&o.status);
            Ok((
                String::from_utf8_lossy(&o.stdout)
                    .trim_end_matches('\n')
                    .to_string(),
                status,
            ))
        }
        Err(e) => {
            eprintln!("oxsh: $({cmd}): {e}");
            Ok((String::new(), 127))
        }
    }
}

/// Exit status of a command substitution: the child's code, or 128+N when it
/// was killed by signal N (same convention as `executor`).
fn cmdsub_status(status: &std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return 128 + sig;
        }
    }
    1
}

/// What to do after a chain segment.
enum Flow {
    Next,
    /// `exit`: `last_exit_code` holds the encoded exit signal.
    Exit,
    /// Ctrl-C during expansion: abandon the rest of the line with `$?=130`.
    Abort,
    /// A refused command (D5, D-BR, D-AR, #35, alias error, negated `&`, loop
    /// cap): abandon the rest of the line, keeping `$?`.
    Stop,
}

/// Does this segment have a pipe or redirect operator (not `;`/`&&`/`||`/`&`)?
fn has_pipe_or_redirect(items: &[Item]) -> bool {
    items.iter().any(|i| {
        i.tok
            .op_kind()
            .is_some_and(|k| !k.is_chain() && k != OpKind::Background)
    })
}

/// Does this segment contain an unquoted background `&` operator?
fn has_background(items: &[Item]) -> bool {
    items
        .iter()
        .any(|i| i.tok.op_kind() == Some(OpKind::Background))
}

/// D5 over the whole parsed line, before anything on it runs (§12.3): every
/// simple command in every condition, branch (taken or not), `elif`, `else`
/// and loop body, at every depth. Returns the refused builtin's name.
fn d5_in_list(list: &cf::List, aliases: &HashMap<String, String>) -> Option<String> {
    list.items.iter().find_map(|(c, _)| d5_in_command(c, aliases))
}

fn d5_in_command(cmd: &cf::Command, aliases: &HashMap<String, String>) -> Option<String> {
    match cmd {
        cf::Command::Simple(toks) => d5_in_simple(toks, aliases),
        cf::Command::Not(inner) => d5_in_command(inner, aliases),
        cf::Command::If { arms, else_body } => arms
            .iter()
            .find_map(|(c, b)| d5_in_list(c, aliases).or_else(|| d5_in_list(b, aliases)))
            .or_else(|| else_body.as_ref().and_then(|e| d5_in_list(e, aliases))),
        cf::Command::While { cond, body } => {
            d5_in_list(cond, aliases).or_else(|| d5_in_list(body, aliases))
        }
        cf::Command::For { body, .. } => d5_in_list(body, aliases),
    }
}

/// Number of leading `NAME=value` words that are environment prefixes of a
/// simple command: every leading assignment except a final one, which is the
/// command itself (`A=1 B=2` assigns `B`).
fn leading_assignment_prefixes(items: &[Item]) -> usize {
    items
        .iter()
        .take(items.len().saturating_sub(1))
        .take_while(|item| matches!(&item.tok, Token::Word(w) if w.assignment().is_some()))
        .count()
}

/// D5 for one simple command: its literal command word (after the
/// env-prefix assignments and alias resolution with the aliases defined now)
/// is a builtin, and it has a pipe or redirect operator.
fn d5_in_simple(toks: &[Token], aliases: &HashMap<String, String>) -> Option<String> {
    let mut items: Vec<Item> = toks
        .iter()
        .cloned()
        .map(|tok| Item {
            tok,
            from_alias: false,
        })
        .collect();
    items.drain(..leading_assignment_prefixes(&items));
    // Alias errors are reported when the command runs.
    let items = resolve_alias_items(items, aliases).ok()?;
    if !has_pipe_or_redirect(&items) {
        return None;
    }
    if let Some(Item {
        tok: Token::Word(w),
        ..
    }) = items.first()
        && let Some(name) = w.literal_text()
        && builtins::BUILTIN_NAMES.contains(&name.as_str())
    {
        return Some(name);
    }
    None
}

/// Expand one argument position. D1(b) cut words and unquoted alias-body
/// words that expand to a single empty field produce no field (main parity,
/// see the empty-argument table in docs/design/expansion.md).
fn expand_arg(
    a: &Arg,
    ctx: &mut dyn ExpandCtx,
    budget: &mut BraceBudget,
) -> Result<Vec<Field>, ExpandError> {
    match a {
        Arg::OpText(k) => Ok(vec![Field::op_text(*k)]),
        Arg::Word { word, from_alias } => {
            let f = expand::expand_word_in(word, ctx, budget)?;
            let single_empty = f.len() == 1 && f.first().is_some_and(|x| x.as_str().is_empty());
            if single_empty && (word.is_cut() || (*from_alias && !word.has_quoted())) {
                return Ok(Vec::new());
            }
            Ok(f)
        }
    }
}

fn check_stage_params(stages: &[Stage], ctx: &dyn ExpandCtx) -> Result<(), ExpandError> {
    for st in stages {
        for item in &st.items {
            let arg = match item {
                StageItem::Arg(a) | StageItem::Redirect { target: a, .. } => a,
                StageItem::MergeStderr => continue,
            };
            if let Arg::Word { word, .. } = arg {
                expand::check_params(word.segments(), ctx)?;
            }
        }
    }
    Ok(())
}

/// Before an env-prefix is evaluated: if the following command contains a
/// parameter error that the prefix cannot change (it is not inside a lazy
/// default), refuse now. Defaults are checked later, with the prefix applied.
fn definite_param_error(segs: &[syntax::lex::Segment]) -> Option<ExpandError> {
    segs.iter().find_map(|seg| match seg {
        syntax::lex::Segment::Param {
            name, braced, raw, ..
        } => expand::check_param(*braced, name, raw).err(),
        _ => None,
    })
}

/// Expand a stage into an executor command, in source order.
fn build_command(
    st: &Stage,
    ctx: &mut dyn ExpandCtx,
    budget: &mut BraceBudget,
) -> Result<parser::Command, ExpandError> {
    let mut cmd = parser::Command {
        args: Vec::new(),
        stdin_redirect: None,
        stdout_redirect: None,
        stderr_redirect: None,
        merge_stderr: false,
        background: st.background,
    };
    for item in &st.items {
        match item {
            StageItem::Arg(a) => cmd
                .args
                .extend(expand_arg(a, ctx, budget)?.into_iter().map(Field::into_string)),
            StageItem::MergeStderr => cmd.merge_stderr = true,
            StageItem::Redirect { kind, target } => {
                let t = RedirectTarget::from_fields(expand_arg(target, ctx, budget)?)?.into_string();
                match kind {
                    RedirKind::In => cmd.stdin_redirect = Some(t),
                    RedirKind::Out => cmd.stdout_redirect = Some(parser::Redirect::Truncate(t)),
                    RedirKind::Append => cmd.stdout_redirect = Some(parser::Redirect::Append(t)),
                    RedirKind::Err => cmd.stderr_redirect = Some(parser::Redirect::Truncate(t)),
                    RedirKind::ErrAppend => cmd.stderr_redirect = Some(parser::Redirect::Append(t)),
                }
            }
        }
    }
    Ok(cmd)
}

/// Commands for `on_startup` lines and the `clear` alias (D-START): lexed by
/// the PR-A lexer, words used as literal source text, no expansion, no
/// aliases, and `;`/`&&`/`||` kept as literal words, as on main.
pub fn literal_commands(line: &str) -> Result<Vec<parser::Command>, syntax::SyntaxError> {
    let items = syntax::lex(line)?
        .into_iter()
        .map(|tok| Item {
            tok,
            from_alias: false,
        })
        .collect();
    let lit = |a: &Arg| match a {
        Arg::OpText(k) => k.spelling().to_string(),
        Arg::Word { word, .. } => word.source_text(),
    };
    Ok(sparse::parse_pipeline(items)
        .iter()
        .map(|st| {
            let mut cmd = parser::Command {
                args: Vec::new(),
                stdin_redirect: None,
                stdout_redirect: None,
                stderr_redirect: None,
                merge_stderr: false,
                background: st.background,
            };
            for item in &st.items {
                match item {
                    StageItem::Arg(a) => cmd.args.push(lit(a)),
                    StageItem::MergeStderr => cmd.merge_stderr = true,
                    StageItem::Redirect { kind, target } => {
                        let t = lit(target);
                        match kind {
                            RedirKind::In => cmd.stdin_redirect = Some(t),
                            RedirKind::Out => {
                                cmd.stdout_redirect = Some(parser::Redirect::Truncate(t))
                            }
                            RedirKind::Append => {
                                cmd.stdout_redirect = Some(parser::Redirect::Append(t))
                            }
                            RedirKind::Err => {
                                cmd.stderr_redirect = Some(parser::Redirect::Truncate(t))
                            }
                            RedirKind::ErrAppend => {
                                cmd.stderr_redirect = Some(parser::Redirect::Append(t))
                            }
                        }
                    }
                }
            }
            cmd
        })
        .collect())
}

/// Why alias resolution failed: the message and the exit code.
type AliasError = (String, i32);

/// Replace an alias command word by its body's tokens (D10). The command
/// word must be literal text; the body is lexed now and expanded later, at
/// use. Self-reference expands once; mutual recursion stops at depth 16.
fn resolve_alias_items(
    mut items: Vec<Item>,
    aliases: &HashMap<String, String>,
) -> Result<Vec<Item>, AliasError> {
    for _ in 0..=16 {
        let Some(Item {
            tok: Token::Word(w),
            ..
        }) = items.first()
        else {
            break;
        };
        let Some(name) = w.literal_text() else { break };
        let Some(body) = aliases.get(&name) else {
            break;
        };
        let body_toks =
            syntax::lex(body).map_err(|e| (format!("oxsh: alias {name}: syntax error: {e}"), 2))?;
        if body_toks
            .iter()
            .any(|t| t.op_kind().is_some_and(OpKind::is_chain))
        {
            return Err((
                format!("oxsh: alias {name}: command lists in aliases are not supported yet"),
                1,
            ));
        }
        let self_ref = matches!(body_toks.first(), Some(Token::Word(b)) if b.literal_text().as_deref() == Some(name.as_str()));
        let mut new: Vec<Item> = body_toks
            .into_iter()
            .map(|tok| Item {
                tok,
                from_alias: true,
            })
            .collect();
        new.extend(items.into_iter().skip(1));
        items = new;
        if self_ref {
            break;
        }
    }
    Ok(items)
}

/// Returns true if `input` contains `!!` or `!$` outside of single or double quotes.
fn has_unquoted_bang(input: &str) -> bool {
    let mut in_single = false;
    let mut in_double = false;
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            b'\\' if !in_single => i += 1, // skip next byte
            b'!' if !in_single && !in_double
                && i + 1 < bytes.len()
                && (bytes[i + 1] == b'!' || bytes[i + 1] == b'$') =>
            {
                return true;
            }
            _ => {}
        }
        i += 1;
    }
    false
}

/// Expand `!!` and `!$` in `input`, but only at positions that are outside quotes.
fn expand_bang_history(input: &str, last_cmd: &str, last_arg: &str) -> String {
    let mut result = String::with_capacity(input.len() + last_cmd.len());
    let mut in_single = false;
    let mut in_double = false;
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' if !in_double => {
                in_single = !in_single;
                result.push('\'');
            }
            b'"' if !in_single => {
                in_double = !in_double;
                result.push('"');
            }
            b'\\' if !in_single => {
                result.push('\\');
                i += 1;
                if i < bytes.len() {
                    result.push(bytes[i] as char);
                }
            }
            b'!' if !in_single && !in_double && i + 1 < bytes.len() => {
                if bytes[i + 1] == b'!' {
                    result.push_str(last_cmd);
                    i += 2;
                    continue;
                } else if bytes[i + 1] == b'$' {
                    result.push_str(last_arg);
                    i += 2;
                    continue;
                } else {
                    result.push('!');
                }
            }
            c => result.push(c as char),
        }
        i += 1;
    }
    result
}

pub struct Shell {
    pub config: Config,
    line_editor: Reedline,
    aliases: HashMap<String, String>,
    shell_vars: scripting::ShellVars,
    last_exit_code: i32,
    cmd_duration_ms: u128,
    cached_context: context::ShellContext,
    last_cwd: Option<std::path::PathBuf>,
    dir_history: Vec<String>,
    dir_index: usize,
    last_command: String,
    /// Cached list of PATH commands for typo suggestions (populated by main via seed)
    known_commands: Vec<String>,
    /// Cached value of OXSH_MAX_ITERATIONS (P8: avoid env::var on every while-loop tick)
    max_iterations: usize,
}

/// Call `reedline::read_line`, catching only crossterm's zero-CPR panic and
/// suppressing its default panic message (other panics are reported normally).
fn read_line_catching_zero_cpr(
    editor: &mut Reedline,
    prompt: &OxshPrompt,
) -> std::thread::Result<std::io::Result<Signal>> {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(|info| {
        if !is_zero_cpr_panic(info.payload()) {
            eprintln!("{info}");
        }
    }));
    let read = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| editor.read_line(prompt)));
    std::panic::set_hook(previous);
    read
}

/// True for the crossterm panic caused by a CPR reply with row/column 0.
fn is_zero_cpr_panic(payload: &(dyn std::any::Any + Send)) -> bool {
    let msg = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str));
    msg == Some("attempt to subtract with overflow")
}

/// Which interactive reader produced a line (decides how history is recorded).
#[derive(Clone, Copy)]
enum HistoryMode {
    Reedline,
    Fallback,
}

/// Outcome of handling one interactive line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineOutcome {
    Continue,
    Interrupted,
    Exit,
}

impl Shell {
    pub fn new(config: Config, line_editor: Reedline) -> Self {
        let cwd = std::env::current_dir().ok();
        let cwd_str = cwd
            .as_ref()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        let dir_history = if cwd_str.is_empty() {
            vec![]
        } else {
            vec![cwd_str]
        };
        let max_iterations = std::env::var("OXSH_MAX_ITERATIONS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1_000_000);
        Self {
            aliases: config.aliases.clone(),
            config,
            line_editor,
            shell_vars: scripting::ShellVars::new(),
            last_exit_code: 0,
            cmd_duration_ms: 0,
            cached_context: context::ShellContext::detect(),
            last_cwd: cwd,
            dir_history,
            dir_index: 0,
            last_command: String::new(),
            known_commands: Vec::new(),
            max_iterations,
        }
    }

    /// Provide the shell with the pre-scanned list of PATH commands for typo suggestions.
    /// Called from main after the background PATH scan completes.
    pub fn seed_known_commands(&mut self, commands: Vec<String>) {
        self.known_commands = commands;
    }

    pub fn run(&mut self) -> i32 {
        use std::io::IsTerminal;

        // 0 ms fast path: `TERM=dumb` or non-terminal stdout never use
        // `reedline` (which would emit `ESC[6n]`). Other TTYs start in
        // `reedline` and downgrade permanently if it reports a CPR timeout.
        let mut basic_reader = if crate::cpr::start_in_basic_mode() {
            Some(crate::cpr::BasicLineReader::new(false))
        } else {
            None
        };

        'mainloop: loop {
            // Re-detect context only if CWD changed
            let current_cwd = std::env::current_dir().ok();
            if current_cwd != self.last_cwd {
                self.cached_context = context::ShellContext::detect();
                if let Some(ref cwd) = current_cwd {
                    let cwd_str = cwd.to_string_lossy().to_string();
                    if self
                        .dir_history
                        .get(self.dir_index)
                        .map(|s| s.as_str())
                        != Some(&cwd_str)
                    {
                        self.dir_history.truncate(self.dir_index + 1);
                        self.dir_history.push(cwd_str);
                        self.dir_index = self.dir_history.len() - 1;

                        // Cap directory history size
                        if self.dir_history.len() > DIR_HISTORY_MAX {
                            let excess = self.dir_history.len() - DIR_HISTORY_MAX;
                            self.dir_history.drain(..excess);
                            self.dir_index = self.dir_index.saturating_sub(excess);
                        }
                    }
                }
                self.last_cwd = current_cwd;
            }

            if let Some(ref mut basic) = basic_reader {
                match basic.read_line_stdio("oxsh> ") {
                    Ok(crate::cpr::BasicSignal::Line(line)) => {
                        match self.process_interactive_line(&line, HistoryMode::Fallback) {
                            LineOutcome::Exit => break 'mainloop,
                            LineOutcome::Interrupted => basic.discard_pending(),
                            LineOutcome::Continue => {}
                        }
                    }
                    Ok(crate::cpr::BasicSignal::CtrlC) => {
                        executor::clear_interrupted();
                        self.last_exit_code = 130;
                        self.cmd_duration_ms = 0;
                    }
                    Ok(crate::cpr::BasicSignal::Eof) => {
                        break 'mainloop;
                    }
                    Err(e) => {
                        eprintln!("oxsh: input error: {e}");
                        return 1;
                    }
                }
                continue;
            }

            // Consume any SIGINT that arrived after the previous line finished
            // (e.g. during history sync) and before reedline enters raw mode:
            // reflect `$? = 130` in the prompt and avoid spuriously cancelling
            // the next line the user submits.
            if executor::take_interrupted() {
                self.last_exit_code = 130;
                self.cmd_duration_ms = 0;
            }

            let prompt = OxshPrompt::with_context(
                self.last_exit_code,
                self.cmd_duration_ms,
                self.cached_context.clone(),
                &self.config.prompt,
            );

            // crossterm 0.29 panics ("attempt to subtract with overflow") when a
            // terminal answers `ESC[6n]` with row or column 0 (`ESC[0;0R`).
            // Treat that malformed answer like a missing one: restore cooked
            // mode and fall back instead of aborting the session.
            let read = read_line_catching_zero_cpr(&mut self.line_editor, &prompt);
            let read = match read {
                Ok(r) => r,
                Err(payload) if is_zero_cpr_panic(payload.as_ref()) => {
                    if std::io::stdin().is_terminal() {
                        let _ = crossterm::terminal::disable_raw_mode();
                        eprintln!(
                            "oxsh: terminal sent an invalid ESC[6n reply; switching to basic line editing"
                        );
                        executor::clear_interrupted();
                        basic_reader = Some(crate::cpr::BasicLineReader::new(true));
                        continue 'mainloop;
                    }
                    std::panic::resume_unwind(payload);
                }
                Err(payload) => std::panic::resume_unwind(payload),
            };
            match read {
                Ok(Signal::Success(line)) => {
                    if matches!(
                        self.process_interactive_line(&line, HistoryMode::Reedline),
                        LineOutcome::Exit
                    ) {
                        break 'mainloop;
                    }
                }
                Ok(Signal::CtrlC) => {
                    executor::clear_interrupted();
                    self.last_exit_code = 130;
                    self.cmd_duration_ms = 0;
                }
                Ok(Signal::CtrlD) => {
                    if let Err(e) = self.line_editor.sync_history() {
                        eprintln!("oxsh: history sync error: {e}");
                    }
                    break 'mainloop;
                }
                Ok(_) => {}
                Err(e) => {
                    if crate::cpr::is_cpr_error_message(&e.to_string())
                        && std::io::stdin().is_terminal()
                    {
                        eprintln!(
                            "oxsh: terminal did not answer ESC[6n]; switching to basic line editing"
                        );
                        // Arm one-shot removal of a late CPR reply at the start
                        // of the first fallback line.
                        executor::clear_interrupted();
                        basic_reader = Some(crate::cpr::BasicLineReader::new(true));
                        continue 'mainloop;
                    }
                    eprintln!("oxsh: input error: {e}");
                    return 1;
                }
            }
        }

        if builtins::is_exit_signal(self.last_exit_code) {
            builtins::exit_code_from_signal(self.last_exit_code)
        } else {
            self.last_exit_code
        }
    }

    /// Execute one interactive line (shared between reedline and basic fallback mode).
    ///
    /// Semantics for a Ctrl-C arriving after the reader returned `line`:
    /// - If SIGINT is already pending on entry, `line` is cancelled without
    ///   running, `$?` becomes 130, and the flag is consumed atomically so the
    ///   next prompt is not spuriously cancelled.
    /// - If SIGINT arrives during execution, `handle_input` aborts the rest of
    ///   the line and the exit `take_interrupted()` guarantees `$?` = 130 even
    ///   when a fast command exited 0 right as SIGINT arrived.
    fn process_interactive_line(&mut self, line: &str, history: HistoryMode) -> LineOutcome {
        if executor::take_interrupted() {
            self.last_exit_code = 130;
            self.cmd_duration_ms = 0;
            return LineOutcome::Interrupted;
        }

        let trimmed = line.trim();
        if trimmed.is_empty() {
            return LineOutcome::Continue;
        }

        // History expansion: !! and !$ — only outside quotes (L3).
        let input = if has_unquoted_bang(trimmed) {
            if self.last_command.is_empty() {
                eprintln!("oxsh: no previous command");
                if executor::take_interrupted() {
                    self.last_exit_code = 130;
                    self.cmd_duration_ms = 0;
                    return LineOutcome::Interrupted;
                }
                return LineOutcome::Continue;
            }
            let last_arg = self
                .last_command
                .split_whitespace()
                .last()
                .unwrap_or("")
                .to_string();
            expand_bang_history(trimmed, &self.last_command, &last_arg)
        } else {
            trimmed.to_string()
        };
        self.last_command = input.clone();

        // Do not clear `INTERRUPTED` before execution: any SIGINT arriving
        // after the entry check above must interrupt `handle_input` and leave
        // `$?` = 130.
        if self.handle_input(&input) {
            return LineOutcome::Exit;
        }
        // A Ctrl-C anywhere on the line (even one whose only effect was
        // killing a `$(...)` or arriving right as a fast command exited)
        // leaves `$?` = 130 and is consumed atomically.
        let interrupted = executor::take_interrupted();
        if interrupted {
            self.last_exit_code = 130;
        }

        match history {
            // `reedline` already saved the submitted line to its history.
            HistoryMode::Reedline => {
                if let Err(e) = self.line_editor.sync_history() {
                    eprintln!("oxsh: history sync error: {e}");
                }
            }
            // Fallback mode bypasses `reedline`, so record the line in the same
            // history backend (same file, same dedup/exclusion rules) and sync.
            HistoryMode::Fallback => {
                if !line.starts_with(' ') && !line.trim().is_empty() {
                    let item = reedline::HistoryItem::from_command_line(line);
                    let _ = self.line_editor.history_mut().save(item);
                }
                if let Err(e) = self.line_editor.sync_history() {
                    eprintln!("oxsh: history sync error: {e}");
                }
            }
        }
        if interrupted {
            LineOutcome::Interrupted
        } else {
            LineOutcome::Continue
        }
    }

    /// Process a single input line. Returns true if the shell should exit.
    fn handle_input(&mut self, input: &str) -> bool {
        // Explain mode: ?? command
        if let Some(rest) = input
            .strip_prefix("?? ")
            .or_else(|| input.strip_prefix("??"))
        {
            let cmd = rest
                .split_whitespace()
                .next()
                .unwrap_or(rest.trim());
            if !cmd.is_empty() {
                explain_command(cmd);
            }
            self.cmd_duration_ms = 0;
            return false;
        }

        // Handle clear
        if input == "clear" {
            crossterm::execute!(
                std::io::stdout(),
                crossterm::terminal::Clear(crossterm::terminal::ClearType::All),
                crossterm::cursor::MoveTo(0, 0)
            )
            .ok();
            if let Some(alias_cmd) = self.config.aliases.get("clear").cloned() {
                match literal_commands(&alias_cmd) {
                    Ok(pipeline) => self.last_exit_code = executor::execute_pipeline(pipeline),
                    Err(e) => {
                        eprintln!("oxsh: clear alias: syntax error: {e}");
                        self.last_exit_code = 2;
                    }
                }
            }
            self.cmd_duration_ms = 0;
            return false;
        }

        let start = Instant::now();
        let exit = self.run_line(input);
        if exit {
            let _ = self.line_editor.sync_history();
            return true;
        }
        self.cmd_duration_ms = start.elapsed().as_millis();
        false
    }

    /// Lex one line, split it into chain segments on operator tokens and run
    /// them. Returns true when the shell should exit (`last_exit_code` then
    /// holds the encoded exit signal).
    fn run_line(&mut self, input: &str) -> bool {
        let tokens = match syntax::lex(input) {
            Ok(t) => t,
            Err(e) => {
                // D7: the whole line is rejected; nothing runs (I2/I3).
                eprintln!("oxsh: syntax error: {e}");
                self.last_exit_code = 2;
                return false;
            }
        };
        // §12: the line is parsed whole; a control-flow syntax error (an
        // unterminated or mis-nested statement, too deep nesting) runs nothing.
        let list = match cf::parse(&tokens, input) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("oxsh: syntax error: {e}");
                self.last_exit_code = 2;
                return false;
            }
        };
        // D5 fails closed for the whole line, like a syntax error: a refused
        // builtin must not let other commands run in the wrong state (`cd sub
        // > /dev/null; rm …`), in any branch or body (§12.3).
        if let Some(name) = d5_in_list(&list, &self.aliases) {
            eprintln!(
                "oxsh: {name}: redirections and pipes are not supported for builtins yet (#11); nothing on the line was run"
            );
            self.last_exit_code = 1;
            return false;
        }
        matches!(self.run_list(&list), Flow::Exit)
    }

    /// Run a list with main's chain rule (#12). `Flow::Stop` (a refusal),
    /// `Exit` and `Abort` end the list and every enclosing statement.
    fn run_list(&mut self, list: &cf::List) -> Flow {
        for (cmd, op) in &list.items {
            // Ctrl-C abandons the rest of the command line, like other shells.
            if executor::was_interrupted() {
                self.last_exit_code = 130;
                return Flow::Abort;
            }
            if matches!(cmd, cf::Command::Simple(t) if t.is_empty()) {
                continue;
            }
            self.shell_vars.set("?", &self.last_exit_code.to_string());
            let flow = self.run_cf_command(cmd);
            match flow {
                Flow::Next => {}
                Flow::Abort => {
                    self.last_exit_code = 130;
                    return Flow::Abort;
                }
                other => return other,
            }
            if should_skip(*op, self.last_exit_code) {
                break;
            }
        }
        Flow::Next
    }

    /// Run a condition or body. Like main, the caller decides what to do
    /// with the returned code; `last_exit_code` is left as it was (only `$?`
    /// inside the list sees the inner codes).
    fn run_inner(&mut self, list: &cf::List) -> (i32, Flow) {
        let saved = self.last_exit_code;
        let flow = self.run_list(list);
        let code = self.last_exit_code;
        self.last_exit_code = saved;
        (code, flow)
    }

    /// After a condition ran: `Some(flow)` if the statement must end now.
    /// `exit` in a condition exits as on main; a refusal ends the statement
    /// preserving its refusal exit code (1 or 2) and is never a false
    /// condition (R2-B1); Ctrl-C is 130.
    fn cond_ended(&mut self, code: i32, flow: Flow) -> Option<Flow> {
        match flow {
            Flow::Exit => Some(Flow::Exit),
            Flow::Stop => {
                self.last_exit_code = code;
                Some(Flow::Stop)
            }
            Flow::Abort => {
                self.last_exit_code = 130;
                Some(Flow::Abort)
            }
            Flow::Next if executor::was_interrupted() => {
                self.last_exit_code = 130;
                Some(Flow::Abort)
            }
            Flow::Next => None,
        }
    }

    /// Run a body; its code becomes the statement's code.
    fn run_body(&mut self, body: &cf::List) -> Flow {
        let (code, flow) = self.run_inner(body);
        self.last_exit_code = code;
        if builtins::is_exit_signal(code) {
            return Flow::Exit;
        }
        match flow {
            Flow::Next if executor::was_interrupted() => {
                self.last_exit_code = 130;
                Flow::Abort
            }
            other => other,
        }
    }

    /// Run a simple command segment, with `negated` true when directly under
    /// `!` so post-alias background `&` is refused like parse-time `! cmd &`.
    fn run_simple(&mut self, toks: &[Token], negated: bool) -> Flow {
        let items = toks
            .iter()
            .cloned()
            .map(|tok| Item {
                tok,
                from_alias: false,
            })
            .collect();
        self.run_segment_prefixed(items, None, negated)
    }

    /// Run one command from a list, handling `!` pipeline negation (#34).
    fn run_cf_command(&mut self, cmd: &cf::Command) -> Flow {
        match cmd {
            cf::Command::Simple(toks) => self.run_simple(toks, false),
            cf::Command::Not(inner) => {
                let flow = match inner.as_ref() {
                    cf::Command::Simple(toks) => self.run_simple(toks, true),
                    other => self.run_cf_command(other),
                };
                match flow {
                    Flow::Next => {
                        if executor::was_interrupted() {
                            self.last_exit_code = 130;
                            return Flow::Abort;
                        }
                        self.last_exit_code = if self.last_exit_code == 0 { 1 } else { 0 };
                        Flow::Next
                    }
                    other => other,
                }
            }
            _ => self.run_statement(cmd),
        }
    }

    /// Run an `if`, `while` or `for` statement (§12.2).
    fn run_statement(&mut self, cmd: &cf::Command) -> Flow {
        match cmd {
            cf::Command::Simple(_) | cf::Command::Not(_) => Flow::Next,
            cf::Command::For {
                var,
                items,
                list_words,
                body,
            } => {
                let ctx = ShellCtx::new(&self.shell_vars, self.config.shell.glob);
                for w in list_words {
                    if let Err(e) = expand::check_params(w.segments(), &ctx) {
                        return self.expand_failed(e);
                    }
                }
                if items.is_empty() {
                    self.last_exit_code = 0;
                    return Flow::Next;
                }
                for item in items {
                    self.shell_vars.set(var, item);
                    let flow = self.run_body(body);
                    if !matches!(flow, Flow::Next) {
                        return flow;
                    }
                }
                Flow::Next
            }
            cf::Command::While { cond, body } => {
                let max_iter = self.max_iterations;
                let mut iterations = 0usize;
                loop {
                    let (cond_code, flow) = self.run_inner(cond);
                    if let Some(f) = self.cond_ended(cond_code, flow) {
                        return f;
                    }
                    if cond_code != 0 {
                        if iterations == 0 {
                            self.last_exit_code = 0;
                        }
                        return Flow::Next;
                    }
                    let flow = self.run_body(body);
                    if !matches!(flow, Flow::Next) {
                        return flow;
                    }
                    iterations += 1;
                    if iterations >= max_iter {
                        eprintln!(
                            "oxsh: while loop exceeded {max_iter} iterations (set OXSH_MAX_ITERATIONS to raise); the rest of the line was not run"
                        );
                        self.last_exit_code = 1;
                        return Flow::Stop;
                    }
                }
            }
            cf::Command::If { arms, else_body } => {
                for (cond, body) in arms {
                    let (cond_code, flow) = self.run_inner(cond);
                    if let Some(f) = self.cond_ended(cond_code, flow) {
                        return f;
                    }
                    if cond_code == 0 {
                        return self.run_body(body);
                    }
                }
                match else_body {
                    Some(e) => self.run_body(e),
                    None => {
                        self.last_exit_code = 0;
                        Flow::Next
                    }
                }
            }
        }
    }

    /// Run one chain segment: assignments and env-prefix (D11), aliases
    /// (D10), expansion, then builtin or pipeline dispatch. `prefix_cmdsub` is
    /// the status of the last command substitution in the assignment prefixes
    /// already expanded for this segment (`None` if none ran). `negated` is
    /// true when directly under `!`.
    fn run_segment_prefixed(
        &mut self,
        items: Vec<Item>,
        mut prefix_cmdsub: Option<i32>,
        negated: bool,
    ) -> Flow {
        if let Some(Item {
            tok: Token::Word(w),
            ..
        }) = items.first()
            && let Some((name, value)) = w.assignment()
        {
            let mut ctx = ShellCtx::new(&self.shell_vars, self.config.shell.glob);
            if items.len() > 1 {
                // Every leading prefix, not just the first, so that an alias
                // after `A=... B=...` is resolved before it is checked.
                let prefixes = leading_assignment_prefixes(&items);
                for item in &items[..prefixes] {
                    if let Token::Word(w) = &item.tok
                        && let Some(e) = definite_param_error(w.segments())
                    {
                        return self.expand_failed(e);
                    }
                }
                let rest: Vec<Item> = items[prefixes..].to_vec();
                let resolved = match resolve_alias_items(rest, &self.aliases) {
                    Ok(r) => r,
                    Err((msg, code)) => {
                        eprintln!("{msg}");
                        self.last_exit_code = code;
                        return Flow::Stop;
                    }
                };
                for item in &resolved {
                    if let Token::Word(w) = &item.tok
                        && let Some(e) = definite_param_error(w.segments())
                    {
                        return self.expand_failed(e);
                    }
                }
                // Post-alias `! ... &` refusal before any prefix substitution runs.
                if negated && has_background(&resolved) {
                    eprintln!(
                        "oxsh: syntax error: background `&` in negated pipeline is not supported; the rest of the line was not run"
                    );
                    self.last_exit_code = 2;
                    return Flow::Stop;
                }
                // D5 for a builtin that an alias defined earlier on the line
                // (or several prefixes) hid from the whole-line check.
                if has_pipe_or_redirect(&resolved)
                    && let Some(stage) = sparse::parse_pipeline(resolved).first()
                    // Only the first argument is the command word: a
                    // non-literal one ($CMD, ${...}, $(...), or an
                    // operator kept as text) must not be skipped in favour
                    // of a later literal argument.
                    && let Some(StageItem::Arg(Arg::Word { word, .. })) =
                        stage.items.iter().find(|it| matches!(it, StageItem::Arg(_)))
                    && let Some(name) = word.literal_text()
                    && builtins::BUILTIN_NAMES.contains(&name.as_str())
                {
                    eprintln!(
                        "oxsh: {name}: redirections and pipes are not supported for builtins yet (#11); the rest of the line was not run"
                    );
                    self.last_exit_code = 1;
                    return Flow::Stop;
                }
            }
            let val = match expand::expand_assignment_value(&value, &mut ctx) {
                Ok(v) => v,
                Err(e) => return self.expand_failed(e),
            };
            if let Some(st) = ctx.last_cmdsub.get() {
                prefix_cmdsub = Some(st);
            }
            if items.len() == 1 {
                // Pure assignment. An interrupted value never gets here (D12).
                self.shell_vars.set(&name, &val);
                self.last_exit_code = 0;
                return Flow::Next;
            }
            // `NAME=value cmd`: run the rest with NAME in its environment only.
            // SAFETY: the REPL runs on the main thread; the PATH scanner thread
            // was joined before the loop, and stdin-writer threads are joined
            // per command (M8), so nothing reads the environment concurrently.
            let prev = std::env::var(&name).ok();
            unsafe { std::env::set_var(&name, &val) };
            let flow = self.run_segment_prefixed(
                items.into_iter().skip(1).collect(),
                prefix_cmdsub,
                negated,
            );
            match prev {
                Some(v) => unsafe { std::env::set_var(&name, v) },
                None => unsafe { std::env::remove_var(&name) },
            }
            return flow;
        }

        let items = match resolve_alias_items(items, &self.aliases) {
            Ok(i) => i,
            Err((msg, code)) => {
                eprintln!("{msg}");
                self.last_exit_code = code;
                return Flow::Stop;
            }
        };
        if negated && has_background(&items) {
            eprintln!(
                "oxsh: syntax error: background `&` in negated pipeline is not supported; the rest of the line was not run"
            );
            self.last_exit_code = 2;
            return Flow::Stop;
        }
        // Any pipe or redirect operator token, even one left as a literal
        // argument because it has no target (D5 is lexical).
        let has_ops = has_pipe_or_redirect(&items);
        let stages = sparse::parse_pipeline(items);

        let mut cmds: Vec<parser::Command> = Vec::with_capacity(stages.len());
        let ctx_cmdsub;
        {
            let mut ctx = ShellCtx::new(&self.shell_vars, self.config.shell.glob);
            // #35: refuse unsupported parameters anywhere in the pipeline
            // before any of its command substitutions or redirections run.
            if let Err(e) = check_stage_params(&stages, &ctx) {
                return self.expand_failed(e);
            }
            // D-BR: one brace-output budget for the whole pipeline.
            let mut budget = BraceBudget::default();
            for st in &stages {
                match build_command(st, &mut ctx, &mut budget) {
                    Ok(c) => cmds.push(c),
                    Err(e) => return self.expand_failed(e),
                }
            }
            ctx_cmdsub = ctx.last_cmdsub.get();
        }
        if !has_ops && cmds.iter().all(|c| c.args.is_empty()) {
            // POSIX 2.9.1: a command with no command name takes the status of
            // the last command substitution performed while expanding it, or 0
            // if none ran. oxsh expands assignment prefixes before the command
            // words, but zsh and dash expand the words first and the prefixes
            // afterwards, so a substitution in a prefix is the last one there.
            // A background command reports the launch status 0 instead.
            let background = cmds.iter().any(|c| c.background);
            self.last_exit_code = if background {
                0
            } else {
                prefix_cmdsub.or(ctx_cmdsub).unwrap_or(0)
            };
            return Flow::Next;
        }

        let first = cmds
            .first()
            .and_then(|c| c.args.first())
            .cloned()
            .unwrap_or_default();
        // D5: builtins cannot honour redirects or pipes yet (#11). Literal
        // command words were refused before the line ran (d5_violation); this
        // catches a word that becomes a builtin only by expansion or by an
        // alias defined earlier on the line, and stops the rest of the line.
        if has_ops && builtins::BUILTIN_NAMES.contains(&first.as_str()) {
            eprintln!(
                "oxsh: {first}: redirections and pipes are not supported for builtins yet (#11); the rest of the line was not run"
            );
            self.last_exit_code = 1;
            return Flow::Stop;
        }

        if !has_ops && cmds.len() == 1 {
            let Some(cmd) = cmds.first() else {
                return Flow::Next;
            };
            // Auto-cd
            if self.config.shell.auto_cd
                && !cmd.background
                && cmd.args.len() == 1
                && parser::looks_like_directory(&first)
            {
                let cd_args = vec!["cd".into(), first.clone()];
                self.last_exit_code = builtins::try_builtin(&cd_args, &self.shell_vars).unwrap_or(0);
                return Flow::Next;
            }
            // Builtins see a trailing `&` as an argument, as on main.
            let mut tokens = cmd.args.clone();
            if cmd.background {
                tokens.push("&".into());
            }
            if !tokens.is_empty() && builtins::BUILTIN_NAMES.contains(&first.as_str()) {
                if let Some(code) = self.handle_stateful_builtin(&tokens) {
                    self.last_exit_code = code;
                    return Flow::Next;
                }
                if let Some(code) = builtins::try_builtin(&tokens, &self.shell_vars) {
                    self.last_exit_code = code;
                    if builtins::is_exit_signal(code) {
                        return Flow::Exit;
                    }
                    return Flow::Next;
                }
            }
        }

        self.last_exit_code = executor::execute_pipeline(cmds);

        // Typo correction: suggest if command not found
        if self.last_exit_code == 127
            && let Some(suggestion) = suggest_correction(&first, &self.known_commands)
        {
            let safe = context::sanitize_label(&suggestion);
            eprintln!("\x1b[33moxsh: did you mean \x1b[1m{safe}\x1b[22m?\x1b[0m");
        }
        Flow::Next
    }

    /// Report an expansion failure for the current segment.
    fn expand_failed(&mut self, e: ExpandError) -> Flow {
        match e {
            ExpandError::Interrupted => Flow::Abort,
            ExpandError::Ambiguous => {
                eprintln!("oxsh: ambiguous redirect");
                self.last_exit_code = 1;
                Flow::Next
            }
            ExpandError::BraceLimit => {
                eprintln!(
                    "oxsh: brace expansion would produce more than {} words or {} bytes, or nest deeper than {}; the command and the rest of the line were not run",
                    expand::MAX_BRACE_FIELDS,
                    expand::MAX_BRACE_BYTES,
                    expand::MAX_BRACE_DEPTH
                );
                self.last_exit_code = 1;
                Flow::Stop
            }
            ExpandError::ParamUnsupported(raw) => {
                eprintln!(
                    "oxsh: unsupported or malformed parameter expansion {}; the command and the rest of the line were not run",
                    expand::param_diagnostic(&raw)
                );
                self.last_exit_code = 1;
                Flow::Stop
            }
            ExpandError::ArithUnsupported => {
                eprintln!(
                    "oxsh: arithmetic expansion not supported yet; the command and the rest of the line were not run"
                );
                self.last_exit_code = 1;
                Flow::Stop
            }
        }
    }

    /// Handle builtins that need mutable access to shell state.
    fn handle_stateful_builtin(&mut self, tokens: &[String]) -> Option<i32> {
        match tokens[0].as_str() {
            "alias" => {
                if tokens.len() == 1 {
                    let mut sorted: Vec<_> = self.aliases.iter().collect();
                    sorted.sort_by_key(|(k, _)| k.as_str());
                    for (k, v) in sorted {
                        println!("alias {k}='{v}'");
                    }
                } else {
                    for arg in &tokens[1..] {
                        if let Some((name, value)) = arg.split_once('=') {
                            self.aliases.insert(name.into(), value.into());
                        } else if let Some(v) = self.aliases.get(arg.as_str()) {
                            println!("alias {arg}='{v}'");
                        } else {
                            eprintln!("alias: {arg}: not found");
                        }
                    }
                }
                Some(0)
            }
            "unalias" => {
                for arg in &tokens[1..] {
                    self.aliases.remove(arg.as_str());
                }
                Some(0)
            }
            "source" | "." | "reload" => {
                let path = if tokens.len() > 1 {
                    std::path::PathBuf::from(shellexpand::tilde(&tokens[1]).to_string())
                } else {
                    crate::config::config_path()
                };
                let new_config = Config::load_from(&path);
                new_config.apply_env();

                // Merge aliases: new config wins for existing keys,
                // but aliases set interactively that are NOT in the new config are kept.
                // Aliases that were in the old config but removed from the file are dropped.
                let old_config_keys: std::collections::HashSet<String> =
                    self.config.aliases.keys().cloned().collect();

                // Remove aliases that came from the old config (they may have been deleted)
                for key in &old_config_keys {
                    self.aliases.remove(key);
                }
                // Add all aliases from the new config
                for (k, v) in &new_config.aliases {
                    self.aliases.insert(k.clone(), v.clone());
                }

                self.config = new_config;
                Some(0)
            }
            "history" => {
                let hist_path = shellexpand::tilde(&self.config.history.file).to_string();
                if let Ok(content) = std::fs::read_to_string(&hist_path) {
                    for (i, line) in content.lines().enumerate() {
                        println!("{:5}  {}", i + 1, line);
                    }
                }
                Some(0)
            }
            "back" => {
                if self.dir_index > 0 {
                    self.dir_index -= 1;
                    let target = self.dir_history[self.dir_index].clone();
                    if std::env::set_current_dir(&target).is_err() {
                        eprintln!("back: {target}: directory not found");
                        self.dir_index += 1;
                        return Some(1);
                    }
                } else {
                    eprintln!("back: no previous directory");
                    return Some(1);
                }
                Some(0)
            }
            "next" => {
                if self.dir_index + 1 < self.dir_history.len() {
                    self.dir_index += 1;
                    let target = self.dir_history[self.dir_index].clone();
                    if std::env::set_current_dir(&target).is_err() {
                        eprintln!("next: {target}: directory not found");
                        self.dir_index -= 1;
                        return Some(1);
                    }
                } else {
                    eprintln!("next: no next directory");
                    return Some(1);
                }
                Some(0)
            }
            "read" => {
                // read [-p "prompt string"] VARNAME
                // Reads one line from stdin into VARNAME (default: REPLY)
                use std::io::Write;
                let mut prompt_str = String::new();
                let mut var_name = "REPLY";
                let mut idx = 1;
                while idx < tokens.len() {
                    if tokens[idx] == "-p" && idx + 1 < tokens.len() {
                        prompt_str = tokens[idx + 1].clone();
                        idx += 2;
                    } else {
                        var_name = &tokens[idx];
                        idx += 1;
                    }
                }
                if !prompt_str.is_empty() {
                    print!("{prompt_str}");
                    std::io::stdout().flush().ok();
                }
                let mut line = String::new();
                match std::io::stdin().read_line(&mut line) {
                    Ok(0) => Some(1), // EOF
                    Ok(_) => {
                        let value = line.trim_end_matches('\n').trim_end_matches('\r');
                        self.shell_vars.set(var_name, value);
                        Some(0)
                    }
                    Err(e) => {
                        eprintln!("read: {e}");
                        Some(1)
                    }
                }
            }
            _ => None,
        }
    }

    /// Execute a command string through the full interactive pipeline.
    /// Used by `-c` mode so all shell features (`;`, `&&`, loops, builtins) work.
    pub fn run_command(&mut self, input: &str) -> i32 {
        self.handle_input(input);
        if builtins::is_exit_signal(self.last_exit_code) {
            builtins::exit_code_from_signal(self.last_exit_code)
        } else {
            self.last_exit_code
        }
    }

    /// Set a positional parameter ($1, $2, ...) used by `-c` script mode.
    pub fn set_positional(&mut self, n: usize, value: &str) {
        self.shell_vars.set(&n.to_string(), value);
    }

}

// ── Utility functions ──

fn explain_command(cmd: &str) {
    if builtins::BUILTIN_NAMES.contains(&cmd) {
        println!("\x1b[1m{cmd}\x1b[0m is an oxsh builtin. Run 'help' for details.");
        return;
    }
    if structured::is_structured_command(cmd) {
        println!("\x1b[1m{cmd}\x1b[0m is an oxsh structured pipeline command.");
        let args: Vec<String> = Vec::new();
        let (usage, _, _) = structured::run_structured(cmd, &args, "");
        print!("{usage}");
        return;
    }
    // Do NOT execute the command — `?? cmd` must be side-effect free. Resolve
    // where it lives and point the user at its own help/man instead of running it.
    match which::which(cmd) {
        Ok(path) => {
            println!("\x1b[1m{cmd}\x1b[0m is {}", path.display());
            println!("\x1b[2mrun '{cmd} --help' or 'man {cmd}' for usage\x1b[0m");
        }
        Err(_) => {
            eprintln!("oxsh: {cmd}: command not found");
        }
    }
}

fn should_skip(op: ChainOp, exit_code: i32) -> bool {
    match op {
        ChainOp::And => exit_code != 0,
        ChainOp::Or => exit_code == 0,
        ChainOp::Semicolon | ChainOp::None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggests_close_builtin() {
        assert_eq!(suggest_correction("ehco", &[]), Some("echo".to_string()));
    }

    #[test]
    fn suggests_from_known_commands() {
        let known = vec!["git".to_string()];
        assert_eq!(suggest_correction("gti", &known), Some("git".to_string()));
    }

    #[test]
    fn history_expansion_does_not_conflict_with_bang_negation() {
        assert!(!has_unquoted_bang("! /bin/false"));
        assert!(!has_unquoted_bang("if ! /bin/false; then echo ok; fi"));
        assert!(has_unquoted_bang("!!"));
        assert!(has_unquoted_bang("! !!"));
        assert!(has_unquoted_bang("echo !$"));
        assert_eq!(
            expand_bang_history("! !!", "/bin/false", "/bin/false"),
            "! /bin/false"
        );
    }

    #[test]
    fn no_suggestion_when_too_far() {
        assert_eq!(suggest_correction("xyzzyq", &[]), None);
    }

    #[test]
    fn no_suggestion_for_short_or_path_like() {
        assert_eq!(suggest_correction("a", &[]), None);
        assert_eq!(suggest_correction("./foo", &[]), None);
    }

    // Ported from scripting.rs (expand_shell_vars) tests: variable expansion
    // now goes through the lexer and `expand::expand_word` with ShellCtx.
    fn expand_with(input: &str, vars: &scripting::ShellVars) -> String {
        let mut ctx = ShellCtx::new(vars, false);
        let toks = syntax::lex(input).unwrap();
        let Some(Token::Word(w)) = toks.first() else {
            panic!("no word")
        };
        expand::expand_word(w, &mut ctx)
            .unwrap()
            .into_iter()
            .map(Field::into_string)
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn expands_named_and_braced_vars() {
        let mut v = scripting::ShellVars::new();
        v.set("FOO", "bar");
        assert_eq!(expand_with("$FOO", &v), "bar");
        assert_eq!(expand_with("${FOO}", &v), "bar");
        assert_eq!(expand_with("pre$FOO", &v), "prebar");
    }

    #[test]
    fn unset_var_expands_to_empty() {
        let v = scripting::ShellVars::new();
        assert_eq!(expand_with("$NOPE_OXSH_TEST", &v), "");
    }

    #[test]
    fn expands_exit_code_special() {
        let mut v = scripting::ShellVars::new();
        v.set("?", "2");
        assert_eq!(expand_with("$?", &v), "2");
    }

    #[test]
    fn lone_dollar_before_non_name_is_literal() {
        let v = scripting::ShellVars::new();
        assert_eq!(expand_with("$.", &v), "$.");
    }

    #[test]
    #[ignore = "Known limitation (IN3): $# and ${#} must agree; $# -> \"0\", but since #35 ${#} is refused as an unsupported braced parameter expansion (error, rc 1)."]
    fn braced_and_unbraced_specials_agree() {
        let v = scripting::ShellVars::new();
        assert_eq!(expand_with("$#", &v), expand_with("${#}", &v));
    }

    #[test]
    fn default_value_parameter_expansion() {
        let mut v = scripting::ShellVars::new();
        assert_eq!(expand_with("${NOPE_OXSH_TEST:-fallback}", &v), "fallback");
        v.set("NOPE_OXSH_TEST", "real");
        assert_eq!(expand_with("${NOPE_OXSH_TEST:-fallback}", &v), "real");
        v.set("EMPTY", "");
        assert_eq!(expand_with("${EMPTY:-fallback}", &v), "fallback");
    }

    // Ported from parser.rs (resolve_alias) tests.
    fn aliases(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn resolve(line: &str, a: &HashMap<String, String>) -> Vec<String> {
        let items = syntax::lex(line)
            .unwrap()
            .into_iter()
            .map(|tok| Item {
                tok,
                from_alias: false,
            })
            .collect();
        resolve_alias_items(items, a)
            .unwrap()
            .into_iter()
            .map(|i| match i.tok {
                Token::Word(w) => w.source_text(),
                Token::Op(o) => o.kind().spelling().to_string(),
            })
            .collect()
    }

    #[test]
    fn resolves_simple_alias_with_args() {
        assert_eq!(
            resolve("g status", &aliases(&[("g", "git")])),
            ["git", "status"]
        );
    }

    #[test]
    fn self_referencing_alias_does_not_hang() {
        assert_eq!(
            resolve("ls -a", &aliases(&[("ls", "ls --color")])),
            ["ls", "--color", "-a"]
        );
    }

    #[test]
    fn mutual_alias_recursion_is_bounded() {
        assert!(!resolve("x", &aliases(&[("x", "y"), ("y", "x")])).is_empty());
    }

    #[test]
    fn alias_body_with_command_list_is_rejected() {
        let items = syntax::lex("g")
            .unwrap()
            .into_iter()
            .map(|tok| Item {
                tok,
                from_alias: false,
            })
            .collect();
        assert!(resolve_alias_items(items, &aliases(&[("g", "a; b")])).is_err());
    }

    #[test]
    fn expansion_words_are_not_alias_names() {
        assert_eq!(resolve("$X y", &aliases(&[("$X", "boom")])), ["$X", "y"]);
    }

    static INTERRUPT_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn pending_sigint_before_process_interactive_line_is_not_lost() {
        let _guard = INTERRUPT_TEST_LOCK.lock().unwrap();
        executor::clear_interrupted();

        // Atomic take consumes the flag once.
        executor::set_interrupted_for_test();
        assert!(executor::take_interrupted());
        assert!(!executor::take_interrupted());
        assert!(!executor::was_interrupted());

        for mode in [HistoryMode::Fallback, HistoryMode::Reedline] {
            let dir = tempfile::tempdir().expect("tempdir");
            let marker = dir.path().join("should_not_exist");
            let mut sh = Shell::new(Config::default(), Reedline::create());

            // Simulate SIGINT arriving after read_line returned a line and
            // before process_interactive_line executes it.
            executor::set_interrupted_for_test();
            let outcome = sh.process_interactive_line(
                &format!("touch {}", marker.display()),
                mode,
            );
            assert_eq!(outcome, LineOutcome::Interrupted);
            assert_eq!(sh.last_exit_code, 130);
            assert!(!marker.exists(), "cancelled line must not execute");
            assert!(
                !executor::was_interrupted(),
                "interrupt flag must be consumed so later lines are not cancelled"
            );

            // Next line must run normally without spurious cancellation.
            let next = sh.process_interactive_line("true", mode);
            assert_eq!(next, LineOutcome::Continue);
            assert_eq!(sh.last_exit_code, 0);
        }
    }

    #[test]
    fn interactive_lines_recover_after_unsupported_parameter() {
        let _guard = INTERRUPT_TEST_LOCK.lock().unwrap();
        for mode in [HistoryMode::Fallback, HistoryMode::Reedline] {
            let dir = tempfile::tempdir().expect("tempdir");
            let marker = dir.path().join("should_not_exist");
            let mut sh = Shell::new(Config::default(), Reedline::create());
            sh.process_interactive_line("Y35=keep", mode);
            let line = String::from("Y35=new${X35%/}; touch ") + &marker.display().to_string();
            let outcome = sh.process_interactive_line(&line, mode);
            assert_eq!(outcome, LineOutcome::Continue);
            assert_eq!(sh.last_exit_code, 1);
            assert_eq!(sh.shell_vars.resolve("Y35").as_deref(), Some("keep"));
            assert!(!marker.exists());

            let outcome = sh.process_interactive_line("Y35=${Y35:-other}", mode);
            assert_eq!(outcome, LineOutcome::Continue);
            assert_eq!(sh.last_exit_code, 0);
            assert_eq!(sh.shell_vars.resolve("Y35").as_deref(), Some("keep"));
        }
    }
}
