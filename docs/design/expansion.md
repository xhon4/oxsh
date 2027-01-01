# Expansion design: lex before expanding (fixes #10)

**Status:** spec v5, 2026-12-02 (UTC-3), implemented by PR-A (`fix/issue-10-lexer-expander`, PR #33). v1 was reviewed by
three adversarial reviewers (validator, advocate, refuter); v2 folds in the refuter's 298 cases and the maintainer's
answers to its 12 questions (§9). v3 answers the round-1 review of PR #33: D5 refuses the whole line (B1), every
`${...}` form ends at its own brace (B2, D6/D9), the brace-expansion limit is an explicit error (new D-BR, B3), and the
spec errors the validator listed (N2) are corrected. v4 answers the round-2 review: D5 checks a control-flow statement
whole and a refusal aborts it (R2-B1), D-BR also bounds bytes per command (R2-B2), and D5 lists exactly which lines
that worked on main are now refused. v5 answers round 3 (refuter R3-B1, nested `else` mis-paired): the string
control-flow parsers are replaced by a parser over the lexer's tokens (§12, PR-N folded in).

**Decision rule.** PR-A keeps main's behaviour (1dbfa00; its shell code is identical to 50b0428, where the corpora were
observed) unless a change is needed for one of these reasons:
- (R1) to fix #10, whose acceptance criteria are: quoted operators, operators coming from variables, escaped `$`,
  single/double quotes and mixed fragments; "no literal argument may cause writes";
- (R2) so that the paths PR-A touches uphold I1–I5 and do not regress.

Independent semantic changes become follow-up proposals (§8). bash, zsh, dash and POSIX are references only. oxsh is a
hybrid shell with structured pipelines, not a bash clone.

Every difference from main or bash is one of: **bug fix** (B-fix), **pre-existing bug made an explicit error**
(B-err), **known limitation / debt kept** (B-debt), or **intentional difference** (K). Cases that equal main and bash
are E; R cases guard regressions earlier #28 revisions introduced.

**Case IDs:** `cNNNN` maintainer corpus (`c2-NNNN` added in the PR #33 round-1 fixes, `c3-NNNN` in the round-2
fixes), `V-*` validator, `adv-*`/`pty-*` advocate, `rf-NNNN` refuter (`rfa-NNNN` from its PR #33 round-1 review,
`rfb-NNNN` from round 2). All of them are versioned in
`tests/corpus/*.jsonl` (§10).

## 1. Invariants and what enforces them

"Compiler" means the property follows from types or signatures; "tests" names the checks that exercise it.

