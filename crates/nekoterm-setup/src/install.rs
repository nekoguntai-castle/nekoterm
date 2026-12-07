//! Install, upgrade and uninstall. Per user, no administrator rights, nothing outside the install folder
//! except the HKCU uninstall entry and the shortcuts, all recorded in `install-manifest.txt`.

use std::fs;
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::cli::{self, Options};
use crate::os_reg::{self, ManifestOs, DEFAULT_REGKEY};
use crate::payload::{self, Entry};
use crate::plain;
use crate::running;
use crate::sys::{self, Icon};

const MANIFEST: &str = "install-manifest.txt";
const MANIFEST_HEADER: &str = "NekoTerm-install-manifest 1";
const UNINSTALLER: &str = "uninstall.exe";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub struct Fail {
    pub code: i32,
    /// Empty: already reported by a child process; only the exit code is passed on.
    pub msg: String,
}
type R<T> = Result<T, Fail>;
fn fail<T>(msg: impl Into<String>) -> R<T> {
    Err(Fail {
        code: 1,
        msg: msg.into(),
    })
}
fn s2f(msg: String) -> Fail {
    Fail { code: 1, msg }
}

// ---- log ----

fn log_path() -> PathBuf {
    std::env::temp_dir().join("NekoTerm-Setup.log")
}
fn log(msg: &str) {
    if let Ok(mut f) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path())
    {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(f, "[{secs}] {msg}");
    }
}

pub fn run() {
    sys::harden_dll_search();
    if fs::metadata(log_path())
        .map(|m| m.len() > 512 * 1024)
        .unwrap_or(false)
    {
        let _ = fs::remove_file(log_path());
    }
    let opts = match cli::parse(std::env::args().skip(1)) {
        Ok(o) => o,
        Err(e) => {
            log(&format!("bad command line: {e}"));
            let quiet = std::env::args()
                .skip(1)
                .any(|a| a.trim_start_matches(['/', '-']).eq_ignore_ascii_case("s"));
            if !quiet {
                sys::message(&format!("{e}\n\n{}", cli::USAGE), Icon::Error);
            }
            std::process::exit(2);
        }
    };
    sys::set_ui_test(opts.uitest);
    if opts.help {
        sys::message(cli::USAGE, Icon::Info);
        std::process::exit(0);
    }
    log(&format!(
        "start: {:?}",
        std::env::args().collect::<Vec<_>>()
    ));
    let r = if opts.uninstall {
        uninstall(&opts)
    } else {
        wait_phase(&opts).and_then(|deadline| {
            let r = install(&opts, deadline);
            // The app has gone (it was waited for); a failed install must not leave the user without it.
            if opts.relaunch && opts.waitpid.is_some() {
                if let Err(f) = &r {
                    if matches!(f.code, 1 | 3) {
                        relaunch_existing(&opts);
                    }
                }
            }
            r
        })
    };
    match r {
        Ok(()) => {
            log("done");
            std::process::exit(0);
        }
        Err(f) => {
            if !f.msg.is_empty() {
                log(&format!("FAILED ({}): {}", f.code, f.msg));
                if !opts.silent {
                    sys::message(&f.msg, Icon::Error);
                }
            }
            std::process::exit(f.code);
        }
    }
}

/// After a failed install with `/relaunch`: starts the installed nekoterm.exe (the old version, intact after a
/// rollback) if there is one. The failure exit code is kept; this only logs.
fn relaunch_existing(o: &Options) {
    let Ok(dir) = resolve_dir(o) else { return };
    let exe = dir.join("nekoterm.exe");
    if !exe.is_file() {
        log("install failed; no installed nekoterm.exe to relaunch");
        return;
    }
    let workdir = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| dir.clone());
    match sys::launch_unelevated(&exe, &workdir) {
        Ok(()) => log("install failed; relaunched the existing NekoTerm"),
        Err(e) => log(&format!(
            "warning: install failed and the existing NekoTerm could not be relaunched: {e}"
        )),
    }
}

// ---- paths and manifest ----

fn same(a: &Path, b: &Path) -> bool {
    let n = |p: &Path| {
        p.to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_lowercase()
    };
    n(a) == n(b)
}

fn default_dir() -> R<PathBuf> {
    match std::env::var_os("LOCALAPPDATA") {
        Some(l) if !l.is_empty() => Ok(PathBuf::from(l).join("Programs").join("NekoTerm")),
        _ => fail("LOCALAPPDATA is not set; pass /dir=<folder>."),
    }
}

fn resolve_dir(o: &Options) -> R<PathBuf> {
    let d = match &o.dir {
        Some(s) => PathBuf::from(s),
        None => default_dir()?,
    };
    if !d.is_absolute() {
        return fail(format!(
            "The install folder must be a full path (got {}).",
            d.display()
        ));
    }
    if d.components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return fail("The install folder must not contain . or .. parts.");
    }
    let d: PathBuf = d.components().collect();
    if d.components().count() < 3 {
        return fail(format!(
            "Refusing to use {} (a drive root); choose a dedicated folder.",
            d.display()
        ));
    }
    if let Some(p) = std::env::var_os("USERPROFILE") {
        if same(&d, Path::new(&p)) {
            return fail(
                "Refusing to install into the profile folder itself; choose a dedicated folder.",
            );
        }
    }
    Ok(d)
}

struct Manifest {
    version: String,
    files: Vec<String>,
    shortcuts: Vec<PathBuf>,
    regkey: String,
    os: ManifestOs,
}

fn read_manifest(dir: &Path) -> Result<Option<Manifest>, String> {
    let manifest_path = dir.join(MANIFEST);
    let text = match fs::read_to_string(&manifest_path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Read-only fallback when a previous install was interrupted mid-swap leaving
            // `install-manifest.txt.nt-old`; never mutate the directory before confirmation.
            let old_path = with_ext(&manifest_path, ".nt-old");
            match fs::symlink_metadata(&old_path) {
                Ok(m) if !m.file_type().is_symlink() && m.is_file() => {
                    fs::read_to_string(&old_path)
                        .map_err(|e| format!("cannot read {}: {e}", old_path.display()))?
                }
                _ => return Ok(None),
            }
        }
        Err(e) => return Err(format!("cannot read {}: {e}", manifest_path.display())),
    };
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some(MANIFEST_HEADER) {
        return Err(format!(
            "The install manifest {} is damaged or not NekoTerm's. To repair: close NekoTerm, delete the folder {} by hand (your NekoTerm data is stored elsewhere and is not affected), then run Setup again.",
            dir.join(MANIFEST).display(),
            dir.display()
        ));
    }
    let mut m = Manifest {
        version: String::new(),
        files: vec![],
        shortcuts: vec![],
        regkey: DEFAULT_REGKEY.into(),
        os: ManifestOs::default(),
    };
    for l in lines {
        let l = l.trim_end();
        if let Some(v) = l.strip_prefix("version=") {
            m.version = v.to_string();
        } else if let Some(v) = l.strip_prefix("file=") {
            let rel = v.replace('\\', "/");
            if payload::safe_rel(&rel) {
                m.files.push(rel);
            }
        } else if let Some(v) = l.strip_prefix("shortcut=") {
            m.shortcuts.push(PathBuf::from(v));
        } else if let Some(v) = l.strip_prefix("regkey=") {
            if cli::valid_regkey(v) {
                m.regkey = v.to_string();
            }
        } else {
            m.os.parse_line(l);
        }
    }
    Ok(Some(m))
}

