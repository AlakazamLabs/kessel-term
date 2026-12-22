//! A program's environment and command line, the way a terminal emulator
//! builds them.
//!
//! A backend that runs programs in another process (a PTY host) passes the
//! environment it is given and inherits nothing, so the controller sends
//! the complete set: [`child_env`] builds what an in-process terminal
//! (`alacritty_terminal`'s `tty`) would give its child, and
//! [`ensure_utf8_locale`] adds a UTF-8 `LANG` when nothing chose a locale
//! (services run without one, and a program in the C locale mangles
//! non-ASCII text). With no program, a terminal runs the user's login
//! shell: [`default_shell_argv`]. A command line typed as one string runs
//! through the login shell: [`command_line_argv`].

use std::collections::BTreeMap;
use std::path::Path;

/// Who the program runs as: `USER`, `HOME` and `SHELL` from the
/// environment, falling back to the passwd file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellUser {
    /// The user name.
    pub user: String,
    /// The home directory.
    pub home: String,
    /// The login shell.
    pub shell: String,
}

impl ShellUser {
    /// From the controller's environment first. Missing parts come from
    /// the system's account database: on Unix the user's name from `USER`,
    /// `LOGNAME` or `id -un` (a service may run with none set), then the home
    /// and shell from `getent passwd` or `/etc/passwd` (Linux) or the
    /// directory service (macOS, `dscl`); on Windows `USERNAME`,
    /// `USERPROFILE` and `COMSPEC`. A shell that is still unknown or empty
    /// is [`FALLBACK_SHELL`] (`cmd.exe` on Windows).
    pub fn from_env() -> ShellUser {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        if cfg!(windows) {
            return ShellUser {
                user: var("USERNAME").unwrap_or_default(),
                home: var("USERPROFILE").unwrap_or_default(),
                shell: var("COMSPEC").unwrap_or_else(|| "cmd.exe".to_string()),
            };
        }
        let user = var("USER").or_else(|| var("LOGNAME")).or_else(|| command_line_of("id", &["-un"])).unwrap_or_default();
        let entry = if user.is_empty() { None } else { account(&user) };
        let home = var("HOME").or_else(|| entry.as_ref().map(|e| e.0.clone()).filter(|h| !h.is_empty())).unwrap_or_default();
        let shell = var("SHELL").or_else(|| entry.as_ref().map(|e| e.1.clone()).filter(|s| !s.is_empty())).unwrap_or_else(|| FALLBACK_SHELL.to_string());
        ShellUser { user, home, shell }
    }
}

/// The first line a command prints, trimmed (`None` when it fails or
/// prints nothing).
fn command_line_of(program: &str, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new(program).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    text.lines().next().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string)
}

/// `(home, shell)` of `user` in the system's account database.
fn account(user: &str) -> Option<(String, String)> {
    if cfg!(target_os = "macos") {
        let out = std::process::Command::new("/usr/bin/dscl").args([".", "-read", &format!("/Users/{user}"), "NFSHomeDirectory", "UserShell"]).output().ok()?;
        return parse_dscl(&String::from_utf8_lossy(&out.stdout));
    }
    let getent = std::process::Command::new("getent").args(["passwd", user]).output().ok().filter(|o| o.status.success());
    if let Some(e) = getent.and_then(|o| parse_passwd(&String::from_utf8_lossy(&o.stdout), user)) {
        return Some(e);
    }
    parse_passwd(&std::fs::read_to_string("/etc/passwd").ok()?, user)
}

/// `(home, shell)` from `dscl . -read /Users/<user> NFSHomeDirectory UserShell`.
fn parse_dscl(text: &str) -> Option<(String, String)> {
    let field = |k: &str| text.lines().find_map(|l| l.strip_prefix(k)).map(|v| v.trim().to_string());
    let home = field("NFSHomeDirectory:")?;
    Some((home, field("UserShell:").unwrap_or_default()))
}

/// `(home, shell)` of `user` in passwd lines.
fn parse_passwd(text: &str, user: &str) -> Option<(String, String)> {
    text.lines().filter(|l| !l.starts_with('#')).find_map(|l| {
        let f: Vec<&str> = l.split(':').collect();
        (f.len() >= 7 && f[0] == user).then(|| (f[5].to_string(), f[6].to_string()))
    })
}

