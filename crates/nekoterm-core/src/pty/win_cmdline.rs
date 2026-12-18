//! Pure helpers for starting a process on Windows: command-line quoting that
//! `CommandLineToArgvW` / the MSVC runtime read back unchanged, the UTF-16
//! environment block (sorted, case-insensitive, double-NUL terminated; names and
//! values are UTF-16 units, so nothing goes through lossy conversion) and
//! executable lookup with `PATHEXT`. They take their inputs as parameters so
//! they are unit-tested on every platform; only `windows.rs` uses them at run time.
//!
//! UNTESTED on Windows: these follow the documented rules and are covered by
//! Linux unit tests of the algorithms, but no process was started with them.

/// Append `arg` to `out` quoted so that the MSVC runtime parses it back as one
/// argument equal to `arg` (the rules of `CommandLineToArgvW` for arguments
/// other than the program name).
pub fn push_quoted_arg(out: &mut String, arg: &str) {
    let needs_quotes = arg.is_empty() || arg.contains([' ', '\t']);
    if needs_quotes {
        out.push('"');
    }
    let mut backslashes = 0usize;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                // Backslashes before a quote are doubled, and the quote itself is escaped.
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.extend(std::iter::repeat_n('\\', backslashes));
                out.push(c);
                backslashes = 0;
            }
        }
    }
    if needs_quotes {
        // Trailing backslashes must not escape the closing quote.
        out.extend(std::iter::repeat_n('\\', backslashes * 2));
        out.push('"');
    } else {
        out.extend(std::iter::repeat_n('\\', backslashes));
    }
}

/// Characters cmd.exe (or the batch file's own argument handling) interprets even inside a
/// quoted argument, or that cannot be quoted for it at all. A trailing backslash and
/// control characters are checked separately.
const BATCH_UNSAFE: &[char] = &[
    '"', '%', '^', '&', '|', '<', '>', '!', '`', ',', ';', '=', '(', ')',
];

/// Is `program` something CreateProcess will run through `cmd.exe`? Windows strips trailing
/// dots and spaces from the file name before it looks at the extension, so `run.cmd.` and
/// `run.bat ` are batch files too (the CVE-2024-43402 class). Other trailing whitespace is
/// stripped by this check although Windows does not: that can only err on the safe side.
pub(crate) fn is_batch_file(program: &str) -> bool {
    let l = program
        .trim_end_matches(|c: char| c == '.' || c.is_whitespace())
        .to_ascii_lowercase();
    l.ends_with(".bat") || l.ends_with(".cmd")
}

/// Why an argument cannot be passed to a batch file, if it cannot.
fn batch_arg_problem(a: &str) -> Option<&'static str> {
    if a.chars().any(|c| c.is_control()) {
        Some("a control character")
    } else if a.contains(BATCH_UNSAFE) {
        Some("a character cmd.exe interprets")
    } else if a.ends_with('\\') {
        Some("a trailing backslash")
    } else {
        None
    }
}