/// The refusal when NekoTerm runs from the install folder and nobody can be asked (silent mode): plain words,
/// no process ids (the caller logs those).
fn running_error() -> Fail {
    Fail {
        code: 3,
        msg: running::refusal(),
    }
}

/// After the waited-for process has gone, how long the "still running" check keeps polling for helpers
/// (OpenConsole.exe) that exit a little after it.
const EXIT_GRACE_SECS: u64 = 5;

/// `/waitpid`: waits for that process to exit (default 60 s, `/waittimeout` shortens it for tests). Returns the
/// end of the grace period for the running-process checks. Exit 4 on timeout; a pid that is not running (or is
/// not a nekoterm.exe), or cannot be waited on, carries on.
fn wait_phase(o: &Options) -> R<Option<Instant>> {
    let Some(pid) = o.waitpid else {
        return Ok(None);
    };
    if pid == std::process::id() {
        return Err(Fail {
            code: 2,
            msg: "/waitpid names this Setup process itself.".into(),
        });
    }
    let ms = o.waittimeout.unwrap_or(cli::DEFAULT_WAIT_MS);
    log(&format!("waiting up to {ms} ms for process {pid} to exit"));
    match sys::wait_for_exit(pid, ms as u32) {
        sys::Wait::Exited => log(&format!("process {pid} has exited")),
        sys::Wait::NotRunning => log(&format!("process {pid} is not running")),
        sys::Wait::Unwaitable(e) => log(&format!(
            "cannot wait for process {pid} (error {e}); carrying on"
        )),
        sys::Wait::TimedOut => {
            return Err(Fail {
                code: 4,
                msg: format!(
                    "Timed out after {:.1} s waiting for process {pid} to exit. Close NekoTerm and run Setup again.",
                    ms as f64 / 1000.0
                ),
            });
        }
    }
    Ok(Some(Instant::now() + Duration::from_secs(EXIT_GRACE_SECS)))
}

/// While NekoTerm still runs from `dir`: with a `/waitpid` deadline, polls until it ends. Then, interactively,
/// asks to close it (WM_CLOSE, the way the window's close button does) and waits up to 15 s, asking again if
/// it stays; in silent mode refuses with exit 3. Never ends a process. `Ok(false)`: the user chose Cancel.
fn ensure_not_running(
    dir: &Path,
    deadline: Option<Instant>,
    o: &Options,
    task: running::Task,
) -> R<bool> {
    while deadline.is_some_and(|d| Instant::now() < d)
        && !sys::processes_running_from(dir).is_empty()
    {
        std::thread::sleep(Duration::from_millis(200));
    }
    let mut logged = false;
    let outcome = running::resolve(
        o.silent,
        task,
        &mut || {
            let pids = sys::processes_running_from(dir);
            if !pids.is_empty() && !logged {
                // The details stay in the log (setup-smoke reads this line); nothing shows them on screen.
                logged = true;
                let ids: Vec<String> = pids.iter().map(|p| p.to_string()).collect();
                log(&format!(
                    "NekoTerm is running from {} (process id {})",
                    dir.display(),
                    ids.join(", ")
                ));
            }
            !pids.is_empty()
        },
        &mut |d| {
            log("asking whether to close NekoTerm");
            sys::ask_running(d)
        },
        &mut |req| {
            let found = sys::scan_running_from(dir);
            let (closable, other): (Vec<_>, Vec<_>) = found
                .iter()
                .partition(|(_, r)| *r == running::Role::Closable);
            let closable: Vec<u32> = closable.iter().map(|(p, _)| *p).collect();
            if !other.is_empty() {
                // Shells' helpers and processes whose path cannot be read are never sent anything.
                log(&format!(
                    "{} process(es) of this install were not asked to close (helpers or unreadable): {:?}",
                    other.len(),
                    other.iter().map(|(p, _)| *p).collect::<Vec<_>>()
                ));
            }
            match req {
                running::CloseRequest::Post => {
                    let n = sys::request_close(&closable);
                    log(&format!(
                        "asked NekoTerm to close ({n} windows, pids {closable:?})"
                    ));
                }
                running::CloseRequest::RecheckOnly => log(
                    "not asking again (the app may be waiting for an answer in its own window); checking again",
                ),
            }
        },
        &mut |d| std::thread::sleep(d),
    );
    match outcome {
        running::Outcome::Clear => Ok(true),
        running::Outcome::Cancelled => {
            log("cancelled at the NekoTerm-is-running question");
            Ok(false)
        }
        running::Outcome::Refused => Err(running_error()),
    }
}

fn valid_version(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 40
        && v.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '_' | '-'))
}

fn text_of(entries: &[Entry], name: &str) -> R<String> {
    let e = entries.iter().find(|e| e.rel == name);
    match e {
        Some(e) => Ok(String::from_utf8_lossy(&e.data)
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .to_string()),
        None => fail(format!(
            "The installer payload has no {name}; it is damaged."
        )),
    }
}

// ---- links, leftovers ----

