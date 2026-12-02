//! The account's login shell, from the account database (never from `$SHELL`,
//! which is per session and can be stale or forged).
//!
//! Linux: `getent passwd USER` (the last of the seven fields). macOS:
//! `dscl . -read /Users/USER UserShell`. USER is `id -un`. Any failure is an
//! error, never a guess.

use crate::setup::Os;
use crate::sysenv::Sys;

/// A user name that is safe to hand to `getent`/`dscl` as one argument.
fn valid_user(u: &str) -> bool {
    !u.is_empty()
        && u.len() <= 256
        && !u.starts_with('-')
        && !u
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '/')
}

/// A shell path read from the account database: absolute, printable.
fn valid_shell(s: &str) -> bool {
    s.starts_with('/') && !s.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// The shell field of one `/etc/passwd`-style line. An empty field means
/// `/bin/sh` by convention.
pub fn parse_passwd_line(line: &str) -> Result<String, String> {
    let line = line.trim_end_matches(['\n', '\r']);
    let fields: Vec<&str> = line.split(':').collect();
    if fields.len() != 7 {
        return Err(format!(
            "the account entry has {} fields instead of 7",
            fields.len()
        ));
    }
    let shell = fields[6];
    if shell.is_empty() {
        return Ok("/bin/sh".to_string());
    }
    if !valid_shell(shell) {
        return Err(format!(
            "the login shell field is not a usable path: {shell:?}"
        ));
    }
    Ok(shell.to_string())
}

/// The shell in `dscl . -read /Users/USER UserShell` output
/// (`UserShell: /bin/zsh`).
pub fn parse_dscl(out: &str) -> Result<String, String> {
    let mut found = None;
    for l in out.lines() {
        if let Some(v) = l.strip_prefix("UserShell:") {
            if found.is_some() {
                return Err("dscl printed UserShell twice".into());
            }
            found = Some(v.trim());
        }
    }
    match found {
        Some(s) if valid_shell(s) => Ok(s.to_string()),
        Some(s) => Err(format!("the login shell is not a usable path: {s:?}")),
        None => Err("dscl did not print a UserShell".into()),
    }
}

/// The current user name (`id -un`).
pub fn current_user(sys: &dyn Sys) -> Result<String, String> {
    let out = sys.capture("id", &["-un"])?;
    let user = out.trim_end_matches(['\n', '\r']);
    if valid_user(user) {
        Ok(user.to_string())
    } else {
        Err(format!("`id -un` printed an unusable name: {user:?}"))
    }
}

/// `(user, login shell)` of the current account.
pub fn login_shell(sys: &dyn Sys, os: Os) -> (Result<String, String>, Result<String, String>) {
    let user = current_user(sys);
    let shell = match &user {
        Err(e) => Err(format!("cannot tell who you are: {e}")),
        Ok(u) => match os {
            Os::Linux => sys
                .capture("getent", &["passwd", u])
                .map_err(|e| format!("cannot read the account database: {e}"))
                .and_then(|o| {
                    let mut lines = o.lines();
                    match (lines.next(), lines.next()) {
                        (Some(l), None) => parse_passwd_line(l),
                        _ => Err("getent did not print exactly one account line".to_string()),
                    }
                }),
            Os::MacOs => sys
                .capture("dscl", &[".", "-read", &format!("/Users/{u}"), "UserShell"])
                .map_err(|e| format!("cannot read the account database: {e}"))
                .and_then(|o| parse_dscl(&o)),
        },
    };
    (user, shell)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sysenv::fake::FakeSys;

    #[test]
    fn passwd_lines() {
        assert_eq!(
            parse_passwd_line("ana:x:1000:1000:Ana,,,:/home/ana:/bin/zsh\n"),
            Ok("/bin/zsh".into())
        );
        assert_eq!(parse_passwd_line("a:x:1:1::/h:"), Ok("/bin/sh".into()));
        assert_eq!(
            parse_passwd_line("a:x:1:1::/h:/usr/local/bin/oxsh\r\n"),
            Ok("/usr/local/bin/oxsh".into())
        );
        for bad in [
            "",
            "a:x:1:1::/h",
            "a:x:1:1::/h:/bin/sh:extra",
            "a:x:1:1::/h:bin/sh",
            "a:x:1:1::/h:/bin/s h",
            "a:x:1:1::/h:/bin/sh\t",
            "a:x:1:1::/h:/bin/sh\u{1b}[31m",
        ] {
            assert!(parse_passwd_line(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn dscl_output() {
        assert_eq!(parse_dscl("UserShell: /bin/zsh\n"), Ok("/bin/zsh".into()));
        assert!(parse_dscl("").is_err());
        assert!(parse_dscl("UserShell:\n").is_err());
        assert!(parse_dscl("UserShell: zsh\n").is_err());
        assert!(parse_dscl("UserShell: /bin/zsh\nUserShell: /bin/sh\n").is_err());
        assert!(parse_dscl("Other: /bin/zsh\n").is_err());
    }

    fn sys(id: Result<&str, &str>, getent: Result<&str, &str>) -> FakeSys {
        let mut s = FakeSys::default();
        s.programs
            .insert("id -un".into(), id.map(String::from).map_err(String::from));
        s.programs.insert(
            "getent".into(),
            getent.map(String::from).map_err(String::from),
        );
        s
    }

    #[test]
    fn lookup_uses_the_account_database_and_validates_everything() {
        let ok = sys(Ok("ana\n"), Ok("ana:x:1:1::/h:/bin/zsh\n"));
        assert_eq!(login_shell(&ok, Os::Linux).1, Ok("/bin/zsh".into()));
        assert_eq!(ok.calls.borrow()[1], "getent passwd ana");
        // id missing / failing / unusable name
        for id in [Err("not found"), Ok(""), Ok("-x"), Ok("a b"), Ok("a\nb")] {
            let s = sys(id, Ok("ana:x:1:1::/h:/bin/zsh\n"));
            assert!(login_shell(&s, Os::Linux).1.is_err(), "{id:?}");
        }
        // getent failing / two lines / garbage
        for g in [
            Err("exit 2"),
            Ok(""),
            Ok("garbage"),
            Ok("a:x:1:1::/h:/bin/sh\nb:x:1:1::/h:/bin/sh\n"),
        ] {
            let s = sys(Ok("ana"), g);
            assert!(login_shell(&s, Os::Linux).1.is_err(), "{g:?}");
        }
        // macOS goes through dscl
        let mut m = sys(Ok("ana"), Err("unused"));
        m.programs
            .insert("dscl".into(), Ok("UserShell: /bin/zsh\n".into()));
        assert_eq!(login_shell(&m, Os::MacOs).1, Ok("/bin/zsh".into()));
        assert_eq!(m.calls.borrow()[1], "dscl . -read /Users/ana UserShell");
    }
}
