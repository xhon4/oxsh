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

/// Every `(user, shell)` in the account database: `getent passwd` (all
/// accounts the system enumerates) or `dscl . -list /Users UserShell`.
///
/// Fail closed: an empty answer, a line that is not the expected shape, or a
/// helper that fails is an error, never "no accounts". macOS accounts that have
/// no `UserShell` are skipped (`dscl` prints the name alone).
pub fn all_shells(sys: &dyn Sys, os: Os) -> Result<Vec<(String, String)>, String> {
    let mut v = Vec::new();
    match os {
        Os::Linux => {
            let out = sys
                .capture("getent", &["passwd"])
                .map_err(|e| format!("cannot list the accounts: {e}"))?;
            for line in out.lines().filter(|l| !l.trim().is_empty()) {
                let user = line.split(':').next().unwrap_or("").to_string();
                match parse_passwd_line(line) {
                    Ok(shell) => v.push((user, shell)),
                    // a shell field that is not a usable path cannot be this binary
                    Err(e) if e.starts_with("the login shell field") => {
                        v.push((user, String::new()));
                    }
                    Err(e) => return Err(format!("unexpected line in the account list: {e}")),
                }
            }
        }
        Os::MacOs => {
            let out = sys
                .capture("dscl", &[".", "-list", "/Users", "UserShell"])
                .map_err(|e| format!("cannot list the accounts: {e}"))?;
            for line in out.lines().filter(|l| !l.trim().is_empty()) {
                let f: Vec<&str> = line.split_whitespace().collect();
                match f.as_slice() {
                    [_name] => {}
                    [name, shell] if valid_shell(shell) => {
                        v.push((name.to_string(), shell.to_string()))
                    }
                    [name, _] => v.push((name.to_string(), String::new())),
                    _ => return Err("unexpected line in the account list".to_string()),
                }
            }
        }
    }
    if v.is_empty() {
        return Err("the account list is empty".to_string());
    }
    Ok(v)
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

    #[test]
    fn the_whole_account_database_is_listed_and_strictly_parsed() {
        let mut s = FakeSys::default();
        s.programs.insert(
            "getent passwd".into(),
            Ok("root:x:0:0:root:/root:/bin/bash\n\nbob:x:1001:1001::/home/bob:/usr/local/bin/oxsh\nnobody:x:65534:65534::/:\ndaemon:x:1:1::/:/bad shell\n".into()),
        );
        let v = all_shells(&s, Os::Linux).unwrap();
        assert_eq!(
            v,
            vec![
                ("root".to_string(), "/bin/bash".to_string()),
                ("bob".to_string(), "/usr/local/bin/oxsh".to_string()),
                ("nobody".to_string(), "/bin/sh".to_string()),
                ("daemon".to_string(), String::new()),
            ]
        );
        assert_eq!(s.calls.borrow().as_slice(), ["getent passwd"]);
        // fail closed
        for bad in [
            Err("exit 2".to_string()),
            Ok(String::new()),
            Ok("\n\n".to_string()),
            Ok("root:x:0:0:/root:/bin/bash\n".to_string()),
            Ok("ok:x:1:1::/h:/bin/sh\ngarbage\n".to_string()),
        ] {
            let mut s = FakeSys::default();
            s.programs.insert("getent passwd".into(), bad.clone());
            assert!(all_shells(&s, Os::Linux).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_macos_account_list() {
        let mut s = FakeSys::default();
        s.programs.insert(
            "dscl . -list /Users UserShell".into(),
            Ok("_www                    /usr/bin/false\nana                     /opt/oxsh/bin/oxsh\nnoshell\n".into()),
        );
        let v = all_shells(&s, Os::MacOs).unwrap();
        assert_eq!(
            v,
            vec![
                ("_www".to_string(), "/usr/bin/false".to_string()),
                ("ana".to_string(), "/opt/oxsh/bin/oxsh".to_string()),
            ]
        );
        for bad in [
            Err("x".to_string()),
            Ok(String::new()),
            Ok("a b c\n".to_string()),
        ] {
            let mut s = FakeSys::default();
            s.programs.insert("dscl".into(), bad.clone());
            assert!(all_shells(&s, Os::MacOs).is_err(), "{bad:?}");
        }
    }
}