fn is_link(p: &Path) -> std::io::Result<bool> {
    // Junctions and symbolic links (not OneDrive placeholders, which are plain files and folders).
    match fs::symlink_metadata(p) {
        Ok(m) => Ok(m.file_type().is_symlink()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Refuses a junction, symbolic link or unreadable segment anywhere between `dir` and `rel` (inclusive), so
/// nothing is written or deleted outside the install folder.
fn check_no_links(dir: &Path, rel: &str) -> Result<(), String> {
    let mut p = dir.to_path_buf();
    for part in rel.split('/') {
        p.push(part);
        match is_link(&p) {
            Ok(false) => {}
            Ok(true) => {
                return Err(format!(
                    "{} is a junction or symbolic link. Nothing was changed; remove the link or choose another folder.",
                    p.display()
                ));
            }
            Err(e) => return Err(format!("cannot examine {}: {e}", p.display())),
        }
    }
    Ok(())
}

fn walk_files(dir: &Path, out: &mut Vec<PathBuf>, links: &mut bool) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        match fs::symlink_metadata(&p) {
            Ok(m) if m.file_type().is_symlink() => *links = true,
            Ok(m) if m.is_dir() => walk_files(&p, out, links),
            Ok(_) => out.push(p),
            Err(_) => *links = true,
        }
    }
}

/// True when every file below `dir` is one this installer writes (by relative path) or a leftover of an
/// interrupted run, and there is no link: an empty folder, or the remains of a crashed first install.
fn dir_is_ours(dir: &Path, known_lower: &[String]) -> bool {
    let (mut files, mut links) = (Vec::new(), false);
    walk_files(dir, &mut files, &mut links);
    !links
        && files.iter().all(|f| {
            let rel = f
                .strip_prefix(dir)
                .map(|r| r.to_string_lossy().replace('\\', "/").to_lowercase())
                .unwrap_or_default();
            rel.ends_with(".nt-new")
                || rel.ends_with(".nt-old")
                || rel.ends_with(".nt-del")
                || known_lower.contains(&rel)
        })
}

/// Cleans up after an interrupted run: `.nt-new` and `.nt-del` files go; `X.nt-old` is put back as X if X is
/// missing (the crash came between moving the old file aside and moving the new one in), else it goes.
fn sweep_leftovers(dir: &Path) {
    let (mut files, mut links) = (Vec::new(), false);
    walk_files(dir, &mut files, &mut links);
    for f in files {
        let name = f.to_string_lossy().to_string();
        if name.ends_with(".nt-new") || name.ends_with(".nt-del") {
            let _ = fs::remove_file(&f);
        } else if let Some(orig) = name.strip_suffix(".nt-old") {
            if Path::new(orig).exists() {
                let _ = fs::remove_file(&f);
            } else {
                let _ = fs::rename(&f, orig);
            }
        }
    }
}

// ---- file swap ----

/// Writes every file as `<name>.nt-new`, then renames each into place (an existing file goes to
/// `<name>.nt-old` first). Any failure puts everything back. The manifest is the last entry.
fn commit_files(dir: &Path, files: &[(String, Vec<u8>)]) -> Result<(), String> {
    commit_files_with(dir, files, rename_retry)
}

fn commit_files_with(
    dir: &Path,
    files: &[(String, Vec<u8>)],
    mut rename_fn: impl FnMut(&Path, &Path) -> std::io::Result<()>,
) -> Result<(), String> {
    for (rel, _) in files {
        check_no_links(dir, rel)?;
    }
    let created_dir = !dir.exists();
    fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let finals: Vec<PathBuf> = files.iter().map(|(rel, _)| dir.join(rel)).collect();
    let cleanup_new = || {
        for f in &finals {
            let _ = fs::remove_file(with_ext(f, ".nt-new"));
        }
    };
    let staged = (|| -> Result<(), String> {
        for ((_, data), fin) in files.iter().zip(&finals) {
            if let Some(p) = fin.parent() {
                fs::create_dir_all(p).map_err(|e| format!("cannot create {}: {e}", p.display()))?;
            }
            let tmp = with_ext(fin, ".nt-new");
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
                .map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
            f.write_all(data)
                .and_then(|_| f.sync_all())
                .map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
        }
        Ok(())
    })();
    if let Err(e) = staged {
        cleanup_new();
        if created_dir {
            let _ = fs::remove_dir_all(dir);
        }
        return Err(e);
    }
    let mut done: Vec<(PathBuf, bool)> = Vec::new();
    for fin in &finals {
        let old = with_ext(fin, ".nt-old");
        let _ = fs::remove_file(&old);
        let had_old = fin.exists();
        let step = (|| -> std::io::Result<()> {
            if had_old {
                rename_fn(fin, &old)?;
            }
            if let Err(e) = rename_fn(&with_ext(fin, ".nt-new"), fin) {
                if had_old {
                    if let Err(re) = rename_fn(&old, fin) {
                        log(&format!(
                            "warning: rollback could not restore {}: {re}",
                            fin.display()
                        ));
                    }
                }
                return Err(e);
            }
            Ok(())
        })();
        match step {
            Ok(()) => done.push((fin.clone(), had_old)),
            Err(e) => {
                for (f, had) in done.iter().rev() {
                    if let Err(re) = remove_file_retry(f) {
                        log(&format!(
                            "warning: rollback could not remove {}: {re}",
                            f.display()
                        ));
                    }
                    if *had {
                        let backup = with_ext(f, ".nt-old");
                        if let Err(re) = rename_fn(&backup, f) {
                            log(&format!(
                                "warning: rollback could not restore {}: {re}",
                                f.display()
                            ));
                        }
                    }
                }
                cleanup_new();
                if created_dir {
                    let _ = fs::remove_dir_all(dir);
                }
                return Err(format!(
                    "cannot replace {}: {e} (is another program using it?)",
                    fin.display()
                ));
            }
        }
    }
    for (f, had) in &done {
        if *had {
            let _ = fs::remove_file(with_ext(f, ".nt-old"));
        }
    }
    Ok(())
}

// ---- install ----

fn install(o: &Options, deadline: Option<Instant>) -> R<()> {
    let exe = std::env::current_exe().map_err(|e| s2f(format!("cannot find this program: {e}")))?;
    let bytes = fs::read(&exe).map_err(|e| s2f(format!("cannot read {}: {e}", exe.display())))?;
    // Nothing is written anywhere before the payload hash and the zip are verified.
    let pl = match payload::open(&bytes) {
        Ok(Some(p)) => p,
        Ok(None) => {
            return fail(
                "This file carries no NekoTerm payload (it is the uninstaller stub). Use the NekoTerm-Setup-<version>-<arch>.exe download.",
            );
        }
        Err(e) => return fail(e),
    };
    let entries = payload::read_zip(pl.zip).map_err(s2f)?;
    let version = text_of(&entries, "version.txt")?;
    let arch = text_of(&entries, "arch.txt")?;
    if !valid_version(&version) {
        return fail(format!(
            "The payload version {version:?} is not valid; the installer is damaged."
        ));
    }
    for need in ["nekoterm.exe", "conpty.dll", "OpenConsole.exe"] {
        if !entries.iter().any(|e| e.rel == need) {
            return fail(format!(
                "The payload has no {need}; the installer is damaged."
            ));
        }
    }
    if entries
        .iter()
        .any(|e| e.rel.eq_ignore_ascii_case(MANIFEST) || e.rel.eq_ignore_ascii_case(UNINSTALLER))
    {
        return fail("The payload contains reserved file names; the installer is damaged.");
    }
    let native = sys::native_arch();
    let fits = (arch == "arm64" && native == "arm64")
        || (arch == "x64" && (native == "x64" || native == "arm64"));
    if !fits {
        return fail(format!(
            "This is the {arch} installer but this PC has a {native} processor. Download the matching installer."
        ));
    }

    let dir = resolve_dir(o)?;
    // Everything this version installs (payload without the .ps1 scripts, then the bare stub as uninstall.exe).
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    for e in &entries {
        if !e.rel.to_ascii_lowercase().ends_with(".ps1") {
            files.push((e.rel.clone(), e.data.clone()));
        }
    }
    files.push((UNINSTALLER.into(), bytes[..pl.stub_len].to_vec()));
    let old = match fs::symlink_metadata(&dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return fail(format!("cannot examine {}: {e}", dir.display())),
        Ok(m) if m.file_type().is_symlink() || !m.is_dir() => {
            return fail(format!(
                "{} is a file or a link; choose another folder.",
                dir.display()
            ));
        }
        Ok(_) => match read_manifest(&dir).map_err(s2f)? {
            Some(m) => Some(m),
            None => {
                let known: Vec<String> = files
                    .iter()
                    .map(|(r, _)| r.to_lowercase())
                    .chain(std::iter::once(MANIFEST.to_string()))
                    .collect();
                if !dir_is_ours(&dir, &known) {
                    return fail(format!(
                        "{} already holds files that were not installed by NekoTerm Setup. Nothing was changed; choose another folder.",
                        dir.display()
                    ));
                }
                None
            }
        },
    };
    let downgrade = old
        .as_ref()
        .is_some_and(|m| payload::is_downgrade(&version, &m.version));
    if downgrade {
        log(&format!(
            "warning: downgrade from {} to {version}",
            old.as_ref().map(|m| m.version.as_str()).unwrap_or("?")
        ));
    }
    let mut desktop = o.desktop;
    if !o.silent {
        let what = match &old {
            Some(m) if downgrade => format!(
                "A newer NekoTerm ({}) is installed. Replace it with the OLDER {version}",
                m.version
            ),
            Some(m) if !m.version.is_empty() => {
                format!("Upgrade NekoTerm {} to {version}", m.version)
            }
            Some(_) => format!("Reinstall NekoTerm {version}"),
            None => format!("Install NekoTerm {version}"),
        };
        if !sys::ask(
            &format!(
                "{what} for this user?\n\nFolder: {}\n\nNo administrator rights are needed. Your NekoTerm data is not touched.",
                dir.display()
            ),
            downgrade,
        ) {
            log("cancelled by the user");
            return Ok(());
        }
        if !desktop {
            desktop = sys::ask("Also create a desktop shortcut?", true);
        }
    }
    // After the "Install?" question, so the user is not asked to close the app for an install they then decline.
    if !ensure_not_running(&dir, deadline, o, running::Task::Install)? {
        return Ok(());
    }

    // Shortcut and registry names (test hooks may redirect them).
    let regkey = o.regkey.clone().unwrap_or_else(|| DEFAULT_REGKEY.into());
    let sm_dir = match &o.startmenu {
        Some(s) => Some(PathBuf::from(s)),
        None => sys::start_menu_programs(),
    };
    let mut want: Vec<PathBuf> = Vec::new();
    match &sm_dir {
        Some(d) => want.push(d.join("NekoTerm.lnk")),
        None => log("warning: no Start menu folder; no Start menu shortcut"),
    }
    if desktop {
        let dd = match &o.desktopdir {
            Some(s) => Some(PathBuf::from(s)),
            None => sys::desktop_dir(),
        };
        match dd {
            Some(d) => want.push(d.join("NekoTerm.lnk")),
            None => log("warning: no desktop folder; no desktop shortcut"),
        }
    }
    let mut recorded = want.clone();
    if let Some(m) = &old {
        for s in &m.shortcuts {
            if !recorded.iter().any(|r| same(r, s)) {
                recorded.push(s.clone());
            }
        }
    }

    let exe_path = dir.join("nekoterm.exe");
    let exe_str = exe_path.display().to_string();
    let manage_os = os_reg::should_manage(&regkey, o.no_os_integration);
    let os_plan = manage_os.then(|| os_reg::build_plan(&exe_str));
    let mut owned_schemes = Vec::new();
    if let Some(plan) = &os_plan {
        for (scheme, _) in &plan.direct_schemes {
            let exists = sys::hkcu_key_exists(&os_reg::scheme_subkey(scheme));
            let cmd = sys::read_hkcu_string(&os_reg::scheme_command_subkey(scheme), "");
            if os_reg::should_claim_scheme(exists, cmd.as_deref()) {
                owned_schemes.push((*scheme).to_string());
            }
        }
    }
    let manifest_os = os_reg::resolve_manifest_os(
        manage_os,
        owned_schemes.clone(),
        old.as_ref().map(|m| &m.os),
    );

    // The manifest is the last file written.
    let total: usize = files.iter().map(|(_, d)| d.len()).sum();
    let file_rels: Vec<String> = files.iter().map(|(rel, _)| rel.clone()).collect();
    let format_manifest = |os: &ManifestOs| {
        let mut mf =
            format!("{MANIFEST_HEADER}\nversion={version}\narch={arch}\nregkey={regkey}\n");
        for rel in &file_rels {
            mf.push_str(&format!("file={rel}\n"));
        }
        mf.push_str(&format!("file={MANIFEST}\n"));
        for s in &recorded {
            mf.push_str(&format!("shortcut={}\n", s.display()));
        }
        os.append_lines(&mut mf);
        mf
    };
    files.push((MANIFEST.into(), format_manifest(&manifest_os).into_bytes()));

    log(&format!(
        "installing {version} ({arch}) into {} (upgrade: {})",
        dir.display(),
        old.is_some()
    ));
    if old.is_some() || dir.exists() {
        sweep_leftovers(&dir);
    }
    commit_files(&dir, &files).map_err(s2f)?;
    // Files an older version had and this one lacks (refuse to follow symlinks/junctions).
    if let Some(m) = &old {
        for rel in &m.files {
            if !files.iter().any(|(r, _)| r.eq_ignore_ascii_case(rel)) {
                match check_no_links(&dir, rel) {
                    Ok(()) => {
                        let _ = remove_file_retry(&dir.join(rel));
                    }
                    Err(e) => log(&format!("warning: skipped obsolete file {rel}: {e}")),
                }
            }
        }
    }

    let unin = dir.join(UNINSTALLER);
    let entry = sys::write_uninstall_entry(
        &regkey,
        &[
            ("DisplayName", "NekoTerm".into()),
            ("DisplayVersion", version.clone()),
            ("Publisher", "NekoTerm".into()),
            ("DisplayIcon", exe_str.clone()),
            ("InstallLocation", dir.display().to_string()),
            (
                "UninstallString",
                format!("\"{}\" /uninstall", unin.display()),
            ),
            (
                "QuietUninstallString",
                format!("\"{}\" /uninstall /S", unin.display()),
            ),
        ],
        &[
            ("NoModify", 1),
            ("NoRepair", 1),
            ("EstimatedSize", (total / 1024 + 1) as u32),
        ],
    );
    let mut warnings = Vec::new();
    if let Err(e) = entry {
        warnings.push(format!("Apps & features entry: {e}"));
    }
    if let Some(plan) = &os_plan {
        for spec in &plan.keys {
            if let Err(e) = sys::write_hkcu_strings(&spec.subkey, &spec.values) {
                warnings.push(format!("OS integration: {e}"));
            }
        }
        let mut succeeded_schemes = Vec::new();
        for (scheme, specs) in &plan.direct_schemes {
            if manifest_os.owned_schemes.iter().any(|s| s == scheme) {
                let mut scheme_ok = true;
                for spec in specs {
                    if let Err(e) = sys::write_hkcu_strings(&spec.subkey, &spec.values) {
                        scheme_ok = false;
                        warnings.push(format!("OS integration ({scheme}): {e}"));
                    }
                }
                if scheme_ok {
                    succeeded_schemes.push((*scheme).to_string());
                }
            }
        }
        if succeeded_schemes != manifest_os.owned_schemes {
            let reconciled = ManifestOs {
                os_integration: manifest_os.os_integration,
                owned_schemes: succeeded_schemes,
            };
            let manifest_path = dir.join(MANIFEST);
            let tmp_path = with_ext(&manifest_path, ".nt-new");
            let write_res = fs::write(&tmp_path, format_manifest(&reconciled).as_bytes())
                .and_then(|()| rename_retry(&tmp_path, &manifest_path));
            if let Err(e) = write_res {
                let _ = fs::remove_file(&tmp_path);
                warnings.push(format!("OS integration manifest update: {e}"));
            }
        }
        sys::notify_assoc_changed();
    }
    let workdir = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| dir.clone());
    for lnk in &want {
        if let Err(e) =
            sys::create_shortcut(lnk, &exe_path, &workdir, "NekoTerm terminal and SSH client")
        {
            warnings.push(format!("shortcut {}: {e}", lnk.display()));
        }
    }
    for w in &warnings {
        log(&format!("warning: {w}"));
    }
    if o.relaunch {
        match sys::launch_unelevated(&exe_path, &workdir) {
            Ok(()) => log("relaunched NekoTerm"),
            Err(e) => log(&format!("warning: could not relaunch NekoTerm: {e}")),
        }
    } else if !o.silent {
        let mut msg = format!("NekoTerm {version} is installed.\n\nStart NekoTerm now?");
        if !warnings.is_empty() {
            msg = format!(
                "NekoTerm {version} is installed, with problems:\n{}\n\nStart NekoTerm now?",
                warnings.join("\n")
            );
        }
        if sys::ask(&msg, false) {
            if let Err(e) = sys::launch_unelevated(&exe_path, &workdir) {
                log(&format!("could not start NekoTerm: {e}"));
            }
        }
    }
    Ok(())
}

