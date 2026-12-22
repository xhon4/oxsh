#!/usr/bin/env python3
"""Differential fuzz: `oxsh --import-zsh` against `zsh -f` (PR #50).

Adapted from the round-9 refuter's generator (reviews/refuter-artifacts/pr50-r9/dfuzz9.py).
For each seed it generates random zshrc-like files, runs `zsh -f FILE` followed by
`builtin alias -L`, runs `oxsh --import-zsh --from FILE`, and compares the alias
sets. A LEAK is an alias oxsh imports that zsh does not define. When zsh reports a
parse error, zsh defines nothing (aliases set before the error are not counted,
which is stricter than zsh for lines before the error: such "earlier-only" cases
are allowed by the spec and are reported separately as EARLIER).
An OVERSKIP is an alias zsh defines that oxsh does not import.

RUN ONLY IN A SANDBOX without network (for example oxsh-notes/sandbox.sh): the
script executes generated shell code with zsh.

Usage (inside the sandbox):
  python3 scripts/import_zsh_diff.py --zsh /path/to/zsh --oxsh target/debug/oxsh \
      --seeds 61,62,63,64,65 --cases 500 [--out DIR] [--no-zsh-check | --oxsh-zsh PATH]

By default the case files go to a fresh temporary directory, and zsh runs with
that directory as its current directory, so files created by generated
redirections (`>x`) stay there. oxsh's own zsh syntax check (spec v2.0) uses
the same zsh as --zsh, unless --oxsh-zsh or --no-zsh-check is given.

Nothing runs unless --zsh is given. Exit status: 0 = no leak, 1 = leaks found,
2 = usage error.
"""
import argparse
import os
import tempfile
import random
import re
import subprocess
import sys

HDR = ["x=1 &", "x=1 &|", ">x &", "2>x &", "echo }", "x=$(\n&\n)", "x=$(\nfi\n)", "echo `\n&\n`",
       "x=$(\n  echo hi\n)", "coproc &", "{ >x & }", "! >x |", "time >x |", "(( 1 )) &&", "[[ a && b ]]",
       "[[ a < b ]]", "case x in (a) ;; esac", "echo {", ">x", "; alias q=1", "x=1 |", "function {",
       "&|", "&!", "&;", "& 2>&1", "| &", "&& 2>&1", "while f()", "until f()", "while f(); do :; done",
       "repeat 2 f()", "{ f()", "f()\n}", "false && \\\n", "false | \\\n", "false && \\\n# c", "f() {",
       "f() { :;", "{ f() { :; } }", "} ; f()", "function f >x", "function f 2>&1 g", "f() >x", "f(){",
       "f (){ :; }", "f()\\", "f g() &", "noglob f g() ;", "repeat 2", "repeat 2;", "f() repeat 2",
       "f() { :; } &&", "if f()", "while f()", "for i in 1; do f()", "case x in a) f()", "esac", "fi",
       "done", "}", "f()", "f ()", "f g()", "f g h ()", "noglob f()", "f >x g()", "f 2>&1 g()",
       "f <<<x g()", "f {v}>x ()", "function f", "function f g", "function f;", "f();", "f() ;",
       "f() ; ;", "function -T f", "time f()", "command f()", "f g() ;", "f >x ()",
       # round 10 families
       "if f()\n:\nfi", "if f() { :; }", "echo } }", "x=(1) &", ">x & echo a", "x=$(\n}\n)",
       # round 10 refuter families: attached `}`, assignment + non-command word + `&`,
       # `$((` / `$[` / `${` spans, here-document substitutions
       "echo x}", "echo ${x}}", "cat <<<}", "echo $}", "echo $(echo })", "echo `echo }`",
       "a=( } )", "a=(x})", "x=(\n}\n)", "{ echo x} ; }", "for i in 1; do echo x}; done",
       "case x in a) echo x};; esac", "( echo x} )", "function f() { echo x} }", "a[${x}]}=1",
       "x=1 ! &", "x=1 time &", "x=1 coproc &", "x=1 repeat 2 &", "x=1 do &", "x=1 then &",
       "x=1 [[ a ]] &", "x=1 (( 1 )) &", "x=1 ( : ) &", "1=2 &", "x[1]=(2) &",
       "if x=1 &\nthen :; fi", "time x=1 &", "! >x &",
       "x=$((\n&\n))", "x=$((\n}\n))", "echo $[\n&\n]", "echo ${\n}\n", "echo ${\n(j:,:)a}\n",
       "x=\"${(f)\n}\"",
       "cat <<EOF\n$(\n&\n)\nEOF", "cat <<EOF\n$(echo\n})\nEOF", "cat <<-EOF\n`\n&\n`\nEOF",
       "cat <<'EOF'\n$(\n&\n)\nEOF"]