/// The login shell a terminal runs when no program is given: on macOS
/// through `/usr/bin/login -flp` (quiet with `~/.hushlogin`), with the shell
/// handed to `zsh -c` as arguments, never pasted into its script; elsewhere
/// the shell itself.
pub fn default_shell_argv(user: &ShellUser) -> Vec<String> {
    if cfg!(target_os = "macos") {
        let shell_name = user.shell.rsplit('/').next().unwrap_or(&user.shell);
        let hush = Path::new(&user.home).join(".hushlogin").exists();
        let flags = if hush { "-qflp" } else { "-flp" };
        vec![
            "/usr/bin/login".into(),
            flags.into(),
            user.user.clone(),
            "/bin/zsh".into(),
            "-fc".into(),
            "exec -a \"$0\" \"$1\"".into(),
            format!("-{shell_name}"),
            user.shell.clone(),
        ]
    } else {
        vec![user.shell.clone()]
    }
}

/// The complete environment an in-process terminal gives its child, as
/// sorted pairs: the controller's own environment (`base`, usually
/// `std::env::vars_os()`; non-UTF-8 entries are dropped), then `USER`,
/// `HOME`, `TERM=xterm-256color` and `COLORTERM=truecolor`, then the
/// caller's `overrides` on top, minus `XDG_ACTIVATION_TOKEN` and
/// `DESKTOP_STARTUP_ID` (a desktop's one-shot launch tokens, never for a
/// terminal's child).
pub fn child_env(
    base: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
    user: &ShellUser,
    overrides: impl IntoIterator<Item = (String, String)>,
) -> Vec<(String, String)> {
    let mut env: BTreeMap<String, String> = base.into_iter().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))).collect();
    if !user.user.is_empty() {
        env.insert("USER".into(), user.user.clone());
    }
    if !user.home.is_empty() {
        env.insert("HOME".into(), user.home.clone());
    }
    env.insert("TERM".into(), "xterm-256color".into());
    env.insert("COLORTERM".into(), "truecolor".into());
    for (k, v) in overrides {
        env.insert(k, v);
    }
    env.remove("XDG_ACTIVATION_TOKEN");
    env.remove("DESKTOP_STARTUP_ID");
    env.into_iter().collect()
}

/// The environment keys that choose a locale's codeset, in POSIX
/// precedence order.
const LOCALE_KEYS: [&str; 3] = ["LC_ALL", "LC_CTYPE", "LANG"];

/// Add `LANG=<a UTF-8 locale>` unless `env` already chooses a locale
/// (`LC_ALL`, `LC_CTYPE` or `LANG`, even a non-UTF-8 one: an explicit
/// choice is never corrected). Only `LANG`, never `LC_ALL`, so the user's
/// shell startup files can still choose their own.
pub fn ensure_utf8_locale(env: &mut Vec<(String, String)>) {
    if env.iter().any(|(k, _)| LOCALE_KEYS.contains(&k.as_str())) {
        return;
    }
    env.push(("LANG".into(), utf8_locale()));
    env.sort();
}

/// The UTF-8 locale to default to: on macOS the user's region
/// (`defaults read -g AppleLocale`, e.g. `de_DE` → `de_DE.UTF-8`) when the
/// system has that locale, else `en_US.UTF-8`; elsewhere `C.UTF-8`.
pub fn utf8_locale() -> String {
    static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    NAME.get_or_init(|| {
        if cfg!(target_os = "macos") {
            if let Some(region) = apple_locale() {
                let name = format!("{region}.UTF-8");
                if Path::new("/usr/share/locale").join(&name).is_dir() {
                    return name;
                }
            }
            "en_US.UTF-8".to_string()
        } else {
            "C.UTF-8".to_string()
        }
    })
    .clone()
}