// ---- uninstall ----

fn with_ext(p: &Path, ext: &str) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(ext);
    PathBuf::from(s)
}

/// What `/purge` would delete: the data folder and the file names in it. Checked before anything is removed.
fn purge_plan() -> Result<Option<(PathBuf, Vec<String>)>, String> {
    let dd = match std::env::var_os("NEKOTERM_DATA_DIR") {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => match std::env::var_os("APPDATA") {
            Some(a) if !a.is_empty() => PathBuf::from(a).join("nekoterm"),
            _ => return Err("cannot find the data folder (APPDATA is not set)".into()),
        },
    };
    let ok_shape = dd.is_absolute()
        && dd.components().count() >= 3
        && !dd
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir));
    if !ok_shape {
        return Err(format!(
            "refusing to purge {} (not an absolute, dedicated folder)",
            dd.display()
        ));
    }
    if let Some(p) = std::env::var_os("USERPROFILE") {
        let p = PathBuf::from(p);
        let norm_dd = sys::canon(&dd);
        let norm_p = sys::canon(&p);
        let is_ancestor = norm_p
            .strip_prefix(&norm_dd)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('\\') || rest.starts_with('/'));
        if same(&dd, &p) || is_ancestor {
            return Err(format!(
                "refusing to purge {} (the profile folder or a parent of it)",
                dd.display()
            ));
        }
    }
    let Some(victims) = purge_plan_in(&dd)? else {
        return Ok(None);
    };
    Ok(Some((dd, victims)))
}