SIMPLE = ["alias {n}=b", "export {N}=1", "alias {n}='x y'", "PATH=/{n}:$PATH", "echo hi", "true",
          "setopt autocd", "bindkey -v"]
BLOCKS_ONE = ["{ :; }", "( : )", "if true; then :; fi", "for i in 1; do :; done",
              "while false; do :; done", "case x in a) :;; esac", "[[ -n x ]]", "f() { :; }",
              "{ f() { :; } }", "echo \"a ()\" ", "echo '()'", "x=()", "# f()", ""]
MULTI = [["cat <<EOF &&", "x", "EOF"], ["false && cat <<EOF", "x", "EOF"],
         ["false &&", "", "# c", "alias {n}=b"], ["f() {", "alias {n}=b &&", ":", "}"],
         ["function f {", "alias {n}=b ||", ":", "}"], ["repeat 2", "alias {n}=b &&"],
         ["repeat 2 alias {n}=b ||"], ["{ false &&", "alias {n}=b", "}"],
         ["case x in", "a) false &&", "alias {n}=b;;", "esac"], ["[[ a &&", "b ]]"],
         ["(( 1 &&", "0 ))"], ["echo $(false &&", "true)"], ["f() <<EOF", "alias {n}=b", "EOF"],
         ["f() {", "alias {n}=b", "}"], ["f() {", "f()", "alias {n}=b", "}"],
         ["case x in", "a) f()", "alias {n}=b;;", "esac"], ["case x in", "a) f() { :; };;", "esac"],
         ["if true", "then f()", "alias {n}=b", "fi"], ["{ f() {", "alias {n}=b", "} }"],
         ["repeat 2", "alias {n}=b"], ["repeat 2 do", "alias {n}=b", "done"],
         ["while false; do", "f()", "alias {n}=b", "done"], ["[[ -n x ]] &&", "f()", "alias {n}=b"],
         ["f() { :; }", "f()", "alias {n}=b"], ["for i in 1; do", "f() { :; }", "done"],
         ["{", ":", "}"], ["(", ":", ")"], ["if true; then", ":", "fi"], ["if true", "then", ":", "fi"],
         ["for i in 1; do", ":", "done"], ["case x in", "a) :;;", "esac"], ["f() {", ":", "}"],
         ["f()", "{", ":", "}"], ["function f {", ":", "}"], ["cat <<EOF", "f()", "EOF"],
         ["echo \"a", "f()", "\""], ["{ f()", "alias {n}=b", "}"], ["{", "f()", "alias {n}=b", "}"],
         ["if true; then f()", "fi"]]

PARSE_ERR = re.compile(r"parse error|unknown file attr|no matches|bad pattern|maximum nested|"
                       r"defining function|error in flags|condition expected|"
                       r"bad substitution|bad math expression|unmatched|closing brace expected")


def run(cmd, timeout, cwd=None):
    try:
        return subprocess.run(cmd, stdin=subprocess.DEVNULL, capture_output=True, timeout=timeout,
                              cwd=cwd)
    except subprocess.TimeoutExpired:
        return None


def gen(rng, cnt):
    def nm():
        cnt[0] += 1
        return "a%d" % cnt[0]

    def line0():
        r = rng.random()
        if r < 0.40:
            return rng.choice(HDR)
        if r < 0.65:
            return rng.choice(SIMPLE).replace("{n}", nm()).replace("{N}", "V%d" % cnt[0])
        if r < 0.80:
            return rng.choice(BLOCKS_ONE)
        return "\n".join(x.replace("{n}", nm()) for x in rng.choice(MULTI))

    l = line0()
    if "\n" not in l and rng.random() < 0.35 and not l.startswith("#") and l:
        l += rng.choice([" &&", " ||", " &&", " ||", " ;", " |"])
    return l