fn apple_locale() -> Option<String> {
    let out = std::process::Command::new("/usr/bin/defaults").args(["read", "-g", "AppleLocale"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8(out.stdout).ok()?;
    let base = raw.trim().split('@').next()?.to_string();
    (!base.is_empty() && base.chars().all(|c| c.is_ascii_alphabetic() || c == '_')).then_some(base)
}

/// The shell used when the user's shell can't run a command line.
pub const FALLBACK_SHELL: &str = "/bin/sh";

/// Characters that make a command string a shell command line.
const SHELL_SYNTAX: &[char] = &['|', '&', ';', '<', '>', '(', ')', '$', '`', '"', '\'', '\\', '*', '?'];

/// True when `cmd` is a command line for a shell rather than one program:
/// it holds whitespace or shell syntax. A single word (`vim`, `/bin/echo`,
/// `./run.sh`), `$SHELL`, and an existing file named whole by its absolute
/// path (a path with a space in it) are one program.
pub fn is_command_line(cmd: &str) -> bool {
    let c = cmd.trim();
    if c.is_empty() || c == "$SHELL" {
        return false;
    }
    if !c.chars().any(|ch| ch.is_whitespace() || SHELL_SYNTAX.contains(&ch)) {
        return false;
    }
    let p = Path::new(c);
    !(p.is_absolute() && p.is_file())
}

/// The shell that runs a command line: `shell` when it is an absolute path
/// to an executable file and not a "no login" shell (`nologin`, `false`,
/// `true`), else [`FALLBACK_SHELL`].
pub fn pick_shell(shell: Option<&str>) -> String {
    match shell.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) if usable_shell(s) => s.to_string(),
        _ => FALLBACK_SHELL.to_string(),
    }
}

fn usable_shell(shell: &str) -> bool {
    let p = Path::new(shell);
    if !p.is_absolute() {
        return false;
    }
    let base = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if matches!(base, "nologin" | "false" | "true") {
        return false;
    }
    is_executable_file(p)
}