fn purge_plan_in(dd: &Path) -> Result<Option<Vec<String>>, String> {
    match fs::symlink_metadata(dd) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            log(&format!("purge: {} does not exist", dd.display()));
            return Ok(None);
        }
        Err(e) => return Err(format!("cannot examine {}: {e}", dd.display())),
        Ok(m) if m.file_type().is_symlink() || !m.is_dir() => {
            return Err(format!(
                "refusing to purge {} (a link or a file)",
                dd.display()
            ));
        }
        Ok(_) => {}
    }
    // Delete companion WAL/SHM/journal and export files before `nekoterm.db` so an interrupted
    // purge still finds remaining files on retry.
    let mut victims: Vec<String> = ["nekoterm.db-wal", "nekoterm.db-shm", "nekoterm.db-journal"]
        .into_iter()
        .map(String::from)
        .collect();
    if let Ok(rd) = fs::read_dir(dd) {
        let mut exports = Vec::new();
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            let digits = n
                .strip_prefix("nekoterm-export-")
                .and_then(|r| r.strip_suffix(".json"));
            if digits.is_some_and(|d| !d.is_empty() && d.chars().all(|c| c.is_ascii_digit())) {
                exports.push(n);
            }
        }
        exports.sort();
        victims.extend(exports);
    }
    victims.push("nekoterm.db".into());
    // A victim that is a link would send the delete elsewhere.
    for v in &victims {
        if is_link(&dd.join(v)).map_err(|e| format!("cannot examine {v}: {e}"))? {
            return Err(format!(
                "refusing to purge: {} is a link",
                dd.join(v).display()
            ));
        }
    }
    let any_present = victims
        .iter()
        .any(|v| fs::symlink_metadata(dd.join(v)).is_ok());
    if !any_present {
        log(&format!(
            "purge: {} holds no NekoTerm database or data files; nothing to remove",
            dd.display()
        ));
        return Ok(None);
    }
    Ok(Some(victims))
}

fn purge_run(dd: &Path, victims: &[String]) -> Result<(), String> {
    log(&format!(
        "purge: removing NekoTerm data files in {}",
        dd.display()
    ));
    for v in victims {
        match remove_file_retry(&dd.join(v)) {
            Ok(()) => log(&format!("purge: removed {v}")),
            Err(e) => return Err(format!("cannot remove {}: {e}", dd.join(v).display())),
        }
    }
    Ok(())
}

/// A copy of this exe in %TEMP% under a random name, created new (never an existing file or a planted link).
fn make_temp_copy(exe: &Path) -> Result<PathBuf, String> {
    use std::hash::{BuildHasher, Hasher};
    let bytes = fs::read(exe).map_err(|e| format!("cannot read {}: {e}", exe.display()))?;
    let mut last = String::new();
    for _ in 0..8 {
        let r = std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish();
        let tmp = std::env::temp_dir().join(format!(
            "NekoTerm-Uninstall-{:08x}{:016x}.exe",
            std::process::id(),
            r
        ));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(mut f) => {
                return match f.write_all(&bytes).and_then(|_| f.sync_all()) {
                    Ok(()) => Ok(tmp),
                    Err(e) => {
                        drop(f);
                        let _ = fs::remove_file(&tmp);
                        Err(format!("cannot write {}: {e}", tmp.display()))
                    }
                };
            }
            Err(e) => last = format!("cannot create {}: {e}", tmp.display()),
        }
    }
    Err(last)
}

fn is_plain_file(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| !m.file_type().is_symlink() && m.is_file())
}