def defined_before(src, name, line):
    """Is `name` defined by an alias command on a physical line before `line`?"""
    for i, l in enumerate(src.split("\n"), 1):
        if i >= line:
            break
        if re.search(r"(^|[\s;&|(])alias\s+(.*\s)?%s=" % re.escape(name), l) or re.search(
            r"(^|\s)alias\s+%s=" % re.escape(name), l
        ):
            return True
    return False


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--zsh", help="path to zsh 5.9 (required; nothing runs without it)")
    ap.add_argument("--oxsh", default="target/debug/oxsh", help="path to the oxsh binary")
    ap.add_argument("--seeds", default="61,62,63", help="comma-separated seeds")
    ap.add_argument("--cases", type=int, default=500, help="cases per seed")
    ap.add_argument("--timeout", type=float, default=10, help="seconds per zsh/oxsh run")
    ap.add_argument("--out", default=None,
                    help="directory for case files (default: a fresh temporary directory)")
    ap.add_argument("--no-zsh-check", action="store_true",
                    help="run oxsh with --no-zsh-check (built-in checks only)")
    ap.add_argument("--oxsh-zsh", default=None,
                    help="zsh passed to oxsh as --zsh (default: the --zsh path)")
    a = ap.parse_args()
    if not a.zsh:
        ap.print_usage()
        print("skipped: --zsh PATH is required (run inside a sandbox without network)")
        return 2
    if a.out is None:
        work = tempfile.mkdtemp(prefix="oxsh-import-zsh-diff-")
    else:
        work = os.path.abspath(a.out)
        os.makedirs(work, exist_ok=True)
    print("case files in %s" % work)
    oxsh_flags = []
    if a.no_zsh_check:
        oxsh_flags = ["--no-zsh-check"]
    else:
        oxsh_flags = ["--zsh", os.path.abspath(a.oxsh_zsh or a.zsh)]
    total_leaks = 0
    for seed in [int(s) for s in a.seeds.split(",") if s.strip()]:
        rng = random.Random(seed)
        leaks = earlier = lost = n = skipped = 0
        for it in range(a.cases):
            cnt = [0]
            src = "\n".join(gen(rng, cnt) for _ in range(rng.randint(2, 7))) + "\nalias ok=ls\n"
            zf = os.path.join(work, "dz-%d.zsh" % seed)
            with open(zf, "w") as f:
                f.write(src + "builtin alias -L\n")
            z = run([a.zsh, "-f", zf], a.timeout, cwd=work)
            if z is None or z.returncode in (124, 137) or z.returncode < 0:
                skipped += 1
                continue
            zerr = z.stderr.decode(errors="replace")
            za_all = set(re.findall(r"^alias (a\d+|ok)=", z.stdout.decode(errors="replace"), re.M))
            # zsh can report "parse error in command substitution" for a
            # backtick substitution and still carry on with exit status 0
            # (then later aliases are defined): only a non-zero exit means
            # zsh stopped.
            perr = bool(PARSE_ERR.search(zerr)) and z.returncode != 0
            za = set() if perr else za_all
            of = os.path.join(work, "drc-%d" % seed)
            with open(of, "w") as f:
                f.write(src)
            o = run([a.oxsh, "--import-zsh", "--from", of] + oxsh_flags, a.timeout)
            if o is None:
                print("TIMEOUT oxsh", repr(src))
                skipped += 1
                continue
            if o.returncode != 0:
                print("RC", o.returncode, repr(src))
                continue
            out = o.stdout.decode(errors="replace")
            sec = out.split("[aliases]")[1].split("\n\n")[0] if "[aliases]" in out else ""
            oa = set(re.findall(r'^"(a\d+|ok)" = ', sec, re.M))
            n += 1
            if oa - za:
                # zsh stops at a parse error and does not run the trailing
                # `alias -L`, so aliases defined before the error are unknown.
                # The spec lets oxsh keep imports from lines before a stop:
                # if oxsh stopped and every extra alias is defined before the
                # stop line, the case is EARLIER (allowed), not a leak.
                stop_line = None
                m = re.search(r"not read past line (\d+)", out)
                if m:
                    stop_line = int(m.group(1))
                else:
                    # a block that never ends swallows the rest of the file
                    m = re.search(r"line (\d+): a block started here never ends", out)
                    if m:
                        stop_line = int(m.group(1))
                extra = oa - za
                if (
                    stop_line is not None
                    and all(defined_before(src, x, stop_line) for x in extra)
                ):
                    earlier += 1
                    print("EARLIER", sorted(extra), repr(src))
                else:
                    leaks += 1
                    print("LEAK", sorted(oa - za), repr(src))
                    with open(os.path.join(work, "leak-%d-%d.txt" % (seed, it)), "w") as f:
                        f.write(src)
            # only aliases zsh really defined count: if zsh defines none
            # (za empty), nothing can be over-skipped (advocate r10: the
            # round-10 evidence counted such a case once for seed 1010)
            if za and za - oa:
                lost += 1
                print("OVERSKIP", sorted(za - oa), repr(src))
        total_leaks += leaks
        print("seed %d compared=%d leaks=%d earlier_only=%d cases_with_overskip=%d skipped=%d"
              % (seed, n, leaks, earlier, lost, skipped))
    print("total leaks=%d" % total_leaks)
    return 1 if total_leaks else 0


if __name__ == "__main__":
    sys.exit(main())