/// The command line for `CreateProcessW` (no trailing NUL). `program` is the
/// resolved executable (quoted verbatim: the program name follows different
/// rules, and a path cannot contain `"` on Windows); `args` are quoted one by one.
///
/// Refuses embedded NULs, a `"` in the program name, and arguments for a
/// `.bat`/`.cmd` target (also with trailing dots or spaces) that contain cmd.exe
/// metacharacters, control characters or end in a backslash.
pub fn build_command_line(program: &str, args: &[String]) -> Result<String, String> {
    if program.is_empty() {
        return Err("no program given".into());
    }
    if program.contains('\0') || args.iter().any(|a| a.contains('\0')) {
        return Err("the command line contains a NUL character".into());
    }
    if program.contains('"') {
        return Err("the program name contains a double quote".into());
    }
    if is_batch_file(program) {
        // cmd re-parses the line after the C runtime does and there is no reliable quoting for
        // these characters: refuse instead of trying.
        // `!` too: with delayed expansion enabled in the registry, cmd expands it even inside quotes.
        if program.contains(['%', '^', '!']) || program.chars().any(char::is_control) {
            return Err("the batch file path contains a character cmd.exe interprets".into());
        }
        // CreateProcess drops trailing dots from the file name and finds the file, but the
        // `cmd.exe /c` it starts then looks the name up itself, does not find `run.cmd.` and
        // exits 1 with "is not recognized". Fail here with a clear error instead (a trailing
        // space is fine: cmd handles it).
        if program.ends_with('.') {
            return Err("the batch file name ends with a dot, which cmd.exe cannot find; refusing to start it".into());
        }
        if let Some((bad, why)) = args
            .iter()
            .find_map(|a| batch_arg_problem(a).map(|w| (a, w)))
        {
            return Err(format!(
                "argument {bad:?} contains {why}; refusing to pass it to a batch file"
            ));
        }
    }
    let batch = is_batch_file(program);
    let mut out = String::new();
    if program.contains([' ', '\t']) || batch {
        out.push('"');
        out.push_str(program);
        out.push('"');
    } else {
        out.push_str(program);
    }
    for a in args {
        out.push(' ');
        push_quoted_arg(&mut out, a);
    }
    if batch {
        // CreateProcess runs a batch file as `cmd.exe /c <command line>`. When that line starts with a
        // quote and holds more than two, cmd strips the first and the last one, which would turn
        // `"x.cmd" "a b"` into `x.cmd" "a b`. One extra pair around the whole line is the pair cmd
        // strips (the same wrapping Rust's std uses for batch files).
        out.insert(0, '"');
        out.push('"');
    }
    Ok(out)
}

/// UTF-16 with a terminating NUL.
pub fn to_wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Windows compares environment names case-insensitively; this is the key used
/// for sorting and de-duplication (ASCII-and-Unicode simple uppercase).
pub fn env_key(name: &str) -> String {
    name.chars().flat_map(char::to_uppercase).collect()
}