fn has_manifest(dir: &Path) -> bool {
    let manifest = dir.join(MANIFEST);
    is_plain_file(&manifest) || is_plain_file(&with_ext(&manifest, ".nt-old"))
}

fn resolve_uninstall_dir(o: &Options, exe: &Path) -> R<PathBuf> {
    match &o.dir {
        Some(_) => resolve_dir(o),
        None => match exe.parent() {
            Some(p) if has_manifest(p) => Ok(p.to_path_buf()),
            _ => default_dir(),
        },
    }
}

fn remove_manifests(dir: &Path) {
    let manifest = dir.join(MANIFEST);
    let _ = remove_file_retry(&manifest);
    let _ = remove_file_retry(&with_ext(&manifest, ".nt-old"));
}

fn uninstall(o: &Options) -> R<()> {
    let exe = std::env::current_exe().map_err(|e| s2f(format!("cannot find this program: {e}")))?;
    let dir = resolve_uninstall_dir(o, &exe)?;
    match fs::symlink_metadata(&dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return fail(format!(
                "{} is not a NekoTerm installation made by NekoTerm Setup (no {MANIFEST}). Nothing was removed.",
                dir.display()
            ));
        }
        Err(e) => return fail(format!("cannot examine {}: {e}", dir.display())),
        Ok(m) if m.file_type().is_symlink() || !m.is_dir() => {
            return fail(format!(
                "refusing to uninstall from {} (a file or a link). Nothing was removed.",
                dir.display()
            ));
        }
        Ok(_) => {}
    }
    let m = match read_manifest(&dir).map_err(s2f)? {
        Some(m) => m,
        None => {
            return fail(format!(
                "{} is not a NekoTerm installation made by NekoTerm Setup (no {MANIFEST}). Nothing was removed.",
                dir.display()
            ));
        }
    };
    let inside = sys::canon(&exe).starts_with(&format!("{}\\", sys::canon(&dir)));
    if !o.silent && !o.relocated {
        let v = if m.version.is_empty() {
            String::new()
        } else {
            format!(" {}", m.version)
        };
        let extra = if o.purge {
            "\n\nYour NekoTerm database and exports will ALSO be deleted."
        } else {
            "\n\nYour NekoTerm data is kept."
        };
        if !sys::ask(
            &format!("Uninstall NekoTerm{v} from {}?{extra}", dir.display()),
            false,
        ) {
            log("uninstall cancelled by the user");
            return Ok(());
        }
    }
    if !ensure_not_running(&dir, None, o, running::Task::Uninstall)? {
        return Ok(());
    }
    if inside && !o.relocated {
        // A running exe cannot delete itself or its folder: continue from a copy in %TEMP%, and wait for it.
        let tmp = make_temp_copy(&exe).map_err(s2f)?;
        let mut args = vec![
            "/uninstall".to_string(),
            "/relocated".into(),
            format!("/parent={}", std::process::id()),
            format!("/dir={}", dir.display()),
        ];
        if o.silent {
            args.push("/S".into());
        }
        if o.purge {
            args.push("/purge".into());
        }
        if let Some(ms) = o.uitest {
            args.push(format!("/uitest={ms}"));
        }
        log(&format!("continuing from {}", tmp.display()));
        let st = Command::new(&tmp)
            .args(&args)
            .current_dir(std::env::temp_dir())
            .status();
        // The copy has ended (its cleanup helper may try the same delete later: harmless).
        let _ = remove_file_retry(&tmp);
        let st = st.map_err(|e| s2f(format!("cannot start the uninstaller copy: {e}")))?;
        return match st.code() {
            Some(0) => Ok(()),
            c => Err(Fail {
                code: c.unwrap_or(1),
                msg: String::new(),
            }),
        };
    }
    let _ = std::env::set_current_dir(std::env::temp_dir());

    // 1. Everything that can fail is checked before anything is removed: the purge plan, links, and every file
    //    renamed aside (a locked file cannot be renamed). On any problem all renames are undone: nothing changed.
    let purge = if o.purge {
        purge_plan().map_err(|e| s2f(format!("{e}. Nothing was removed.")))?
    } else {
        None
    };
    let exe_path = dir.join("nekoterm.exe");
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut problems: Vec<String> = Vec::new();
    for rel in &m.files {
        if rel.eq_ignore_ascii_case(MANIFEST) || rel.eq_ignore_ascii_case(UNINSTALLER) {
            continue;
        }
        if let Err(e) = check_no_links(&dir, rel) {
            problems.push(e);
            continue;
        }
        let from = dir.join(rel);
        match fs::symlink_metadata(&from) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                log(&format!("cannot examine {}: {e}", from.display()));
                problems.push(format!(
                    "{rel}: {}",
                    plain::file_problem(e.kind(), e.raw_os_error())
                ));
                continue;
            }
            Ok(_) => {}
        }
        let to = with_ext(&from, ".nt-del");
        match rename_retry(&from, &to) {
            Ok(()) => moved.push((from, to)),
            Err(e) => {
                log(&format!("cannot move {} aside: {e}", from.display()));
                problems.push(format!(
                    "{rel}: {}",
                    plain::file_problem(e.kind(), e.raw_os_error())
                ));
            }
        }
    }
    if !problems.is_empty() {
        for (from, to) in moved.iter().rev() {
            let _ = fs::rename(to, from);
        }
        return fail(format!(
            "NekoTerm was NOT uninstalled; nothing was removed. Close whatever uses these files and run the uninstall again:\n{}",
            problems
                .iter()
                .take(4)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        ));
    }

    // 2. Delete the files (already out of the way). A failure here leaves a `.nt-del` file and a warning.
    let mut stuck = Vec::new();
    for (_, to) in &moved {
        if let Err(e) = remove_file_retry(to) {
            log(&format!("warning: cannot delete {}: {e}", to.display()));
            stuck.push(to.display().to_string());
        }
    }
    // 3. The data, only when asked. If it fails the manifest, registry entry and uninstall.exe are still there,
    //    so running the uninstall again finishes the job.
    if let Some((dd, victims)) = &purge {
        purge_run(dd, victims).map_err(|e| {
            s2f(format!(
                "NekoTerm's program files are removed, but the data could not be deleted: {e}\nRun {} /uninstall /purge again to finish.",
                dir.join(UNINSTALLER).display()
            ))
        })?;
    }
    // 4. Shortcuts and the registry entry only now that the files are gone.
    for lnk in &m.shortcuts {
        if let Some(t) = sys::shortcut_target(lnk) {
            if same(&t, &exe_path) {
                match fs::remove_file(lnk) {
                    Ok(()) => log(&format!("removed shortcut {}", lnk.display())),
                    Err(e) => log(&format!("warning: shortcut {}: {e}", lnk.display())),
                }
            }
        }
    }
    let loc = sys::read_uninstall_string(&m.regkey, "InstallLocation");
    let owns_reg = loc.as_deref().is_some_and(|l| same(Path::new(l), &dir));
    if owns_reg && !sys::delete_uninstall_entry(&m.regkey) {
        log("warning: could not delete the uninstall registry entry");
    }
    let owns_os = m.os.os_integration
        && os_reg::should_manage(&m.regkey, false)
        && (owns_reg || loc.is_none());
    if owns_os {
        let exe_str = exe_path.display().to_string();
        let scheme_cmds: Vec<(String, Option<String>)> =
            m.os.owned_schemes
                .iter()
                .map(|s| {
                    let cmd = sys::read_hkcu_string(&os_reg::scheme_command_subkey(s), "");
                    (s.clone(), cmd)
                })
                .collect();
        for tree in os_reg::owned_trees_to_delete(&m.os.owned_schemes, &scheme_cmds, &exe_str) {
            if !sys::delete_hkcu_tree(&tree) {
                log(&format!("warning: could not delete HKCU\\{tree}"));
            }
        }
        if !sys::delete_hkcu_value(os_reg::REGISTERED_APPS_KEY, os_reg::REGISTERED_APP_NAME) {
            log("warning: could not delete RegisteredApplications\\NekoTerm");
        }
        sys::delete_hkcu_empty_key(os_reg::CAPABILITIES_ROOT);
        sys::notify_assoc_changed();
    }
    remove_manifests(&dir);
    // Empty folders, every level below the install folder, deepest first.
    let mut subs = std::collections::BTreeSet::new();
    for r in &m.files {
        let mut p = Path::new(r).parent();
        while let Some(a) = p {
            if a.as_os_str().is_empty() {
                break;
            }
            subs.insert(dir.join(a));
            p = a.parent();
        }
    }
    let mut subs: Vec<PathBuf> = subs.into_iter().collect();
    subs.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    for s in subs {
        let _ = fs::remove_dir(s);
    }

    let unin = dir.join(UNINSTALLER);
    let mut note = String::new();
    if !stuck.is_empty() {
        note = format!(
            "\n\nThese files could not be deleted; remove them by hand:\n{}",
            stuck.join("\n")
        );
    }
    if !o.silent {
        sys::message(&format!("NekoTerm was uninstalled.{note}"), Icon::Info);
    }
    if o.relocated {
        // uninstall.exe is still mapped by the process that started us (it is waiting for us), and a process
        // that has just exited can hold its image a little longer (more so under emulation). A detached Windows
        // PowerShell waits for that process to end, then removes uninstall.exe (retrying for about 20 s), the
        // folder (only if empty) and this copy. The paths and the process id travel in environment variables,
        // so no character in them can change the command.
        let sys_root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("C:\\Windows"));
        let ps = sys_root
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe");
        let script = "$ErrorActionPreference='SilentlyContinue'; if ($env:NT_PID) { Wait-Process -Id ([int]$env:NT_PID) -Timeout 120 }; for ($i = 0; $i -lt 40; $i++) { Remove-Item -LiteralPath $env:NT_U -Force; if (-not (Test-Path -LiteralPath $env:NT_U)) { break }; Start-Sleep -Milliseconds 500 }; try { [IO.Directory]::Delete($env:NT_D, $false) } catch { }; for ($i = 0; $i -lt 20; $i++) { Remove-Item -LiteralPath $env:NT_T -Force; if (-not (Test-Path -LiteralPath $env:NT_T)) { break }; Start-Sleep -Milliseconds 500 }";
        let mut cmd = Command::new(&ps);
        cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            script,
        ])
        .env("NT_U", &unin)
        .env("NT_D", &dir)
        .env("NT_T", &exe);
        if let Some(pid) = o.parent {
            cmd.env("NT_PID", pid.to_string());
        }
        let sp = cmd
            .current_dir(std::env::temp_dir())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
        if let Err(e) = sp {
            log(&format!("warning: cannot start the cleanup helper: {e}"));
            if !o.silent {
                sys::message(
                    &format!(
                        "NekoTerm is uninstalled, but the folder {} could not be cleaned up. Delete it by hand.",
                        dir.display()
                    ),
                    Icon::Info,
                );
            }
        }
    } else {
        let _ = fs::remove_file(&unin);
        let _ = fs::remove_dir(&dir);
    }
    Ok(())
}