| Id | Invariant | Compiler | Tests |
|---|---|---|---|
| I1 | Expansion results never become operators (or alias names). Unquoted results are still globbed and brace/tilde-expanded into fields (D8b), which never become tokens | `Op` and `Word` have private constructors: only `syntax::lex` builds them. `expand` returns `Field`s, which have no conversion back to tokens. Alias lookup takes the literal source text of a lexer `Word` with no expansion segment. | corpus I1 groups (rf split/trunc-I1/append/dataloss, V-O*, adv-114–118, c2-0020–0027, rfa-0107–0110/0122–0125); property P4 in `src/syntax/props.rs` (operator characters only from unquoted top-level source, by an independent reference scanner); fuzz `quoted_expansion_data_roundtrips`, `soup_is_robust_and_writes_only_with_gt` |
| I2 | Pure parsing has no side effects | `lex(&str)` and `parse_pipeline(Vec<Item>)` take no shell, environment or executor; the `syntax` module imports nothing from `shell`/`executor` [verified by reading; no automated import check yet: validator N4, follow-up]. | property P3 (lexing inputs full of `$(touch P)` creates nothing); fuzz `substitution_runs_at_most_once`; rf-0139/0143 (lazy `:-`, quoted here-doc) |
| I3 | Invalid input never panics, hangs or writes | The lexer is total (`Result<_, SyntaxError>`); `syntax` and `expand` deny `unwrap`/`expect`/indexing/`panic` outside tests (clippy). The lexer's nesting is bounded (64), control-flow nesting is bounded (64, a syntax error, §12) and brace expansion has explicit limits on words, bytes, nesting depth (1024) and characters held (D-BR). **Correction (v5):** v4 claimed "recursion depth is bounded" for brace expansion too; it was not: `{a,` repeated 10,000 times overflowed the stack, as on main (refuter R3-N1, rfc-0024). Fixed in v5 (D-BR). | properties P1/P2 (no panic, bounded time); fuzz (soup, unterminated, size and nesting ladders); refuter I3 groups. **Debt:** non-UTF-8 argv and `unset`/`export` of odd names still panic, as on main (§11). |
| I4 | Interrupted execution never continues or commits | `ExpandError::Interrupted` is a distinct error that every caller must handle before running or assigning. | `tests/interactive_signals.rs` (`ctrl_c_in_a_substitution_commits_nothing`, `ctrl_c_during_command_substitution_aborts_the_command`, `pty_corpus` over `tests/corpus/pty/*.jsonl`: the refuter's 13 round-1 Ctrl-C cases); refuter pty-interrupt group (notes harness) |
| I5 | Redirections keep their semantics | Redirect operators are `Op` tokens; a target is built by `RedirectTarget::from_fields` from exactly one field. | corpus I5 groups (V-R*, rf append/dataloss/empty-arg) |
| I6 | Exit codes are correct | — | corpus `rc` on every case; `tests/exit_status.rs` |

New error paths and their codes: syntax error rc 2; ambiguous redirect rc 1; builtin with a pipe or redirect rc 1 (#11;
the whole line is refused, D5); arithmetic not supported rc 1; command list in an alias body rc 1; brace expansion past
its limit rc 1 (D-BR); interrupted line rc 130.

## 2. Processing model (normative)

For each line (from `-c`, the prompt or a script):

1. **History expansion** stays on the raw line, as on main (non-goal).
2. **`lex(line) -> Result<Vec<Token>, SyntaxError>`** over the whole line. A token is `Op(kind)` or `Word`; a word is a
   list of segments: `Lit{text, quoting}`, `Param{name, op, operand, quoting}`, `CmdSub{source, quoting}`,
   `Arith{source}`. Any syntax error: `oxsh: syntax error: …`, rc 2, **nothing on the line runs** (Q2).
3. **Parse** the tokens into a list of commands and control-flow statements (§12): chains on the `;`, `&&`, `||`
   tokens (Q1, main's chain semantics including #12, per list), `if`/`elif`/`else`, `while`, `for`. Any control-flow
   syntax error: rc 2, nothing on the line runs.
4. **Whole-line D5 check** over the parsed line: before anything on it runs, every simple command, in every condition,
   branch and body at every depth, is checked for a builtin with a pipe or redirect (D5). One such command rejects the
   whole line, like a syntax error.
5. **Per simple command**, in order:
   - assignment / env-prefix detection on tokens (D11);
   - alias resolution on a literal command word, by token splice (D10);
   - pipeline and redirect structure from `Op` tokens;
   - expansion of each word to fields (§4), then redirect targets via `RedirectTarget::from_fields` (D4);
   - dispatch to a builtin (D5), a structured stage or an external command — main's executor, unchanged.
6. **Control flow** (§12). Statements run their conditions and bodies as parsed lists through step 5, so I1/I4/I5
   hold inside them (Q8). A refusal while a statement runs ends it, every enclosing statement and the rest of the line
   (D5). Statements may appear anywhere in a line (`for …; done; echo x`, `if …; fi && …`). v4 required a statement
   to be the whole line (rc 2 otherwise), and main ran the keyword pieces as commands (rc 127, sometimes writing files:
   c0158 created `c.txt;`).

## 3. Lexical rules (normative)

- **Blanks** (space, tab) separate words outside quotes, `$(...)`, backticks and `${...}`.
- **Newline:** in `-c` an unquoted newline is not a separator; it stays in the word, as on main (Q10, rf-0151, K).
- **Here-documents:** `<<` followed later on the line by a newline gives `oxsh: syntax error: here-documents are not
  supported yet`, rc 2 — so a quoted body is never executed (rf-0143) and no file named after body text is created
  (rf-0145). A `<<` with no later newline keeps main (c0163/c0164/c0463).
- **Single quotes:** everything is literal up to the next `'`.
- **Double quotes:** `$`, `` ` `` and `\` are special. `\` escapes only `` $ ` " \ `` and newline; before any other
  character both characters are kept (D-ESC).
- **Unquoted `\c`:** `c` is literal. A trailing lone `\` is dropped, as on main.
- **`$(`…`)`:** nests with quotes and parentheses balanced (iterative scanner, no recursion limit needed). The source is
  stored, never executed by the lexer.
- **`` `…` ``:** POSIX backquote unescaping (D-BQ).
- **`${`…`}`:** the name is scanned as a name (an identifier, digits, or one special parameter, with an optional `#` or
  `!` prefix; `$` followed by `(`, `{` or `$` is not the special parameter `$`). After it, for **every** form (`}`,
  `:-` or any other operator), the operand is lexed with the same rules and the outer quote context, so the closing `}`
  is the first one that is not inside quotes, an escape, a nested `${}`, `$()` or backticks (D6, D9). An unquoted `{`
  does not nest (`${U:-a{b}c}` is `${U:-a{b}` + `c}`, as in bash and dash). `${` nesting depth is limited to 64 (deeper
  is a syntax error).
- **`$((`…`))`:** an `Arith` segment, never a command substitution (Q9). Its end is `$(` + a parenthesised group found
  with the same nesting- and quote-aware scanner as `$(` + `)`, so a `)` inside a nested `${}`, quotes or backticks
  does not end it. **Known limitation (B19):** `$((cmd) )` (a subshell inside `$(`, written without a blank after `$(`)
  is a syntax error, rc 2, nothing runs; bash and main run the subshell (rfa-0116). Write `$( (cmd) )`.
- **`$'`:** a literal `$` followed by a normal single-quoted string (D-ANSI).
- **Unterminated** `'`, `"`, `$(`, `` ` ``, `${`, `$((`: syntax error, rc 2, nothing runs (Q2).
- **Operators:** `| & ; && || < > >> 2> 2>> 2>&1` (main's set), recognised only from unquoted source characters outside
  substitutions, with maximal munch. `;`, `&&` and `||` split wherever they appear unquoted, glued or not (as main's
  `split_chain_ops`). `|`, `&` and redirects follow D1. A `&` that ends a pipeline means background; any other `&` is a
  literal argument (main, c0206).
- **Word classification (D1):**
  - (a) a unit that is exactly an operator spelling is an `Op`;
  - (a') a unit made only of literal text, where the quoted parts are empty or a leading `2`, and whose text is an
    operator spelling, is an `Op` too: `"">>`, `>''`, `"2">` (main parity, c0101; refuter rf-0239/0240/0268 pin it);
  - (b) an expansion prefix followed by a run of operator characters that is exactly an operator spelling is cut:
    `$X>`, `$(cmd)>>` give `Word(prefix)` + `Op`;
  - anything else is one word (`cmd>file`, `x.bak>log`, `2>/dev/null` keep main: D1a).

## 4. Decisions

Format: decision, then rationale (R1/R2 or keep-main), then affected cases.

**D1. Glued operators** (N1, N3, N5, S1, maintainer).
- (a) **Literal words keep main:** an operator glued to unquoted literal text, or to purely quoted text, is part of the word. Examples: `cmd>file`, `x.bak>log`, `where a>2`, `2>/dev/null`, `>f`, `>>f`, `<f`, `"a"> f`, `'y'>> f`. (`"2"> f` is not one of them: by §3 (a') a leading quoted `2` glued to `>` is the operator `2>`, as on main.)
  - **Glued `>&2`** is not an operator spelling (main's set has `2>&1` only), so `echo err >&2` keeps main: `>&2` is a literal word and the builtin prints `err >&2`. D5 does not apply because the segment has no `Op` (advocate note; PR-J/PR-D).
  - Rationale: keep-main, structured-pipeline identity. A change here is PR-D.
  - Main's `rm -v x.bak> b.log` deleting `b.log` is **pre-existing data-loss debt**. It is high priority for its own PR (PR-D), not fixed here.
  - Cases: adv-140/141/142/144/185–189/191, adv-152, V-R09/R10/R21/R34/R42, c1014, c1020.
- (b) **Expansion prefix:** if a blank-delimited unit is `prefix + oprun`, where the prefix contains at least one `Param`, `CmdSubst` or `Arith` segment, `oprun` is a complete operator spelling, and a blank or end of input follows, the lexer emits `Word(prefix)` + `Op`. Otherwise the whole unit is one word.
  - Rationale (R2: I1 and I5): on main, whether `$X>` or `$(cmd)>` redirects depends on the expansion's *value* (an empty value redirects). That is syntax decided by data. PR-A cannot keep that dependence (I1), so the lexical rule must keep main's redirect (an empty value was the common case) rather than turn it into data. Turning it into data is the #28 r3 data-loss case.
  - Visible changes vs main: `$(echo x)> f`, `$X> f` with X set, and `"$X"> f` now redirect too (main passed `x>`/`hi>` as data).
  - Cases: c0443/c0445 (`$(true)>>`: append, never truncate), c0338/c0339/c1013/c1012, V-R03/R07/R08, `$(true)>>a.txt`: data `>>a.txt`, equal to main.
- (c) **IO numbers:** `2>`, `2>>`, `2>&1` are operators only as a complete unit after a blank, as on main. In `$(true)2>> f`, the `2` is part of the expansion word and the operator is `>>`.
  - Rationale (R2: I1): main's stderr redirect there depended on the substitution being empty. V-R20 (`X=2; … $X> f` forming `2>`) is an I1 bug.
  - Cases: V-R43 (visible change: appends `x 2` to `a.txt`, bash-like), V-R20.

**D2. Field splitting** (N2, S9).
- Only **unquoted command-substitution output** is split, on space, tab and newline. Empty or blank-only output gives zero fields. `"$(...)"` is one field.
- `$VAR` and `${...}` results are **one field** each. That is main's behaviour for `$VAR`, and it is also zsh's: an intentional difference from bash.
- `${U:-a b}` gives `<a b>`. Main gave `<a><b}>` through the stray-`}` bug; the change is required because the `}` comes from #10-class loss of structure (D9).
- Cases: V-F03/F05/F09/F27 (fixes), V-F13/adv-105/adv-022 (keep), V-P02/P20/adv-124 (visible change), adv-021 (keep: split).
**D3. Empty expansions** (Q5, N7, N12, R4-B1). Main's behaviour is not one rule, so each form is pinned by case:

| Form (unquoted unless shown) | Fields | Example | Cases | Class |
|---|---|---|---|---|
| `$U`, `${U}`, `${U:-}` alone | one empty field | `printf '[%s]' a $U b` gives `[a][][b]` | rf-0216/0218/0222, c0003/c0004 | K (main) |
| `${U:-''}`, `${U:-""}`, `${U:-$U}` | one empty field | `mv a.txt ${U:-''} b.txt` fails, b.txt kept (R4-B1) | rf-0200/0201/0202/0210/0217, c1028–c1039 | E guard |
| `"$U"`, `""`, `''`, `"$(true)"`, `$U""` | one empty field | `mv a.txt "" b.txt` fails | rf-0206–0209, rf-0220 | E |
| `$(true)`, `` `true` `` | zero fields | `printf '[%s]' a $(true) b` gives `[a][b]` | rf-0211/0219/0221 | E |
| redirect target `$U`, `"$U"`, `${U:-''}` | one empty field → open fails, rc 1 | `/bin/echo x > $U` | rf-0224–0227, V-R22/R23 | E |
| D1b cut word, empty, no quoted part (`$U>>`, `$(true)>>`) | zero fields | `/bin/echo y $U>> b.log` appends `y` | rf-0233/0234/0236/0237, c1015–c1018 | E |
| quoted glued `"$U">>`, `"">>`, `''>>` | zero fields (main) | `/bin/echo y "">> b.log` appends `y` | rf-0235/0239/0240 | K (main; bash appends `y ` + empty arg) |
| alias body word that expands empty | zero fields | `alias g='printf [%s] $1'; g zz` | c0079/c0347/c0809 | E |

No empty-field removal (PR-B). `cd $U` keeps failing, which is safer.

**D4. Redirect targets** (N4).
- A target expands to fields. **Exactly one** field gives a `RedirectTarget`. **Zero or two or more** fields give `ambiguous redirect`: rc 1, nothing runs, no file is touched.
- An unquoted `$X` is never split (D2), so `X='p q'; > $X` writes to the file `p q`, as on main (V-R27).
- An empty `$UNSET` target is one empty field, so opening `""` fails as on main (V-R22/R23).
- Rationale (R2: I5): on main, `> $(printf 'p q')` wrote to `p` and turned `q` into an argument, and `> $(true) file` silently redirected to `file`.
- Cases: V-R26 (visible change: B-fix), V-R27 (keep: K), refuter `> $(true) file` (visible change: error), rfa-0101–0106. V-R22/R23/R26/R27 use `/bin/echo`, so D4 applies directly (v2 wrongly said they used the builtin; validator N2). D4 is also tested in `tests/cli.rs` (`redirect_target_must_be_exactly_one_field`).

**D5. Builtins with redirect or pipe operators** (S5, maintainer).
- These are the builtins in builtins.rs (cd, exit/quit, export, unset, pwd, which, echo, true, false, help, type, context) and in shell.rs (alias, unalias, source/./reload, history, back, next, read).
- When one of them is the **first command word of a chain segment** (main's dispatch point: `try_builtin(&tokens)` sees the whole segment before the pipe split) and that segment contains any redirect or pipe `Op`, **the whole line is refused before anything on it runs**, like a syntax error: `oxsh: <name>: redirections and pipes are not supported for builtins yet (#11); nothing on the line was run`, rc 1. The check runs on the lexed line, on each segment's literal command word after one env-prefix assignment and after alias resolution with the aliases defined when the line starts.
  - Rationale (B1, review round 1; R2: I4/I5): with a per-segment refusal, `cd sub > /dev/null; rm -v a.txt` refused the `cd` and then ran `rm` in the wrong directory; `export K=1 > /dev/null; …` and `exit 1 > /dev/null; touch AFTER` continued likewise. A refusal must not leave the rest of the line running in a state the user did not ask for.
  - A command word that becomes a builtin only at run time (`X=echo; $X hi > f`, or an alias defined earlier on the same line) cannot be seen before the line runs. It is refused when reached, and **the rest of the line does not run** (`…; the rest of the line was not run`, rc 1). Commands before it on the line have run (c2-0008, c2-0009).
  - **Control-flow statements are checked whole** (R2-B1, review round 2; v5: as a walk over the parsed line, §12.3): every condition, `then`/`elif`/`else` body and loop body, and nested statements at every depth, before any of them runs. In v3 only bodies were checked, when they ran, and a refused **condition** was taken as false: `if cd sub > /dev/null; then /bin/pwd; else rm -f *.txt; fi` ran the `else` branch and deleted the files, with rc 0 and the message "nothing on the line was run" (rfb-0001, c3-0001). `if true > /dev/null; then …; else …; fi` ran `else`; `while cd sub > /dev/null; …` exited 0.
  - **A refusal never feeds a condition.** A refusal at run time (a builtin produced by expansion, or the brace limit, D-BR) ends every enclosing statement and the rest of the line, rc 1. A refused loop body ends the loop instead of being refused once per iteration up to the iteration cap (validator N12: `while true; do exit 0 > /dev/null; done` printed a million errors).
  - **A branch that would not be taken is checked too** (advocate r3): `if true; then /bin/echo a; else cd sub > /dev/null; fi` is refused whole (rc 1, nothing runs) although bash would run only `echo a`. The check is static, so it cannot know which branch runs; refusing every branch is what keeps a refused command from ever being skipped into a wrong state. PR-J removes it with the rest of D5.
  - Cases: c2-0012 (body), c3-0001–0012 (conditions, else bodies, nested statements, runtime forms), rfb-0001/0002/0004/0006, rfc-0001–0013 and rfc-0026 (refuter r3: aliases, expansions, untaken branches, nesting 63/64).
- **Lines that worked on main and are now refused** (advocate, round 2). D5 fails closed, so every line with a builtin as the first command word of a segment that has a **spaced** redirect or a pipe is refused, including builtins whose output was empty or ignored on main, where the line did what the user meant:
  - `cd`, `export`, `unset`, `unalias`, `source`/`.`/`reload`, `exit`/`quit`, `true`/`false` with a spaced redirect or a pipe, for example `cd x 2> /dev/null || echo fallback` (c3-0013), `cd sub > /dev/null && pwd` (c3-0014), `export K=1 2>&1` (c3-0015), `unset FOO > /dev/null`, `unalias x > /dev/null`, `source f > /dev/null`, `exit 3 2>&1 | cat`, `true > /dev/null && echo t`, `true | false`;
  - the same forms as the condition or a body of `if`/`while`/`for` (they were false-but-running before R2-B1);
  - `read`, `back`, `next` and `context` with a spaced redirect or pipe (`read X < file`, `context | cat`): the same rule;
  - output builtins (`echo hi | cat`, `which git > /dev/null && …`, `type ls > /dev/null 2>&1`, `alias | cat`, `help | head`) were already wrong on main (operators printed as text); they are refused instead. **`pwd | cat`, `context | cat` and `history | tail` worked on main by accident**: main ignored the pipe and the builtin's output reached the terminal, which looked right (validator r3 N14). They are refused too.
  - The **glued** forms keep main: `cd x 2>/dev/null || echo fallback` works, because `2>/dev/null` glued to nothing is one word (D1a, c3-0016).
  - **Owner decision (round 2):** keep fail-closed in PR-A (security and data integrity before compatibility). The regression is removed properly by the high-priority follow-up PR-J (real redirect and pipe support for builtins, with PR-P's external fallback), not by a `/dev/null` special case.
- Rationale (R2: I5 and #10): on main the operators were plain text, so `echo hi > out.txt` printed `hi > out.txt`. Now that operators are typed, they would otherwise be dropped silently, and the user would believe a file was written.
- Visible change: `echo hi > f` and `pwd > f` become errors, and so do the lines listed above. External `/bin/echo` is unaffected. Builtin names in **later** pipeline stages (`ls | echo x`) keep main: they are resolved as external commands.
- Cases: adv-043/044/192/193, V-R44, adv-045 (`read X < a.txt`: main silently read stdin into a variable named `a.txt`; B-err from the spec, not main), c0007/c0020/c0021/c0025/c0071–c0074, c0211/c0217/c0222 and other bare-`echo` redirect/pipe cases (now the whole line is refused, rc 1); c2-0001–0015, rfa-0120/0121 (the review repros). c2-0010/0011 keep c0217/c0222's signal coverage with `/bin/true`.

**D6. Chain operators** (N6, S2, maintainer: IN).
- `;`, `&&`, `||` and a trailing `&` are `Op` tokens from the lexer. The separators are recognised glued or not (main splits `a;b` and `a&&b` on the raw line; keep), but never inside quotes, escapes, `$(...)`, backticks or `${...}` — for every `${...}` form, since its end is found with the operand rules (§3). The chain is split on tokens, so separators inside `$(...)`, backticks, `${...}` and quotes are never split.
  - v2 claimed this while only `${…:-…}` was lexed that way (B2, review round 1): in `"${U:+"}" ; touch PWN "}"` the quoted `}` ended the expansion and `touch` ran; in `/bin/echo "${U#"}"> b.log "}"` the `>` truncated `b.log`. Those lines now have unbalanced quotes and are syntax errors, rc 2 (bash agrees). Main's `${U:+$(echo }; rm -f a.txt b.txt)}` deleted the files; now the `;` is data inside `$(…)` and nothing runs (rfa-0125).
- Chain *semantics* stay main's, including the #12 bug where a failing `&&`/`||` skips later `;` commands (debt).
- Rationale (R2: I1): main splits the raw string, so text inside `${U:-a;b}` or `$(a; b)` **runs as a command** (V-P13: `b}`; adv-114: `echo b)`).
- Cases: V-O08/O09/O10/P13, adv-114–118, c0018, c2-0020–0027, rfa-0122–0125; property P4 (`src/syntax/props.rs`).
**D7. Unterminated constructs** (Q2). Unterminated `'`, `"`, `$(`, `` ` ``, `${` or `$((` gives
`oxsh: syntax error: unterminated …`, rc 2, and nothing on the line runs. There is no literal fallback: with one, a `>`
after the opener would be an operator and write a file (main's fuzz finding `S1}`), against I3.
- Visible change: main implicitly closed quotes and ran `$(echo x` (c0060, c0900, c0901, adv-182, adv-184, V-P15/P18,
  rf I3-unterminated groups).

**D8. Glob, brace and tilde** (Q3, Q4).
- (a) Quoted or escaped `* ? [ { } ~` are literal, and **quoted expansion results are never globbed, brace- or
  tilde-expanded**: the bytes round-trip (fuzz `quoted_expansion_data_roundtrips`; main expanded braces and `~` in
  `"$FZ"`). B-fix.
- (b) Unquoted expansion results keep main: they are globbed and brace/tilde-expanded, and the results are fields (I1
  holds). So `X='*'; rm -v $X` still removes every file, as on main and in bash (rf-0264/0265, K by decision 3; PR-G
  proposes zsh's rule).
- (c) Unquoted `*` matching dotfiles is main debt, kept (D8c: c0032, c0109–c0113, c0916/c0917/c0959/c0960).

**D9. `${...}`** (N9, Q7).
- The operand uses the same lexer, so `\}` and quoted `}` do not close it: `"${U:-a\}b}"` gives `a}b`. `$VAR`,
  `$(...)` and nested `${...}` in the operand expand.
- **Lazy default:** the operand of `${X:-word}` is expanded only when X is unset or empty, so
  `X=1; ${X:-$(cmd)}` never runs `cmd` (rf-0139; main ran it).
- Operators: `${VAR}` and `${VAR:-word}` are evaluated. The name may be an identifier, a positional number, or one of
  the special parameters `?`, `$`, `!`, `#`, `@`, `*`, `-`; these keep their previous lookup behaviour.
- **Any other form is an explicit error** (#35, PR-S): unimplemented operators (length, indirection, `:+`, `:=`, `#`,
  `%`, substrings, replacements, flags, subscripts, …), including a prefixed name followed by `:-`
  (`${#X:-d}`), and malformed names such as `${}`. The operand is never evaluated. The shell prints
  `oxsh: unsupported or malformed parameter expansion …; the command and the rest of the line were not run` to stderr,
  sets rc 1 and abandons the rest of the line, as for D-BR, both interactively and with `-c`.
- The whole pipeline is checked before any of its words expands, so an earlier command substitution in that pipeline
  does not run; no redirection is opened and a pending assignment is not committed. Active unsupported forms in a
  `for` list are refused before the first iteration (the list itself still keeps its raw-text semantics).
- Defaults remain lazy: an unused default operand containing an unsupported form is not evaluated and does not cause
  an error. Single-quoted and escaped forms remain literal, `$${X}` is still the PID followed by literal text,
  an unterminated `${` remains a syntax error (rc 2), and commands not reached by control flow are not checked.

**D10. Aliases** (N11, S6, maintainer: minimal).
- (a) A command word is alias-eligible only if it has **no expansion segment**. Quoted or escaped literal names keep main: `\g` and `'g'` still use the alias (PR-C).
  - Rationale (R2: I1): `$(echo g)`, `X=g; $X` and `$(true)oxg` let data pick an alias whose body becomes syntax.
  - Cases: V-A08/A09, adv-052/053, c0335, c1002/c1003 (fix); V-A06, c0999–c1001 (keep).
- (b) An alias body is lexed with the PR-A lexer **at use** and its words are expanded at use. This is required (R1 regression avoidance): on main, `alias g='printf $X'` worked only because main expanded `$X` inside single quotes at definition time (the #10 bug itself).

  **Exactly what changes:**
  1. Bodies defined with the `alias` builtin inside single quotes now expand `$VAR`, `$(...)`, backticks and `~` at use; main expanded `$VAR` at definition (V-A16, adv-048/049, c0082/c0085).
  2. **Config-file aliases** now expand `$VAR`, `$(...)` and `~` at use; on main they expanded nothing (adv-057, pty-02).
  3. Pipes and redirects in a body work as on main.
  4. A body containing `;`, `&&` or `||` gives `oxsh: alias <name>: command lists in aliases are not supported yet`, rc 1, nothing runs. On main the rest was silently passed as arguments (adv-058, pty-03).
  5. Ctrl-C inside a body substitution abandons the line (pty-14, I4).

  **Mechanics that keep main** (found while classifying the corpus):
  - **Token splice.** The body's *tokens* replace the command-word token, and then the stage is parsed. So `alias r='/bin/echo R >'; r out.txt` and `alias p='/bin/echo a |'; p wc -c` keep working (c0382, c0588, c0649).
  - **Lookup order.** The alias is looked up on the literal source text of the command word, after any env-prefix assignment and before tilde, brace or glob expansion. So `FOO=1 g` and `alias ~x=…; ~x` work as on main (c0297, c0650, c0688, c0661). `g~`, `g*` and `g\ hi` are not aliases (c0318, c0660, c0666, c0645).
  - **Empty body words.** An unquoted body word whose expansion is empty yields **zero** fields, not D3's one empty field. Main expanded at definition and re-tokenised, so `alias g='printf [%s] $1'; g zz` gives `[zz]` on main and in bash (c0079, c0347, c0809). Without this rule, D10b would regress those cases.

**D11. Assignments and env-prefix** (S10, S11, maintainer: IN).
- Detection happens on tokens: a segment whose first word starts with an unquoted literal `NAME=` is an assignment. If more words follow, it is an env-prefix for the command that follows (one prefix, as on main).
- The value is the rest of that word, expanded **without** field splitting, glob or brace.
- Interrupt is checked **before** committing the variable or running the command.
- Rationale:
  - (R2: I1) ``X=`echo hi` `` ran `hi` as a command (adv-098).
  - (R2: I4) ^C clobbered X (pty-09) and `X=$(slow) cmd` still ran cmd (pty-15).
  - (R1) `FOO='$HOME' env` and `export A='$HOME'` must stay literal (c0117, adv-036, adv-132).
- Visible changes: `X=a\ b` and `X=$(printf 'a b')` keep the space (adv-134/136, c0048/c0053/c0119/c0976).
**D12. Interrupts** (Q6, Q12).
- `Err(Interrupted)` from any substitution stops expansion at that point. Later substitutions do not run, the command
  does not run, an env-prefixed command does not run, a pending assignment is **not committed**, and the rest of the
  line is abandoned with `$?=130`. The same holds inside alias bodies.
- `X=$(slow)` + Ctrl-C keeps the old X. This is an **intentional difference** from bash (which commits an empty X),
  required by I4.
- Cases: rf-0271–0286, pty-09/10/14/15/21; `tests/interactive_signals.rs`.

**D13. Structured stages** (S13).
- Typed redirect ops apply to structured stages as on main: main already took `where age > 18` as a stdout redirect and a usage error.
- **Requirement:** a structured stage validates its arguments before any output file is opened, so `where age > 18` gives a usage error and creates no file `18` (adv-005, as on main).
- Quoted `">"` and `'>'` now reach `where` as data (adv-006/007, visible improvement).
- `$(...)` results in structured arguments are split (adv-021, keep).

**D-ESC. Backslash inside double quotes** (S8, adv-073, V-P05/P06).
- One rule everywhere (D3 lexical rules): `"a\qb"` gives `a\qb`, and `"C:\path"` is kept.
- Rationale (R1): escape preservation, and one rule shared with the `${}` operand (the r3 lesson).
- Visible change: main dropped the backslash.

**D-BQ. Backticks:** POSIX unescaping; nested backticks work.
- Rationale (R1, plus the #28 regression list).
- Cases: c0734/c0755/c0756 (main-equal), V-B03/B04/B09, adv-096/099 (fixes).
**D-AR. `$((…))`** (Q9) gives `oxsh: arithmetic expansion not supported yet`, rc 1, and the command does not run. It is
never executed as a command (main ran `/bin/sh -c "(…)"`: rf-0074 `$((touch PWN))`). Cases: rf-0073–0076, adv-113, c0145.

**D-BR. Brace-expansion limits** (B3, review round 1; R2-B2, round 2; I3).
- One word's brace expansion may produce at most **2^18 = 262,144 words**, and the brace output of one command (all
  stages of its pipeline) at most **2^24 bytes = 16 MiB**, counted as execve counts arguments against ARG_MAX: each
  produced word's UTF-8 length + 1 (its NUL) + 8 (its argv pointer). Only words produced by an expanding brace are
  counted. Every expression under both limits expands fully, so `{1..70000}` gives 70,000 words as on main and in bash
  (rfa-0126).
- Reaching either limit is an error: `oxsh: brace expansion would produce more than 262144 words or 16777216 bytes; the
  command and the rest of the line were not run`, rc 1. Nothing is partly expanded or left literal, and the command
  does not run; inside a control-flow statement the statement ends too (D5). Ranges are checked before they are built,
  products as they grow, character ranges too.
- **Nesting and live size (v5, refuter R3-N1):** each brace level is a recursion step holding its own copy of the
  word, so nesting is bounded at **1024** levels and the characters held along one expansion path at **2^24**
  (128 MiB at 8 bytes per character; the source word itself is not counted). Past either: the same error (its text
  also names the depth). Main and v4 aborted on `{a,` × 10,000 (stack overflow) and on a 60,000-character word with
  8,000 braces (out of memory); now rc 1 (rfc-0024).
- **The byte limit applies to builtins too** (advocate r3): `echo` + a 100-character prefix + `{1..200000}` (about
  22 MiB) printed on main and is now refused, although a builtin has no ARG_MAX. The limit bounds memory, which a
  builtin needs as much as an external command; 16 MiB of brace output to a terminal is not a supported use.
- **Not covered (debt, R3-N2):** glob results are not counted against the budget. A brace product under the limits
  whose words each match many files can still produce a large argv (`{1..1000}*` in a directory with many files).
- Why 16 MiB: it is 8 times Linux's default ARG_MAX (2 MiB, a quarter of the default 8 MiB stack limit) and 16 times
  macOS's (1 MiB), so at default limits no external command that could run is refused; above it, memory stays bounded
  (the output is stored as UTF-8 strings, about 16 MiB plus a few dozen bytes per word).
- Rationale (R2: I3): v2's cap of 2^16 left a range past it literal (one word `{1..70000}`) and pushed the rest of a
  product unexpanded, so a command ran with a truncated or partly literal argv. Main had no limit (2^26 words exhausted
  memory or hit E2BIG). **Correction (R2-B2):** v3 said the word limit was "a per-word bound on memory". It was not:
  memory is words × word length, and words were held as 8 bytes per character until the word was done, so 150,000
  words of 2,000 characters (rfb-0003) aborted with SIGABRT (rc 134) under a 2 GiB address-space limit, where main and
  bash fail with E2BIG. v4 adds the byte limit and stores each produced word as a compact string at once. Under both
  limits, whether the words fit in ARG_MAX is still the kernel's decision (E2BIG, rc 127, as on main).
- Cases: rf-0102 (2^26: now the explicit error), c2-0030–0034, rfa-0126/0127, rfb-0003, c3-0011 (in an `if`
  condition), c3-0017 (`{a,b}` × 1000), c3-0018 (two words, one budget); unit tests at both exact limits; cli
  `brace_output_is_bounded_under_a_memory_limit` (512 MiB address space).

**D-ANSI.** `$'…'` gives a literal `$` followed by single-quoted text. Main dropped characters; ANSI-C quoting is a follow-up.
- Case: adv-089.

**D-START. on_startup and the `clear` alias** (N10, S7, maintainer).
- Keep main's meaning: no expansion, aliases or chains. Lines are lexed by the PR-A lexer and words are used as their literal source text (quotes removed, `$…` kept as text).
- Rationale (R2: I1): main's tokenizer made quoted `>` and text inside `$(...)` into operators (V-S05; V-S02 wrote a file `o.txt` containing `$(echo A`: corrected from v2, validator N2).
- Visible changes: no file is written from quoted or embedded operators, and `$(echo A >> ord)` is one literal word.
- Cases: V-S01–S06, pty-01.

## 5. Behaviour kept from main on purpose (non-exhaustive, all corpus-backed)

- `$UNSET` alone as a command gives rc 127 (V-E11).
- An empty unquoted `$U` is an empty argument.
- `$VAR` is not split.
- `*.nomatch` stays literal.
- `#` is not a comment.
- auto_cd on an expanded single word (`D=sub; $D`, adv-062).
- `??`, `clear`.
- `\g` and `'g'` use the alias.
- Exit codes outside the new error paths.
- `&&`/`||`/`;` semantics including #12.
- Builtin dispatch.
- The structured commands.
## 6. Acceptance criteria for PR-A

1. **Corpus** (`tests/corpus/*.jsonl`, run by `tests/corpus_runner.rs`): every case meets its versioned expectation; a
   case with no expectation fails; skips are counted and each states its reason (§10).
2. **Fuzz** (`tests/refuter_fuzz.rs`): passes at the CI defaults (under 60 s) and at `OXSH_FUZZ_ITERS=2000` in a sandbox
   before merge.
3. **PTY** (`tests/interactive_signals.rs`): the Ctrl-C tests and the PTY corpus (`pty_corpus`) pass.
4. **CI**: build, `cargo test --no-fail-fast` on stable and MSRV 1.88, `clippy --all-targets -D warnings`, macOS check.
5. **No regression**: no case changes class without a decision recorded here.

## 7. Limits and non-goals

The following are not changed in PR-A:
- history `!!`/`!$`, which still work on the raw history line (pty-06). `!$` is the last blank-separated piece of
  that line, not its last word: after `printf '%s\n' 'a b'`, `printf 'L[%s]\n' !$` becomes `… b'` and is a syntax
  error (unterminated single quote, rc 2, nothing runs). Main printed the wrong `L[b]`; bash prints `L[a b]`. Debt
  B20 (advocate N3): compute `!$` from the lexer's last word;
- ANSI-C `$'…'`;
- arithmetic (explicit error, D-AR);
- here-docs (rejected when a body follows, §3);
- `[[ ]]`, `( )` and `{ }` groups;
- functions and `case`;
- control-flow constructs beyond `if`/`elif`/`else`, `while` and `for` (§12.5: `break`/`continue`, `until`, `case`, statements in pipelines or with redirects);
- job control;
- `echo -e`;
- `~user`;
- multiple env-prefix assignments;
- `#` comments;
- line continuation at the prompt (pty-19/20: PR-A must not crash; behaviour as main);
- auto_cd semantics;
- `??`;
- structured-command semantics;
- error-message wording outside the new errors;
- Windows/macOS behaviour (#27);
- performance tuning.

PR-A is not a general redesign of execution. It replaces the lexer and expansion and the call sites that feed them.
- `-c` argument handling: `$1` numbering and flag scanning of every argv word (Q11, separate PR);
- non-UTF-8 input (panics as on main).

## 8. Follow-up proposals (separate PRs, owner decision where marked)

| Id | Proposal | Notes |
|---|---|---|
| PR-B | Empty-field removal | Owner decision. Trade-off: `cd $U`, `[ -n $U ]`, R4-B1 |
| PR-C | `\name` and `'name'` bypass aliases | — |
| PR-D | Glued operators on literal words | Owner decision. **High priority:** data loss with `rm x.bak> log`. Options: bash rule; advocate's rule (operator at word start = operator, mid-word = syntax error rc 2 with a hint); keep with a warning |
| PR-E | `${}` completeness | — |
| PR-F | Syntax errors for unterminated quotes, a dangling `|`/`>` and empty pipeline stages (#13) | — |
| PR-G | No glob or brace expansion of expansion results | zsh GLOB_SUBST off; candidate rule |
| PR-H | Arithmetic `$((…))` | — |
| PR-I | ANSI-C `$'…'` | — |
| PR-J | Builtins in pipes and redirects (#11): real redirect and pipe support for builtins, together with PR-P's external fallback | **High priority** (owner decision, review round 2): it removes the D5 regression (the lines listed in D5 that worked on main) properly; no `/dev/null` special case. Then remove the D5 error |
| PR-K | Command lists in alias bodies | — |
| PR-L | on_startup expansion | Owner decision |
| PR-M | `-c` argv: stop scanning script arguments for flags; `$0`/`$1` numbering (Q11) | **Flag scanning: done in PR #41** (`src/cli.rs`, issue #38, debt B17; `-lc`-style clusters of `c`, `i`, `l` accepted; `$(…)` text starting with `-` is data). **Open:** `$0`/`$1` numbering (oxsh keeps `$1` = first argument after the script), script files, and the other POSIX invocation options (`-e`, `-x`, `-n`, `--norc`, ...) which fail closed (exit 2) |
| ~~PR-N~~ | Control-flow parser: **folded into PR-A in v5** (§12), after the round-3 stop rule | done |
| PR-O | Non-UTF-8 argv and `unset`/`export` panics | I3 debt |
| PR-P | #11 quick win: run a builtin that has a pipe or redirect as its external binary (`/bin/echo`, `/bin/pwd`, …) when one exists, instead of the D5 refusal | advocate, round 1. Part of the high-priority PR-J (round 2). Not done in PR-A |
| PR-Q | `&` in the middle of a line (`a & b`): currently a literal argument, as on main | advocate, round 1 |
| PR-F+ | An operator as a redirect target: `/bin/echo hi > > b.log` creates a file named `>` (as on main) | validator N3; fold into PR-F |
| PR-R | Automated I2 import check (the `syntax` module must not import `shell`/`executor`) | validator N4 |
| PR-S | Unsupported `${...}` operators (`${X%/}`, `${X#…}`, `${#X}`, `${X:=…}`, `${X:0:3}`, `${X-d}`, `${X:?msg}`) are an explicit error instead of a silently empty field | advocate, round 2. A silent empty in a path is a footgun: `rm -rf ${DIR%/}/x` becomes `rm -rf /x`. Same on main (D9 keeps it), not caused by PR-A. Pairs with PR-E **Done: issue #35.** |

## 9. Answers to the refuter's questions (FINDINGS.md)

| Q | Question | Answer (maintainer decision) | Implemented as | Cases |
|---|---|---|---|---|
| 1 | Who splits `; && \|\|`? | The lexer. Separators inside quotes, `$()`, backticks or `${}` never split. | §2 step 4; D6 | rf split group (rf-0115–0117 fixed) |
| 2 | Unterminated `$(`, `${`, backtick, quote | Syntax error rc 2, nothing runs; no literal fallback. | D7 | rf I3-unterminated* groups, c0060/c0900/c0901 |
| 3 | Glob of unquoted results | Keep main. Quoted results are never globbed. | D8 | rf-0264/0265 (K), fuzz round-trip |
| 4 | Tilde/brace of results | Quoted: never (byte round-trip). Unquoted: keep main. | D8 | c0193/c0194 (K), fuzz round-trip |
| 5 | Empty-argument forms | One table, each form pinned to main by case; the R4-B1 forms are keep-main guards. | D3 | rf-0200–0241 |
| 6 | I4 scope | Ctrl-C aborts the whole line; `X=$(slow)` does not commit (intentional, I4). | D12 | rf-0271–0286 |
| 7 | Lazy `${X:-$(cmd)}` | Lazy. | D9 | rf-0139 |
| 8 | Control-flow bodies | In scope where they reach the same path (they do); the rest is debt. | §2 step 6 | rf ctl group; rf-0161/0170/0176/0177 debt |
| 9 | `$((` | Never a command. | D-AR | rf-0073–0076 |
| 10 | Newlines, here-docs | Newline in `-c` keeps main. Here-docs out of scope, but a quoted body must never run substitutions. | §3 | rf-0151 (K), rf-0143/0145 |
| 11 | `-c` argv / `--init` scanning | Fixed in PR #41 (issue #38): options only before the script, `--init`/`--init-force`/`--setup` only as the sole argument. rf-0184–0190 and rf-0199 now assert the fixed behaviour; the runner still refuses flag cases unless `flag_probe` (stub-`sudo` PATH, no `env`). The `$0`/`$1` numbering stays open (PR-M). | PR-M | rf-0184–0199, `argv.jsonl` |
| 12 | Alias bodies and Ctrl-C | Ctrl-C aborts alias bodies. | D12 | rf-0274, `ctrl_c_in_a_substitution_commits_nothing` |

## 10. Corpus and tests

- `tests/corpus/maintainer.jsonl` (1,085), `validator.jsonl` (155), `advocate.jsonl` (215), `refuter.jsonl` (360),
  1,815 cases; `tests/corpus/pty/refuter.jsonl` (13 PTY cases, run by `tests/interactive_signals.rs`). Schema and update
  procedure: `tests/corpus/README.md`. Every reviewer repro is a case (B1: c2-0001–0015, rfa-0120/0121; B2:
  c2-0020–0027, rfa-0122–0125; B3: c2-0030–0034, rf-0102, rfa-0126/0127; round 2: R2-B1 c3-0001–0012,
  rfb-0001/0002/0004/0006; R2-B2 rfb-0003, c3-0017/0018; the D5 disclosure list c3-0013–0016; rfb-0005; round 3:
  rfc-0001–0029).
- `src/syntax/cf.rs` unit tests (grammar, nesting, errors, legacy forms, `flat_lines_equal_split_chain`) and
  `tests/control_flow_model.rs`, the reference-model property test of §12.4 (300 seeded statements by default).
- Each case has a `class` (E, R, K, B-fix, B-err, B-debt), the `decision` that governs it, and an `expect` snapshot
  (rc, stdout, whether stderr is non-empty, every file in the work dir and HOME) plus the reviewer's own constraints.
  `expect_source` says where the expectation comes from: `main` (equal to main's recorded output), `reference` (equal to
  bash), `case` (the reviewer's constraints hold), or `spec: …`/`pinned: …` with the reason.
- Skipped (62, counted, with reasons): 56 interactive cases that need a PTY (covered by `tests/interactive_signals.rs`
  and the reviewers' harnesses), one nondeterministic case (c0150), two cases that hang or run until killed, as on
  main, and three that pass `--setup`/`--init`/`--init-force` (rf-0184–0186, debt B17), which the runner refuses to
  run (v2 said "three hang"; validator N2). B17 was pinned by `tests/cli.rs`
  `init_flag_among_script_args_is_debt_b17` (validator N9); PR #41 fixed it, un-skipped rf-0184–0186 and replaced that
  test with ones that assert the fixed behaviour.
- The runner runs each case in its own process group (SIGKILL on timeout and when the case ends) and, on Linux, under
  resource limits (CPU, file size, address space, no core files).
- `src/syntax/props.rs`: the refuter's lexer properties P1–P6 (no panic, bounded time, purity, P4 operators only from
  unquoted top-level source by a reference scanner, determinism, maximal munch) and the inputs P4 failed on.
- bash is never run in CI; reference outputs were recorded once.
- `tests/refuter_fuzz.rs`: generative tests (knobs documented in the file); the non-UTF-8 test is ignored as debt.

## 11. Debt

Fixed by PR-A (from the main debt list): text inside `$()`/`${}`/backticks run as separate commands (B6); quoted
operators acting as operators (#10); expansion results acting as operators; `$((…))` run as a command; `${X:-$(cmd)}`
running cmd eagerly; Ctrl-C committing assignments or running the rest of the line; quoted here-doc bodies executing;
unterminated constructs executing; quoted results glob/brace/tilde-expanded.

Kept (each pinned in the corpus as B-debt or K):
- ~~**B17, high priority:** `-c` scans every argv word for flags~~ **Fixed in PR #41 (issue #38)**; see PR-M.
- **PR-D, high priority:** `rm -v x.bak> b.log` deletes `b.log` (glued operator on a literal word, D1a; rf-0262).
- B12 (rest): `for` items are main's raw text split on blanks, not expanded words (`for f in "a b"` gives `"a` and
  `b"`; `for i in {1..3}` runs once with `i` = `{1..3}`, which prints `1 2 3` on one line where used unquoted; `for i in
  $UNSET` runs once). Statements mid-line, `;` after `done`/`fi`, nesting and `elif` are fixed in v5 (§12).
- `exit` in a condition (`if exit 4; then …`) ends the shell with the previous status, as on main (§12.2).
- B19: `$((cmd) )` is a syntax error (rc 2) where bash and main run the subshell (§3, rfa-0116).
- B20: `!$` after a quoted argument is the raw last piece (§7, pty-06).
- B21: an escaped `>` glued to a second one (`/bin/echo y \>> b.log`) is data: oxsh prints `y >> b.log` and writes
  nothing; bash appends `y >` to `b.log`, main appended `y` (rfb-0005). Safe direction; fold into PR-D.
- D5 refuses lines that worked on main (the list in D5); removed by the high-priority PR-J.
- ~~Unsupported ${...} operators give a silently empty field~~ **Fixed for issue #35:** explicit error (D9, PR-S).
- D8c: `*` matches dotfiles.
- #12: a failing `&&`/`||` skips later `;` commands.
- `$@`/`$#` are not positional parameters (rf-0192/0193).
- Panics on non-UTF-8 argv and on `unset ''` / `export =x` (rf-0077–0086, rf-0228–0230, c0807/c0896–c0898).
- A trailing `|` waits for input forever (c0927, #13).

## 12. Control-flow parser (spec v5, PR-N folded into PR-A)

**Why now.** Round 3 (refuter R3-B1) found a second control-flow interaction: main's string parsers in `scripting.rs`
pair `else`/`fi` by searching for the first `; else ` and the last ` fi`, so in
`if /bin/false; then if /bin/true; then /bin/echo A; else rm -f *.txt; fi; fi` the **inner** `else` went to the
**outer** `if` and `rm` ran. Main hid this by accident: it passed `;` to the command as text (`rm -f '*.txt;' fi`).
PR-A splits `;` correctly, so the mis-pairing now executes (a regression vs main, data loss). The D5 walk also skipped
the fragments those parsers could not parse. Spec v4 recorded the rule "another control-flow interaction means stop
patching and write PR-N first"; the owner invoked it. v5 replaces `parse_for_loop`, `parse_while_loop`, `parse_if`,
`run_control_flow` and the string-fragment D5 walk with a parser over the lexer's tokens. They are removed, not
wrapped.

### 12.1 Grammar

The parser (`src/syntax/cf.rs`) is recursive descent over the `Vec<Token>` that `lex` produced for the whole line, plus
the line's source text (only for `for` items, below). It is pure (I2) and total: it returns `Result<List, ParseError>`.

```
list       := command (sep command)* [sep]          -- may be empty only at the top level
sep        := ';' | '&&' | '||'
command    := if | while | for | simple
if         := 'if' list 'then' list ('elif' list 'then' list)* ['else' list] 'fi'
while      := 'while' list 'do' list 'done'
for        := 'for' NAME 'in' item* ';' 'do' list 'done'
simple     := one chain segment: every token up to the next ';' '&&' '||' or the end (words, '|', redirects, '&')
```

- **AST:** `List { items: Vec<(Command, ChainOp)> }`; `Command = Simple(Vec<Token>) | If { arms: Vec<(List, List)>,
  else_: Option<List> } | While { cond, body } | For { var, items: Vec<String>, body }`. An `if` with `elif`s has one
  `(condition, body)` arm per `if`/`elif`.
- **AndOr is the flat chain.** A `List` keeps each command with the operator that follows it, and runs them with main's
  chain rule, including #12 (a failing `&&`/`||` skips the rest of that list). That is the same rule PR-A applies to
  a line; it is only scoped to the innermost list now.
- **Pipeline is built at run time.** A `Simple` holds its tokens. Aliases are spliced into tokens at run time (D10), and
  `parse_pipeline` then builds the stages, as before. So the pipeline node is the existing `Stage` list, not part of
  the parsed AST.
- **Reserved words:** `if then elif else fi while do done for`, and `in` in a `for` head. A word is reserved only if it
  is **one unquoted literal segment** equal to the keyword (so `'if'`, `\if`, `"fi"`, `$X` with `X=if` and alias
  bodies are never keywords: I1) **and** it is in command position: the first word of a list or of a command after a
  separator, after `if`/`then`/`elif`/`else`/`while`/`do`, or right after a compound command's closing word
  (`fi fi`, as bash accepts). Anywhere else it is an ordinary argument (`/bin/echo fi done`).
- **Nesting:** every `then`/`elif`/`else`/`fi` and `do`/`done` closes the innermost open statement, by construction of
  the descent. There is no searching for the first or last keyword in a string.
- **Depth limit:** at most 64 nested statements. Deeper input is `oxsh: syntax error: control-flow statements nested
  deeper than 64`, rc 2, and nothing on the line runs. This replaces v4's depth-64 static walk whose deeper levels were
  only checked at run time, after outer conditions had run (validator N13).
- **Errors (rc 2, nothing on the line runs):** an unterminated statement (`if a; then b`), an unexpected keyword in
  command position (`echo a; fi`, `then` without `if`), a missing `then`/`do`, an empty condition or body
  (`while do …` keeps its message `while: empty condition`), `for` without a name or `in`, a non-word in a `for`
  item list, and anything other than a separator, the end or a closing keyword after `fi`/`done` (redirects, `|`, `&`
  or words after a statement: `done > f`, `fi | cat`). A statement keyword after `|` (`ls | while …`) is the error
  `control-flow statements in a pipeline are not supported`.
- **`elif`** is implemented: the first arm whose condition succeeds runs; else the `else` list (N16, rfc-0023: on main
  and v4 the `else` branch ran when the first condition was false).
- **Statements anywhere in a line** (debt B12 falls out): `echo a; for i in 1 2; do /bin/echo $i; done; echo b`,
  `if …; fi && echo ok` and `true; if …; fi` parse and run as statements. On main and v4 a statement had to be the whole
  line; mid-line keywords ran as commands (`for: not found`) and the rest of the line went on.
- **`!` pipeline negation (issue #34):** an unquoted literal `!` in command position (at the start of a pipeline or
  control-flow statement) inverts the exit status of the following pipeline or statement (`0` becomes `1`, non-zero
  becomes `0`) on normal completion, updating `$?`. Every oxsh refusal returns `Flow::Stop` (D5, brace limit,
  unsupported `${...}`, unsupported `$((...))`, alias syntax/command-list errors, post-alias `! ... &`, and `while`
  `OXSH_MAX_ITERATIONS` cap), which—along with `exit` (`Flow::Exit`) and Ctrl-C (`Flow::Abort`, rc 130)—is preserved
  rather than inverted and stops the rest of the line. Standard POSIX runtime errors (such as ambiguous redirect, D4)
  remain `Flow::Next` and are inverted by `!`. Bare `!`, `! !`, `!` followed by a separator/pipe/background/closing
  keyword, and `!` immediately after `|` are syntax errors (rc 2, nothing on the line runs): `! !` and `|` followed by
  `!` are rejected by POSIX, dash, and zsh alike, while bare `!` before `;`/`||`/`then` intentionally fails closed
  with rc 2 like POSIX/dash (zsh 5.9.2 treats bare `!` there as status 1 and continues). Background `&` inside a
  negated pipeline (`! cmd &`, `! a | b &`, `if ! cmd &; then ...`) is rejected with rc 2 both at parse time (nothing
  on the line runs) and after alias resolution under `!` (`Flow::Stop`, before any env-prefix substitution runs) until
  `&` is parsed as a real list separator; plain `cmd &` and `! cmd` are unchanged. Quoted/escaped/expanded `!`, attached forms like `!cmd`, and `!` in
  argument positions are not reserved words, and interactive `!!`/`!$` history expansion runs before parsing and does
  not trigger on `! `.

### 12.2 Kept from main on purpose

- **`for` items are main's:** the raw source text of the item words, split on blanks, assigned to the variable as
  text. They are not expanded at the `for` (`$i` is expanded where it is used, D8b), quotes are kept, and
  `for f in "a b" c` gives `"a`, `b"`, `c` (EC-Quote, unchanged). Making items real words is a separate semantic change.
- **Legacy forms without `;`** (`for i in 1 2 3 do echo $i done`, cli `for_loop_without_semicolons_works`;
  `while cond do body done`; `if c; then x fi`): the line is parsed strictly first. Only if the strict parse fails, it
  is parsed once more in **legacy mode**, where an unquoted `do` also ends a `for` item list or a single-command
  `while` condition, and an unquoted `done`/`fi` that is the **last token of the line** also closes a single-command
  body. Legacy clauses do not accept inner chain operators (`;`, `&&`, `||`), mixed strict/legacy delimiters (such as
  `; do ... done` or `do ...; done`), or nested compound statements (issue #40: e.g. `for i in a.txt do echo $i; rm -f $i done`
  is refused with rc 2 and runs nothing). If the legacy parse fails too, the strict error is reported. Legacy mode
  accepts only unambiguous single-command forms main accepted; it never changes how a strictly valid line parses.
- Exit codes and `$?`: a statement's code is the code of the last body that ran; an `if` with no branch taken, a
  `while` with zero iterations, and a `for` over no items all set `$?` to `0`
  (POSIX, zsh, and dash; updated in #34 so `!` never inverts a stale `$?`). A command whose expansion leaves no
  command name (and no pipe or redirection) takes the status of the last command substitution performed while
  expanding it, or `0` if none ran (POSIX 2.9.1, zsh, and dash); with assignment prefixes, zsh and dash expand the
  words first and the prefixes afterwards, so a substitution in a prefix counts as the last one. Such a command run
  in the background reports the launch status `0`. Under `!`, the inverted value comes from that status; a `while` that reaches
  `OXSH_MAX_ITERATIONS` refuses with rc 1 and `Flow::Stop` (the rest of the line does not run, and `!` does not invert it). `exit` in a
  body exits with its code; `exit` in a condition ends the shell with the previous status, as on main (debt, §11). Ctrl-C ends the line with rc 130.
- `$?` is set before each command, as before.

### 12.3 D5 and refusals over the AST

- The D5 pre-check (§4 D5) is a walk over the whole AST before anything on the line runs: every `Simple`, in every
  condition, branch (taken or not), `elif`, `else` and loop body, at every depth. It cannot skip a fragment: there are
  no fragments, and an unparsable line never runs.
- A refusal at run time (D5 via expansion or alias, D-BR brace limit, D-AR `$((...))`, #35 unsupported `${...}`, alias
  syntax or command-list errors, post-alias `! ... &`, or `while` `OXSH_MAX_ITERATIONS`) returns `Flow::Stop`, which
  every enclosing `List`, `!`, statement and loop returns at once: the rest of the line does not run and the refusal's
  exit code (1, or 2 for syntax/negated-`&` refusals) is preserved. A refused condition is never a false condition. v4's `stopped` flag and the
  `execute_line_inner` re-lexing of body strings are removed.

### 12.4 Invariants and tests

| Id | Property | Enforced by | Tests |
|---|---|---|---|
| CF1 | Parsing runs nothing (I2) | `cf::parse(&[Token], &str)` takes no shell; it lives in `syntax` | P3-style unit test; review |
| CF2 | Total: no panic on any token list (I3) | `Result`; clippy denies unwrap/indexing/panic in `syntax` | `cf.rs` `keyword_soups_never_panic` (seeded random soups of keywords, words and operators) |
| CF3 | Bounded recursion | depth limit 64, explicit error | rfc-0012–0016; unit test at 64/65 |
| CF4 | Keywords only from unquoted literal words in command position (I1) | `reserved()` checks the segment list | unit tests (`'fi'`, `\if`, `$X`) |
| CF5 | Each closer matches the innermost opener | recursive descent | rfc-0025–0029; property test against a reference model |
| CF6 | Every command of the line is D5-checked before anything runs | AST walk | c3-*, rfb-*, rfc-*; property test |
| CF7 | A parse error runs nothing (rc 2) | parse before run | corpus syntax-error cases |

The **reference-model property test** (`tests/control_flow_model.rs`) ports the refuter's round-3 generator: random
nested `if`/`elif`/`else`/`for`/`while` statements (depth ≤ 3) of markers (`touch Mn`), `/bin/true`, `/bin/false`,
static refusals (`cd sub > /dev/null`), runtime refusals (`$X sub > /dev/null` with `X=cd`) and `rm -f *.txt`. A small
evaluator computes the expected outcome (which markers exist, whether `a.txt` survives, rc 1 for a refusal), and the
test runs oxsh on each statement in a temporary directory and compares. Bounded: 300 statements by default
(`OXSH_CF_CASES`), seeded (`OXSH_CF_SEED`).

### 12.5 Not done (documented)

`break`/`continue` (still ordinary commands, `not found`), `until`, `case`, functions, `( )`/`{ }` groups,
redirects or `&` on a statement, statements as pipeline stages, newline as a separator (a newline inside `-c` keeps
main), `for` without `in`, and real word semantics for `for` items. Each is either a syntax error (rc 2, nothing
runs) or keeps main's behaviour (for example, running as an ordinary command that fails with exit status 127), so
unimplemented control-flow forms such as `until` or `break`/`continue` do not have their POSIX control-flow effect.