/// The `CREATE_UNICODE_ENVIRONMENT` block: `NAME=value\0` entries sorted by
/// name (case-insensitive), the last definition of a name winning, ending with
/// an extra NUL. An empty environment is `\0\0`. Names and values are UTF-16 as the
/// OS gave them (on Windows built with `OsStrExt::encode_wide`, so unpaired
/// surrogates survive) and are copied unit for unit.
pub fn build_env_block(env: &[(Vec<u16>, Vec<u16>)]) -> Result<Vec<u16>, String> {
    const EQ: u16 = b'=' as u16;
    let mut entries: Vec<(String, &[u16], &[u16])> = Vec::with_capacity(env.len());
    for (k, v) in env {
        let shown = || String::from_utf16_lossy(k);
        if k.is_empty() || k.contains(&0) || v.contains(&0) {
            return Err(format!(
                "invalid environment variable {}",
                crate::platform::quote_untrusted(&shown(), 80)
            ));
        }
        // '=' is allowed only as the first character (the hidden `=C:` variables).
        let body = k.strip_prefix(&[EQ][..]).unwrap_or(k);
        if body.is_empty() || body.contains(&EQ) {
            return Err(format!(
                "invalid environment variable name {}",
                crate::platform::quote_untrusted(&shown(), 80)
            ));
        }
        let key = env_key(&shown());
        if let Some(pos) = entries.iter().position(|e| e.0 == key) {
            entries.remove(pos);
        }
        entries.push((key, k, v));
    }
    entries.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
    let mut block: Vec<u16> = Vec::new();
    for (_, k, v) in entries {
        block.extend_from_slice(k);
        block.push(EQ);
        block.extend_from_slice(v);
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

/// Case-insensitive lookup of one environment variable as text. Lossy: it is for finding
/// `PATH`, `PATHEXT` and the like, never for what is handed to the child.
pub fn env_get(env: &[(Vec<u16>, Vec<u16>)], name: &str) -> Option<String> {
    let want = env_key(name);
    env.iter()
        .rev()
        .find(|(k, _)| env_key(&String::from_utf16_lossy(k)) == want)
        .map(|(_, v)| String::from_utf16_lossy(v))
}

/// `C:\dir`, `C:/dir` or a UNC / device path (`\\server\share`, `\\?\C:\`). A rooted path
/// without a drive (`\dir`) and a drive-relative one (`C:dir`) are not absolute.
pub(crate) fn is_absolute_path(p: &str) -> bool {
    let b = p.as_bytes();
    let drive = b.len() >= 3
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && (b[2] == b'\\' || b[2] == b'/');
    drive || p.starts_with(r"\\") || p.starts_with("//")
}

fn has_separator(s: &str) -> bool {
    s.contains(['\\', '/']) || s.as_bytes().get(1) == Some(&b':')
}

fn has_extension(s: &str, exts: &[&str]) -> bool {
    let name = s.rsplit(['\\', '/']).next().unwrap_or(s);
    name.rfind('.')
        .is_some_and(|i| i > 0 && exts.iter().any(|e| e.eq_ignore_ascii_case(&name[i..])))
}

/// Candidate paths for `exec`, in lookup order: a name containing a path
/// separator or drive is used as given; a bare name is searched in the `;`
/// separated absolute `path` directories (relative entries are skipped). Names without an extension try every
/// `pathext` entry (`.COM;.EXE;...`), then the bare name; names whose extension is one of
/// `pathext` (any case, as Windows does) are tried as written; a dot that starts no `pathext` entry (`python3.11`) is part of the name.
pub fn exec_candidates(exec: &str, path: &str, pathext: &str) -> Vec<String> {
    let exts: Vec<&str> = pathext
        .split(';')
        .map(str::trim)
        .filter(|e| e.len() > 1 && e.starts_with('.'))
        .collect();
    let variants = |base: &str| -> Vec<String> {
        if has_extension(base, &exts) {
            vec![base.to_string()]
        } else {
            let mut v: Vec<String> = exts.iter().map(|e| format!("{base}{e}")).collect();
            v.push(base.to_string());
            v
        }
    };
    if has_separator(exec) {
        return variants(exec);
    }
    let mut out = Vec::new();
    for dir in path.split(';').map(str::trim).filter(|d| !d.is_empty()) {
        let dir = dir.trim_matches('"');
        // A relative entry (`.`, `bin`, `\x`) would make the result depend on the working
        // directory: a file planted there could be run instead of the real program.
        if !is_absolute_path(dir) {
            continue;
        }
        let dir = dir.trim_end_matches(['\\', '/']);
        if dir.is_empty() {
            continue;
        }
        out.extend(variants(&format!("{dir}\\{exec}")));
    }
    out
}

/// First candidate for which `is_file` is true.
pub fn resolve_exec(
    exec: &str,
    path: &str,
    pathext: &str,
    is_file: impl Fn(&str) -> bool,
) -> Option<String> {
    exec_candidates(exec, path, pathext)
        .into_iter()
        .find(|c| is_file(c))
}

/// [`resolve_exec`] where each directory is asked for at most `wait` (see
/// `dir_check::find_executable_bounded`): `is_file` on a PATH entry under a dead network mount can
/// wait for minutes, and this runs on the thread that opens the tab.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn resolve_exec_bounded(
    exec: &str,
    path: &str,
    pathext: &str,
    wait: std::time::Duration,
    is_file: impl Fn(&str) -> bool + Send + Sync + 'static,
) -> Result<String, ExecNotFound> {
    let is_file = std::sync::Arc::new(is_file);
    let unsure = std::cell::RefCell::new(None::<String>);
    let found = resolve_exec(exec, path, pathext, |c| {
        // Keyed by the directory, so one dead directory is asked once, not once per extension.
        let dir = c.rfind(['\\', '/']).map_or(c, |i| &c[..i]);
        let (ask, cand) = (is_file.clone(), c.to_string());
        let answer =
            super::dir_check::answer_within(std::path::Path::new(dir), wait, move || ask(&cand));
        if matches!(
            answer,
            super::dir_check::DirCheck::Hung | super::dir_check::DirCheck::Unknown
        ) {
            unsure.borrow_mut().get_or_insert_with(|| dir.to_string());
        }
        answer.keep()
    });
    found.ok_or_else(|| ExecNotFound {
        unsure_dir: unsure.into_inner(),
    })
}

/// A program search that found nothing.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecNotFound {
    /// The first PATH folder that did not answer in time (or was not asked): the program may be
    /// in it, so "not found" would be a claim the search cannot back.
    pub unsure_dir: Option<String>,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl ExecNotFound {
    /// The sentence for `exec`: honest about what was and was not searched.
    pub fn message(&self, exec: &str) -> String {
        match &self.unsure_dir {
            None => format!("{exec}: not found in PATH"),
            Some(dir) => format!(
                "{exec}: not found in PATH, but {dir} did not answer in time, so it may be there"
            ),
        }
    }
}

/// Windows' `MAX_PATH`: a path of this many UTF-16 units or more (the terminating NUL aside) is
/// refused by `CreateProcessW` for the working directory and the program unless the
/// "Enable Win32 long paths" policy is on.
pub(crate) const MAX_PATH_UNITS: usize = 260;

/// The working directory gets one unit less: Windows keeps room for a trailing backslash, so a
/// directory of 259 units already fails with error 267 (measured on Windows 11 ARM64: 258 works).
pub(crate) const MAX_CWD_UNITS: usize = MAX_PATH_UNITS - 1;

/// A hint to append to a `CreateProcessW` error when the working directory or the program path
/// (lengths in UTF-16 units, without the NUL; `None` if not used) reaches `MAX_PATH`. `None` when
/// neither does. With `long_paths_on` the policy is not blamed, only the length is stated.
pub(crate) fn long_path_hint(
    cwd_len: Option<usize>,
    app_len: Option<usize>,
    long_paths_on: bool,
) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(n) = cwd_len.filter(|n| *n >= MAX_CWD_UNITS) {
        parts.push(format!("the working directory is {n} characters long"));
    }
    if let Some(n) = app_len.filter(|n| *n >= MAX_PATH_UNITS) {
        parts.push(format!("the program path is {n} characters long"));
    }
    if parts.is_empty() {
        return None;
    }
    let mut hint = parts.join(" and ");
    if !long_paths_on {
        hint.push_str("; Windows refuses paths this long unless the \"Enable Win32 long paths\" policy (LongPathsEnabled) is on");
    }
    Some(format!(" ({hint})"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(s: &str) -> String {
        let mut o = String::new();
        push_quoted_arg(&mut o, s);
        o
    }

    #[test]
    fn a_path_search_over_a_dead_directory_is_bounded_and_finds_the_next_one() {
        use std::time::{Duration, Instant};
        let t = Instant::now();
        let found = resolve_exec_bounded(
            "tool",
            r"\\dead-win-e6\share\a;\\dead-win-e6\share\b;\\good-win-e6\share",
            ".EXE",
            Duration::from_millis(100),
            |c| {
                if c.starts_with(r"\\good-win-e6") {
                    return c.ends_with(".EXE");
                }
                // `GetFileAttributes` on a dead network mount.
                std::thread::sleep(Duration::from_secs(2));
                false
            },
        );
        assert_eq!(found.as_deref().ok(), Some(r"\\good-win-e6\share\tool.EXE"));
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    }

    #[test]
    fn quoting_follows_the_msvc_rules() {
        assert_eq!(q("abc"), "abc");
        assert_eq!(q(""), "\"\"");
        assert_eq!(q("a b"), "\"a b\"");
        assert_eq!(q("a\tb"), "\"a\tb\"");
        assert_eq!(q(r#"a"b"#), r#"a\"b"#);
        assert_eq!(q(r#"a b"c"#), r#""a b\"c""#);
        // backslashes are literal unless they precede a quote
        assert_eq!(q(r"C:\dir\file"), r"C:\dir\file");
        assert_eq!(q(r"a\\b"), r"a\\b");
        assert_eq!(q(r#"a\"b"#), r#"a\\\"b"#);
        // trailing backslashes are doubled only inside quotes
        assert_eq!(q(r"C:\dir\"), r"C:\dir\");
        assert_eq!(q(r"C:\my dir\"), r#""C:\my dir\\""#);
        assert_eq!(q(r#"\""#), r#"\\\""#);
    }

    /// Reference implementation of CommandLineToArgvW's argument rules, to
    /// check that what we quote parses back to the original.
    fn parse(cmdline: &str) -> Vec<String> {
        let c: Vec<char> = cmdline.chars().collect();
        let (mut i, mut args) = (0, Vec::new());
        while i < c.len() {
            while i < c.len() && (c[i] == ' ' || c[i] == '\t') {
                i += 1;
            }
            if i >= c.len() {
                break;
            }
            let (mut cur, mut inq) = (String::new(), false);
            while i < c.len() && (inq || (c[i] != ' ' && c[i] != '\t')) {
                let mut bs = 0;
                while i < c.len() && c[i] == '\\' {
                    bs += 1;
                    i += 1;
                }
                if i < c.len() && c[i] == '"' {
                    cur.extend(std::iter::repeat_n('\\', bs / 2));
                    if bs % 2 == 1 {
                        cur.push('"');
                    } else {
                        inq = !inq;
                    }
                    i += 1;
                } else {
                    cur.extend(std::iter::repeat_n('\\', bs));
                    if i < c.len() && (inq || (c[i] != ' ' && c[i] != '\t')) {
                        cur.push(c[i]);
                        i += 1;
                    }
                }
            }
            args.push(cur);
        }
        args
    }

    #[test]
    fn quoted_arguments_round_trip() {
        let cases = [
            "plain",
            "with space",
            "tab\there",
            "",
            r#"quo"te"#,
            r"back\slash",
            r"trail\",
            r"trail space\",
            r#"\""#,
            r#"a\\"b c"#,
            r"\\server\share\x y",
            "multi  space",
            r#""already quoted""#,
            "ünï cödé 日本",
        ];
        let args: Vec<String> = cases.iter().map(|s| s.to_string()).collect();
        let line = build_command_line(r"C:\Program Files\PowerShell\7\pwsh.exe", &args)
            .unwrap_or_default();
        let parsed = parse(&line);
        assert_eq!(parsed[0], r"C:\Program Files\PowerShell\7\pwsh.exe");
        assert_eq!(&parsed[1..], &args[..]);
    }

    #[test]
    fn command_line_rejects_nul_and_quote_in_program() {
        assert!(build_command_line("a.exe", &["x\0y".into()]).is_err());
        assert!(build_command_line("a\"b.exe", &[]).is_err());
        assert!(build_command_line("", &[]).is_err());
    }

    #[test]
    fn batch_command_line_is_wrapped_in_one_outer_pair_of_quotes() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let b = |p: &str, v: &[&str]| build_command_line(p, &a(v)).unwrap_or_default();
        assert_eq!(b(r"C:\x\run.cmd", &[]), r###"""C:\x\run.cmd"""###);
        assert_eq!(
            b(r"C:\x\run.cmd", &["a b", "c"]),
            r###"""C:\x\run.cmd" "a b" c""###
        );
        assert_eq!(
            b(r"C:\x\run.bat", &["a b"]),
            r###"""C:\x\run.bat" "a b"""###
        );
        assert_eq!(
            b(r"C:\bat dir\run.cmd", &["x y"]),
            r###"""C:\bat dir\run.cmd" "x y"""###
        );
        assert_eq!(
            b(r"C:\x\run.cmd", &["", "ünï 日本"]),
            r###"""C:\x\run.cmd" "" "ünï 日本"""###
        );
        // trailing space is fine for cmd; a trailing dot is not (it is refused)
        assert_eq!(
            b(r"C:\x\run.cmd ", &["a b"]),
            r###"""C:\x\run.cmd " "a b"""###
        );
        // a dot followed by a space ran on Windows 11 (build 28000), so it is not refused
        assert_eq!(
            b(r"C:\x\run.cmd. ", &["a b"]),
            r###"""C:\x\run.cmd. " "a b"""###
        );
        // `!` in the batch path is refused (delayed expansion)
        assert!(build_command_line(r"C:\a!b!\run.cmd", &[]).is_err());
        for p in [
            r"C:\x\run.cmd.",
            r"C:\x\run.cmd..",
            r"C:\x\RUN.BAT.",
            r"C:\x\run.cmd. .",
        ] {
            assert!(build_command_line(p, &[]).is_err(), "{p:?}");
        }
        // executables are unchanged
        assert_eq!(b(r"C:\x\run.exe", &[]), r"C:\x\run.exe");
        assert_eq!(b(r"C:\x\run.exe", &["a b", "c"]), r#"C:\x\run.exe "a b" c"#);
        assert_eq!(
            b(r"C:\Program Files\run.exe", &["a b"]),
            r#""C:\Program Files\run.exe" "a b""#
        );
    }

    #[test]
    fn batch_files_refuse_cmd_metacharacters() {
        for bad in [
            "a&b", "a|b", "a<b", "a>b", "a^b", "%PATH%", "a\"b", "a\nb", "!x!", "a,b", "a;b",
            "a=b", "(x)", "a\tb", "a\x01b", r"C:\dir\", "a`b",
        ] {
            assert!(
                build_command_line(r"C:\x\run.cmd", &[bad.into()]).is_err(),
                "{bad:?}"
            );
            assert!(
                build_command_line(r"C:\x\RUN.BAT", &[bad.into()]).is_err(),
                "{bad:?}"
            );
        }
        assert!(
            build_command_line(
                r"C:\x\run.cmd",
                &["fine arg".into(), r"C:\a b\c".into(), "x\\y".into()]
            )
            .is_ok()
        );
        // the same characters are fine for a real executable
        assert!(
            build_command_line(
                r"C:\x\run.exe",
                &["a&b".into(), "a,b".into(), r"C:\dir\".into()]
            )
            .is_ok()
        );
    }

    #[test]
    fn trailing_dots_and_spaces_do_not_hide_a_batch_file() {
        // CVE-2024-43402: Windows strips them before it decides how to run the file.
        for p in [
            r"C:\x\run.cmd.",
            r"C:\x\run.bat ",
            r"C:\x\run.cmd. .",
            r"C:\x\RUN.BAT.. ",
            r"C:\x\run.cmd ",
        ] {
            assert!(is_batch_file(p), "{p:?}");
            assert!(build_command_line(p, &["a&b".into()]).is_err(), "{p:?}");
        }
        for p in [
            r"C:\x\run.exe",
            r"C:\x\runcmd",
            r"C:\x\run.cmd.exe",
            r"C:\x\cmd",
        ] {
            assert!(!is_batch_file(p), "{p:?}");
        }
        assert!(
            build_command_line(r"C:\x\100%\run.cmd", &[]).is_err(),
            "% in the batch path is expanded by cmd"
        );
    }

    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    fn wenv(pairs: &[(&str, &str)]) -> Vec<(Vec<u16>, Vec<u16>)> {
        pairs.iter().map(|(k, v)| (w(k), w(v))).collect()
    }

    #[test]
    fn env_block_is_sorted_case_insensitive_and_deduplicated() {
        let env = wenv(&[("b", "2"), ("A", "1"), ("B", "3"), ("=C:", r"C:\x")]);
        let block = build_env_block(&env).unwrap_or_default();
        let s = String::from_utf16_lossy(&block);
        assert_eq!(s, "=C:=C:\\x\0A=1\0B=3\0\0");
        assert!(block.ends_with(&[0, 0]));
    }

    #[test]
    fn env_block_keeps_unpaired_surrogates_unit_for_unit() {
        // What `OsStr::encode_wide` yields for a value with a lone surrogate; lossy conversion would turn it into U+FFFD.
        let env = vec![(w("V"), vec![0x61, 0xD800, 0x62])];
        let block = build_env_block(&env).unwrap_or_default();
        assert_eq!(block, vec![0x56, 0x3D, 0x61, 0xD800, 0x62, 0, 0]);
    }

    #[test]
    fn env_block_empty_and_invalid() {
        assert_eq!(build_env_block(&[]).unwrap_or_default(), vec![0, 0]);
        assert!(build_env_block(&wenv(&[("", "x")])).is_err());
        assert!(build_env_block(&wenv(&[("A=B", "x")])).is_err());
        assert!(build_env_block(&wenv(&[("A", "x\0")])).is_err());
    }

    #[test]
    fn env_lookup_is_case_insensitive() {
        let env = wenv(&[("Path", "x")]);
        assert_eq!(env_get(&env, "PATH").as_deref(), Some("x"));
        assert_eq!(env_get(&env, "nope"), None);
    }

    #[test]
    fn exec_lookup_uses_path_and_pathext() {
        let c = exec_candidates("pwsh", r"C:\a;C:\b\", ".COM;.EXE");
        assert_eq!(
            c,
            vec![
                r"C:\a\pwsh.COM",
                r"C:\a\pwsh.EXE",
                r"C:\a\pwsh",
                r"C:\b\pwsh.COM",
                r"C:\b\pwsh.EXE",
                r"C:\b\pwsh"
            ]
        );
        let c = exec_candidates("tool.exe", r"C:\a", ".COM;.EXE");
        assert_eq!(c, vec![r"C:\a\tool.exe"]);
        let c = exec_candidates(r"C:\x\sh", "", ".EXE");
        assert_eq!(c, vec![r"C:\x\sh.EXE", r"C:\x\sh"]);
        let c = exec_candidates("a", r#""C:\q p";;"#, ".EXE");
        assert_eq!(c, vec![r"C:\q p\a.EXE", r"C:\q p\a"]);
        let found = resolve_exec("pwsh", r"C:\a;C:\b", ".EXE", |p| p == r"C:\b\pwsh.EXE");
        assert_eq!(found.as_deref(), Some(r"C:\b\pwsh.EXE"));
        assert_eq!(resolve_exec("zz", r"C:\a", ".EXE", |_| false), None);
    }

    #[test]
    fn only_a_pathext_extension_counts_as_an_extension() {
        let pe = ".COM;.EXE;.CMD";
        // a dot that is not a PATHEXT entry: the suffixes are tried first, then the bare name
        assert_eq!(
            exec_candidates("python3.11", r"C:\Py", pe),
            vec![
                r"C:\Py\python3.11.COM",
                r"C:\Py\python3.11.EXE",
                r"C:\Py\python3.11.CMD",
                r"C:\Py\python3.11"
            ]
        );
        assert_eq!(
            exec_candidates("node.v20", r"C:\N", ".EXE"),
            vec![r"C:\N\node.v20.EXE", r"C:\N\node.v20"]
        );
        // a PATHEXT extension in any case is used as written
        assert_eq!(
            exec_candidates("foo.EXE", r"C:\a", pe),
            vec![r"C:\a\foo.EXE"]
        );
        assert_eq!(
            exec_candidates("foo.exe", r"C:\a", pe),
            vec![r"C:\a\foo.exe"]
        );
        assert_eq!(
            exec_candidates(r"C:\x\a.b.cmd", "", pe),
            vec![r"C:\x\a.b.cmd"]
        );
        assert_eq!(
            exec_candidates("a.b.zip", r"C:\a", ".EXE"),
            vec![r"C:\a\a.b.zip.EXE", r"C:\a\a.b.zip"]
        );
        // no dot at all
        assert_eq!(
            exec_candidates("tool", r"C:\a", ".EXE"),
            vec![r"C:\a\tool.EXE", r"C:\a\tool"]
        );
        // a trailing dot is not an extension; an empty PATHEXT leaves only the bare name
        assert_eq!(exec_candidates("tool.", r"C:\a", ""), vec![r"C:\a\tool."]);
    }

    #[test]
    fn relative_path_entries_are_never_searched() {
        // W11: `.`, `bin`, `\x` and `C:x` depend on the working directory.
        let c = exec_candidates(
            "tool",
            r".;bin;\x;C:x;..\y;C:\ok;//srv/share;\\srv\share2",
            ".EXE",
        );
        assert_eq!(
            c,
            vec![
                r"C:\ok\tool.EXE",
                r"C:\ok\tool",
                r"//srv/share\tool.EXE",
                r"//srv/share\tool",
                r"\\srv\share2\tool.EXE",
                r"\\srv\share2\tool"
            ]
        );
        assert!(exec_candidates("tool", r".;bin", ".EXE").is_empty());
        assert!(
            is_absolute_path(r"C:\x") && is_absolute_path("c:/x") && is_absolute_path(r"\\?\C:\x")
        );
        assert!(
            !is_absolute_path(r"C:x")
                && !is_absolute_path(r"\x")
                && !is_absolute_path("x")
                && !is_absolute_path("")
        );
        // an explicit path is the caller's choice and is kept as given
        assert_eq!(
            exec_candidates(r".\tool.exe", r"C:\ok", ".EXE"),
            vec![r".\tool.exe"]
        );
    }

    #[test]
    fn long_path_hint_wording() {
        assert_eq!(long_path_hint(Some(258), Some(259), false), None);
        assert_eq!(long_path_hint(None, None, false), None);
        assert!(
            long_path_hint(Some(259), None, false).is_some(),
            "a 259-unit working directory already fails"
        );
        assert_eq!(
            long_path_hint(Some(300), None, false).as_deref(),
            Some(
                " (the working directory is 300 characters long; Windows refuses paths this long unless the \"Enable Win32 long paths\" policy (LongPathsEnabled) is on)"
            )
        );
        assert_eq!(
            long_path_hint(Some(5), Some(260), true).as_deref(),
            Some(" (the program path is 260 characters long)")
        );
        let both = long_path_hint(Some(400), Some(270), false).unwrap_or_default();
        assert!(
            both.contains("working directory is 400")
                && both.contains("program path is 270")
                && both.contains("LongPathsEnabled"),
            "{both}"
        );
    }

    #[test]
    fn a_search_that_could_not_ask_a_folder_does_not_claim_the_program_is_missing() {
        use std::time::Duration;
        let r = resolve_exec_bounded(
            "tool",
            r"\\dead-win-e7\share\a",
            ".EXE",
            Duration::from_millis(100),
            |_| {
                std::thread::sleep(Duration::from_secs(1));
                false
            },
        );
        let Err(e) = r else {
            panic!("nothing was found")
        };
        assert_eq!(e.unsure_dir.as_deref(), Some(r"\\dead-win-e7\share\a"));
        let m = e.message("tool");
        assert!(m.contains("did not answer in time"), "{m}");
        // A search that asked everything and found nothing still says so plainly.
        let plain = ExecNotFound { unsure_dir: None };
        assert_eq!(plain.message("tool"), "tool: not found in PATH");
    }

    /// A slow answer on a fixed drive is a slow disk: the program is found, not "not found".
    #[cfg(windows)]
    #[test]
    fn a_slow_answer_on_a_fixed_drive_still_finds_the_program() {
        use std::time::Duration;
        let sys = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
        let r = resolve_exec_bounded(
            "tool",
            &format!(r"{sys}\slow-win-e7"),
            ".EXE",
            Duration::from_millis(100),
            |c| {
                std::thread::sleep(Duration::from_millis(600));
                c.ends_with(".EXE")
            },
        );
        assert!(r.is_ok(), "{r:?}");
    }
}