/// Removes a file, retrying for a few seconds: a process that just exited (or a virus scanner) can still hold
/// the file for a moment, and a freshly killed process under emulation holds it longer.
fn remove_file_retry(p: &Path) -> std::io::Result<()> {
    remove_file_retry_for(p, Duration::from_secs(6))
}

/// Removes a file, trying every 250 ms for up to `total`. A missing file counts as removed.
fn remove_file_retry_for(p: &Path, total: Duration) -> std::io::Result<()> {
    let start = Instant::now();
    loop {
        match fs::remove_file(p) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) if start.elapsed() >= total => return Err(e),
            Err(_) => std::thread::sleep(Duration::from_millis(250)),
        }
    }
}

fn rename_retry_with(
    from: &Path,
    to: &Path,
    delay: Duration,
    mut rename_op: impl FnMut(&Path, &Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let mut last = None;
    for i in 0..24 {
        match rename_op(from, to) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last = Some(e);
                if i < 23 && !delay.is_zero() {
                    std::thread::sleep(delay);
                }
            }
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("rename failed")))
}

fn rename_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    rename_retry_with(from, to, Duration::from_millis(250), |f, t| {
        fs::rename(f, t)
    })
}

#[cfg(test)]
mod tests {
    use super::valid_version;

    #[test]
    fn release_candidate_versions_are_valid_payload_versions() {
        // version.txt of an rc package, what DisplayVersion and the manifest then hold.
        for ok in ["0.1.0", "0.1.0-rc.1", "10.20.30-rc.12"] {
            assert!(valid_version(ok), "{ok}");
        }
        for bad in ["", "-rc.1", "0.1.0 rc", "0.1.0/rc.1"] {
            assert!(!valid_version(bad), "{bad}");
        }
    }
}

#[cfg(test)]
mod running_tests {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;

    /// Opens `p` with read and write sharing only, so it cannot be deleted while held (std also shares delete).
    fn hold(p: &Path) -> fs::File {
        fs::OpenOptions::new()
            .read(true)
            .share_mode(1 | 2)
            .open(p)
            .unwrap()
    }

    #[test]
    fn the_running_refusal_shows_no_process_ids() {
        let f = running_error();
        assert_eq!(f.code, 3);
        for bad in ["4242", "17", "process id", "process"] {
            assert!(!f.msg.contains(bad), "{bad:?} in {:?}", f.msg);
        }
    }