#[cfg(unix)]
fn is_executable_file(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable_file(p: &Path) -> bool {
    p.is_file()
}

/// The argv that runs `cmd`: one program (`[cmd]`) when it isn't a command
/// line, else `shell -lc cmd` in [`pick_shell`]`(shell)` (csh and tcsh
/// take `-l` only alone, so they get `-c`).
pub fn command_line_argv(cmd: &str, shell: Option<&str>) -> Vec<String> {
    if !is_command_line(cmd) {
        return vec![cmd.trim().to_string()];
    }
    let shell = pick_shell(shell);
    let base = Path::new(&shell).file_name().and_then(|n| n.to_str()).unwrap_or(&shell).to_string();
    let flag = if matches!(base.as_str(), "csh" | "tcsh") { "-c" } else { "-lc" };
    vec![shell, flag.to_string(), cmd.trim().to_string()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::ffi::OsString;

    fn user() -> ShellUser {
        ShellUser { user: "u".into(), home: "/nonexistent-home".into(), shell: "/bin/zsh".into() }
    }

    #[test]
    fn additions_overrides_and_removals_in_order() {
        let base = vec![
            (OsString::from("PATH"), OsString::from("/base")),
            (OsString::from("XDG_ACTIVATION_TOKEN"), OsString::from("x")),
            (OsString::from("DESKTOP_STARTUP_ID"), OsString::from("y")),
            (OsString::from("USER"), OsString::from("base-user")),
            (OsString::from("TERM"), OsString::from("dumb")),
        ];
        let over = vec![
            ("PATH".to_string(), "/child".to_string()),
            ("HOME".to_string(), "/caller-home".to_string()),
            ("DESKTOP_STARTUP_ID".to_string(), "from-caller".to_string()),
        ];
        let env: HashMap<String, String> = child_env(base, &user(), over).into_iter().collect();
        assert_eq!(env["PATH"], "/child", "overrides win over the base");
        assert_eq!(env["HOME"], "/caller-home", "overrides win over HOME");
        assert_eq!(env["USER"], "u", "the user's name wins over the base's");
        assert_eq!(env["TERM"], "xterm-256color");
        assert_eq!(env["COLORTERM"], "truecolor");
        assert!(!env.contains_key("XDG_ACTIVATION_TOKEN"));
        assert!(!env.contains_key("DESKTOP_STARTUP_ID"), "removed even when the caller set it");
    }

    #[test]
    fn the_env_is_sorted_and_utf8_only() {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let base = vec![
                (OsString::from("B"), OsString::from("2")),
                (OsString::from("BAD"), OsString::from_vec(vec![0xff])),
                (OsString::from("A"), OsString::from("1")),
            ];
            let env = child_env(base, &user(), Vec::new());
            let keys: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
            let mut sorted = keys.clone();
            sorted.sort();
            assert_eq!(keys, sorted);
            assert!(!keys.contains(&"BAD"));
        }
    }

    #[test]
    fn an_explicit_locale_is_never_corrected() {
        for (k, v) in [("LANG", "ja_JP.UTF-8"), ("LC_ALL", "C"), ("LC_CTYPE", "en_GB.UTF-8")] {
            let mut env = vec![(k.to_string(), v.to_string())];
            ensure_utf8_locale(&mut env);
            assert_eq!(env, vec![(k.to_string(), v.to_string())]);
        }
        let mut env = vec![("PATH".to_string(), "/bin".to_string())];
        ensure_utf8_locale(&mut env);
        let lang = env.iter().find(|(k, _)| k == "LANG").map(|(_, v)| v.clone()).expect("LANG added");
        assert!(lang.ends_with("UTF-8"), "{lang}");
    }

    #[test]
    fn default_shell_matches_the_terminal() {
        let argv = default_shell_argv(&user());
        if cfg!(target_os = "macos") {
            assert_eq!(argv, vec!["/usr/bin/login", "-flp", "u", "/bin/zsh", "-fc", "exec -a \"$0\" \"$1\"", "-zsh", "/bin/zsh"]);
        } else {
            assert_eq!(argv, vec!["/bin/zsh"]);
        }
    }

    #[test]
    fn account_lines_parse() {
        let text = "# comment\nroot:x:0:0:root:/root:/bin/bash\nme:x:1000:1000:Me:/home/me:/usr/bin/fish\nnone:x:1:1::/home/none:\n";
        assert_eq!(parse_passwd(text, "me"), Some(("/home/me".into(), "/usr/bin/fish".into())));
        assert_eq!(parse_passwd(text, "nobody"), None);
        assert_eq!(parse_passwd(text, "none"), Some(("/home/none".into(), String::new())), "an empty shell field stays empty here; from_env falls back");
        let dscl = "NFSHomeDirectory: /Users/me\nUserShell: /bin/zsh\n";
        assert_eq!(parse_dscl(dscl), Some(("/Users/me".into(), "/bin/zsh".into())));
        assert_eq!(parse_dscl("No such key: NFSHomeDirectory\n"), None);
    }

    /// A shell path with shell syntax in it reaches zsh as an argument,
    /// never as script text.
    #[test]
    fn the_macos_login_line_never_pastes_the_shell_into_a_script() {
        let user = ShellUser { user: "u".into(), home: "/nonexistent".into(), shell: "/bin/zsh; touch /tmp/x".into() };
        let argv = default_shell_argv(&user);
        if cfg!(target_os = "macos") {
            assert_eq!(argv[5], "exec -a \"$0\" \"$1\"");
            assert_eq!(argv[7], "/bin/zsh; touch /tmp/x");
        }
    }

    #[test]
    fn command_lines_and_single_programs() {
        for one in ["vim", "/bin/echo", "./run.sh", "$SHELL", ""] {
            assert!(!is_command_line(one), "{one:?}");
        }
        for line in ["/bin/echo hi", "ls | wc -l", "a;b", "echo $HOME"] {
            assert!(is_command_line(line), "{line:?}");
        }
        assert_eq!(command_line_argv("vim", None), vec!["vim"]);
        let argv = command_line_argv("/bin/echo hi", Some("/nonexistent/zsh"));
        assert_eq!(argv, vec![FALLBACK_SHELL, "-lc", "/bin/echo hi"]);
        assert_eq!(pick_shell(Some("/usr/sbin/nologin")), FALLBACK_SHELL);
        assert_eq!(pick_shell(Some("relative/sh")), FALLBACK_SHELL);
        assert_eq!(pick_shell(None), FALLBACK_SHELL);
        #[cfg(unix)]
        assert_eq!(pick_shell(Some("/bin/sh")), "/bin/sh");
    }
}