    /// A file another program holds open (no delete sharing, as a just-exited app's image is held) cannot be
    /// removed; the retry helper keeps trying and succeeds once the holder lets go.
    #[test]
    fn remove_file_retry_waits_for_a_held_file() {
        let dir = std::env::temp_dir().join(format!("nt-setup-retry-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("held.exe");
        fs::write(&p, b"x").unwrap();
        let held = hold(&p);
        assert!(fs::remove_file(&p).is_err(), "the file is not held");
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1200));
            drop(held);
        });
        let start = Instant::now();
        assert!(remove_file_retry_for(&p, Duration::from_secs(10)).is_ok());
        assert!(start.elapsed() >= Duration::from_millis(1000));
        t.join().unwrap();
        assert!(!p.exists());
        // Held for longer than the allowance: fails, without hanging.
        fs::write(&p, b"x").unwrap();
        let held = hold(&p);
        let start = Instant::now();
        assert!(remove_file_retry_for(&p, Duration::from_millis(600)).is_err());
        assert!(start.elapsed() < Duration::from_secs(5));
        drop(held);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn purge_plan_puts_db_last_and_finds_companions_when_db_missing() {
        let dir = std::env::temp_dir().join(format!("nt-setup-purge-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Empty data dir -> None.
        assert!(purge_plan_in(&dir).unwrap().is_none());

        // Full set: nekoterm.db must come LAST after companions and exports.
        for name in [
            "nekoterm.db",
            "nekoterm.db-wal",
            "nekoterm.db-shm",
            "nekoterm.db-journal",
            "nekoterm-export-12345.json",
        ] {
            fs::write(dir.join(name), b"x").unwrap();
        }
        let victims = purge_plan_in(&dir).unwrap().expect("purge plan");
        assert_eq!(victims.last().map(String::as_str), Some("nekoterm.db"));
        assert!(victims.contains(&"nekoterm.db-wal".to_string()));
        assert!(victims.contains(&"nekoterm.db-shm".to_string()));
        assert!(victims.contains(&"nekoterm.db-journal".to_string()));
        assert!(victims.contains(&"nekoterm-export-12345.json".to_string()));

        // Partial retry after nekoterm.db was already deleted: companions still trigger purge.
        fs::remove_file(dir.join("nekoterm.db")).unwrap();
        let retry_victims = purge_plan_in(&dir).unwrap().expect("retry purge plan");
        assert_eq!(
            retry_victims.last().map(String::as_str),
            Some("nekoterm.db")
        );
        assert!(retry_victims.contains(&"nekoterm.db-wal".to_string()));

        // Export alone (without db or wal) also triggers purge.
        fs::remove_file(dir.join("nekoterm.db-wal")).unwrap();
        fs::remove_file(dir.join("nekoterm.db-shm")).unwrap();
        fs::remove_file(dir.join("nekoterm.db-journal")).unwrap();
        assert!(purge_plan_in(&dir).unwrap().is_some());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn uninstall_locates_nt_old_manifest_and_removes_both_manifests() {
        let dir = std::env::temp_dir().join(format!("nt-setup-unin-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let exe = dir.join(UNINSTALLER);
        fs::write(&exe, b"exe").unwrap();
        let old_manifest = with_ext(&dir.join(MANIFEST), ".nt-old");
        fs::write(&old_manifest, format!("{MANIFEST_HEADER}\nversion=0.1.0\n")).unwrap();

        let opts = Options::default();
        let resolved = resolve_uninstall_dir(&opts, &exe).unwrap_or_else(|_| panic!("resolve"));
        assert_eq!(resolved, dir);

        fs::write(dir.join(MANIFEST), b"new").unwrap();
        remove_manifests(&dir);
        assert!(!dir.join(MANIFEST).exists());
        assert!(!old_manifest.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn commit_files_uses_retry_for_new_and_rollback_old_and_restores_on_failure() {
        let dir = std::env::temp_dir().join(format!("nt-setup-commit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.txt"), b"old-a").unwrap();
        fs::write(dir.join("b.txt"), b"old-b").unwrap();

        // (a) rename_retry_with recovers from transient PermissionDenied errors and stops after 24 attempts.
        let mut transient_attempts = 0usize;
        rename_retry_with(
            &dir.join("a.txt"),
            &dir.join("a-renamed.txt"),
            Duration::ZERO,
            |from, to| {
                transient_attempts += 1;
                if transient_attempts < 3 {
                    return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
                }
                fs::rename(from, to)
            },
        )
        .expect("transient PermissionDenied recovers on retry");
        assert_eq!(transient_attempts, 3);
        rename_retry(&dir.join("a-renamed.txt"), &dir.join("a.txt"))
            .expect("rename_retry succeeds directly");

        let mut exhausted_attempts = 0usize;
        let exhausted = rename_retry_with(
            &dir.join("a.txt"),
            &dir.join("a-never.txt"),
            Duration::ZERO,
            |_from, _to| {
                exhausted_attempts += 1;
                Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            },
        )
        .unwrap_err();
        assert_eq!(exhausted.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(exhausted_attempts, 24);

        // (b) commit_files_with invokes rename_fn for `.nt-new` -> final (succeeding),
        // and on failure of `.nt-new` -> final invokes rename_fn to roll back `.nt-old` -> final.
        let mut new_renames = Vec::new();
        let files = vec![
            ("a.txt".to_string(), b"new-a".to_vec()),
            ("b.txt".to_string(), b"new-b".to_vec()),
        ];
        commit_files_with(&dir, &files, |from, to| {
            let from_name = from
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();
            let to_name = to
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();
            if from_name.ends_with(".nt-new") {
                new_renames.push((from_name, to_name));
            }
            fs::rename(from, to)
        })
        .expect("commit succeeds");
        assert_eq!(
            new_renames,
            vec![
                ("a.txt.nt-new".to_string(), "a.txt".to_string()),
                ("b.txt.nt-new".to_string(), "b.txt".to_string()),
            ]
        );
        assert_eq!(fs::read(dir.join("a.txt")).unwrap(), b"new-a");
        assert_eq!(fs::read(dir.join("b.txt")).unwrap(), b"new-b");

        // Failure moving `b.txt.nt-new` -> `b.txt` triggers rollback via rename_fn for both `b.txt.nt-old` and `a.txt.nt-old`.
        let mut rollback_renames = Vec::new();
        let files2 = vec![
            ("a.txt".to_string(), b"v3-a".to_vec()),
            ("b.txt".to_string(), b"v3-b".to_vec()),
        ];
        let err = commit_files_with(&dir, &files2, |from, to| {
            let from_name = from.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let to_name = to.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if from_name == "b.txt.nt-new" {
                return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
            }
            if from_name.ends_with(".nt-old") {
                rollback_renames.push((from_name.to_string(), to_name.to_string()));
            }
            fs::rename(from, to)
        })
        .unwrap_err();
        assert!(err.contains("cannot replace"), "{err}");
        assert_eq!(
            rollback_renames,
            vec![
                ("b.txt.nt-old".to_string(), "b.txt".to_string()),
                ("a.txt.nt-old".to_string(), "a.txt".to_string()),
            ]
        );
        assert_eq!(fs::read(dir.join("a.txt")).unwrap(), b"new-a");
        assert_eq!(fs::read(dir.join("b.txt")).unwrap(), b"new-b");
        assert!(!dir.join("a.txt.nt-new").exists());
        assert!(!dir.join("b.txt.nt-new").exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
