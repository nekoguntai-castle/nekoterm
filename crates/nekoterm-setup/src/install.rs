//! Install, upgrade and uninstall. Per user, no administrator rights, nothing outside the install folder
//! except the HKCU uninstall entry and the shortcuts, all recorded in `install-manifest.txt`.

use std::fs;
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use crate::cli::{self, Options};
use crate::payload::{self, Entry};
use crate::sys::{self, Icon};

const MANIFEST: &str = "install-manifest.txt";
const MANIFEST_HEADER: &str = "NekoTerm-install-manifest 1";
const UNINSTALLER: &str = "uninstall.exe";
const DEFAULT_REGKEY: &str = "NekoTerm";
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
        install(&opts)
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
}

fn read_manifest(dir: &Path) -> Result<Option<Manifest>, String> {
    let text = match fs::read_to_string(dir.join(MANIFEST)) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read {}: {e}", dir.join(MANIFEST).display())),
    };
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some(MANIFEST_HEADER) {
        return Err(format!(
            "{} is not a NekoTerm install manifest",
            dir.join(MANIFEST).display()
        ));
    }
    let mut m = Manifest {
        version: String::new(),
        files: vec![],
        shortcuts: vec![],
        regkey: DEFAULT_REGKEY.into(),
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
            if !v.is_empty()
                && v.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            {
                m.regkey = v.to_string();
            }
        }
    }
    Ok(Some(m))
}

fn running_error(dir: &Path, pids: &[u32]) -> Fail {
    let ids: Vec<String> = pids.iter().map(|p| p.to_string()).collect();
    Fail {
        code: 3,
        msg: format!(
            "NekoTerm is running from {} (process id {}). Close NekoTerm and run Setup again.",
            dir.display(),
            ids.join(", ")
        ),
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

// ---- file swap ----

/// Writes every file as `<name>.nt-new`, then renames each into place (an existing file goes to
/// `<name>.nt-old` first). Any failure puts everything back. The manifest is the last entry.
fn commit_files(dir: &Path, files: &[(String, Vec<u8>)]) -> Result<(), String> {
    let created_dir = !dir.exists();
    fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let with_ext = |p: &Path, ext: &str| {
        let mut s = p.as_os_str().to_owned();
        s.push(ext);
        PathBuf::from(s)
    };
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
            let mut f = fs::File::create(&tmp)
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
                rename_retry(fin, &old)?;
            }
            if let Err(e) = fs::rename(with_ext(fin, ".nt-new"), fin) {
                if had_old {
                    let _ = fs::rename(&old, fin);
                }
                return Err(e);
            }
            Ok(())
        })();
        match step {
            Ok(()) => done.push((fin.clone(), had_old)),
            Err(e) => {
                for (f, had) in done.iter().rev() {
                    let _ = fs::remove_file(f);
                    if *had {
                        let _ = fs::rename(with_ext(f, ".nt-old"), f);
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

fn install(o: &Options) -> R<()> {
    let exe = std::env::current_exe().map_err(|e| s2f(format!("cannot find this program: {e}")))?;
    let bytes = fs::read(&exe).map_err(|e| s2f(format!("cannot read {}: {e}", exe.display())))?;
    // Nothing is written anywhere before the payload hash and the zip are verified.
    let pl = match payload::open(&bytes) {
        Ok(Some(p)) => p,
        Ok(None) => return fail("This file carries no NekoTerm payload (it is the uninstaller stub). Use the NekoTerm-Setup-<version>-<arch>.exe download."),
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
        return fail(format!("This is the {arch} installer but this PC has a {native} processor. Download the matching installer."));
    }

    let dir = resolve_dir(o)?;
    let old = match fs::symlink_metadata(&dir) {
        Err(_) => None,
        Ok(m) if m.file_type().is_symlink() || !m.is_dir() => {
            return fail(format!(
                "{} is a file or a link; choose another folder.",
                dir.display()
            ))
        }
        Ok(_) => match read_manifest(&dir).map_err(s2f)? {
            Some(m) => Some(m),
            None => {
                let empty = fs::read_dir(&dir)
                    .map(|mut d| d.next().is_none())
                    .unwrap_or(false);
                if !empty {
                    return fail(format!(
                        "{} already holds files that were not installed by NekoTerm Setup. Nothing was changed; choose another folder.",
                        dir.display()
                    ));
                }
                None
            }
        },
    };
    let pids = sys::processes_running_from(&dir);
    if !pids.is_empty() {
        return Err(running_error(&dir, &pids));
    }

    let mut desktop = o.desktop;
    if !o.silent {
        let what = match &old {
            Some(m) if !m.version.is_empty() => {
                format!("Upgrade NekoTerm {} to {version}", m.version)
            }
            Some(_) => format!("Reinstall NekoTerm {version}"),
            None => format!("Install NekoTerm {version}"),
        };
        if !sys::ask(&format!("{what} for this user?\n\nFolder: {}\n\nNo administrator rights are needed. Your NekoTerm data is not touched.", dir.display()), false) {
            log("cancelled by the user");
            return Ok(());
        }
        if !desktop {
            desktop = sys::ask("Also create a desktop shortcut?", true);
        }
    }
    // Closed between the first check and the prompts?
    let pids = sys::processes_running_from(&dir);
    if !pids.is_empty() {
        return Err(running_error(&dir, &pids));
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

    // Build the file list: payload (no .ps1 scripts), uninstall.exe (the bare stub), manifest last.
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    for e in &entries {
        if !e.rel.to_ascii_lowercase().ends_with(".ps1") {
            files.push((e.rel.clone(), e.data.clone()));
        }
    }
    files.push((UNINSTALLER.into(), bytes[..pl.stub_len].to_vec()));
    let total: usize = files.iter().map(|(_, d)| d.len()).sum();
    let mut mf = format!("{MANIFEST_HEADER}\nversion={version}\narch={arch}\nregkey={regkey}\n");
    for (rel, _) in &files {
        mf.push_str(&format!("file={rel}\n"));
    }
    mf.push_str(&format!("file={MANIFEST}\n"));
    for s in &recorded {
        mf.push_str(&format!("shortcut={}\n", s.display()));
    }
    files.push((MANIFEST.into(), mf.into_bytes()));

    log(&format!(
        "installing {version} ({arch}) into {} (upgrade: {})",
        dir.display(),
        old.is_some()
    ));
    commit_files(&dir, &files).map_err(s2f)?;
    // Files an older version had and this one lacks.
    if let Some(m) = &old {
        for rel in &m.files {
            if !files.iter().any(|(r, _)| r.eq_ignore_ascii_case(rel)) {
                let _ = fs::remove_file(dir.join(rel));
            }
        }
    }

    let exe_path = dir.join("nekoterm.exe");
    let unin = dir.join(UNINSTALLER);
    let entry = sys::write_uninstall_entry(
        &regkey,
        &[
            ("DisplayName", "NekoTerm".into()),
            ("DisplayVersion", version.clone()),
            ("Publisher", "NekoTerm".into()),
            ("DisplayIcon", exe_path.display().to_string()),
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
    if !o.silent {
        let mut msg = format!("NekoTerm {version} is installed.\n\nStart NekoTerm now?");
        if !warnings.is_empty() {
            msg = format!(
                "NekoTerm {version} is installed, with problems:\n{}\n\nStart NekoTerm now?",
                warnings.join("\n")
            );
        }
        if sys::ask(&msg, false) {
            if let Err(e) = Command::new(&exe_path).current_dir(&workdir).spawn() {
                log(&format!("could not start NekoTerm: {e}"));
            }
        }
    }
    Ok(())
}

// ---- uninstall ----

fn purge_user_data() -> Result<(), String> {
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
        if same(&dd, &p) || p.starts_with(&dd) {
            return Err(format!(
                "refusing to purge {} (the profile folder or a parent of it)",
                dd.display()
            ));
        }
    }
    match fs::symlink_metadata(&dd) {
        Err(_) => {
            log(&format!("purge: {} does not exist", dd.display()));
            return Ok(());
        }
        Ok(m) if m.file_type().is_symlink() || !m.is_dir() => {
            return Err(format!(
                "refusing to purge {} (a link or a file)",
                dd.display()
            ))
        }
        Ok(_) => {}
    }
    if !dd.join("nekoterm.db").is_file() {
        log(&format!(
            "purge: {} holds no nekoterm.db; nothing removed",
            dd.display()
        ));
        return Ok(());
    }
    let mut victims = vec![
        "nekoterm.db",
        "nekoterm.db-wal",
        "nekoterm.db-shm",
        "nekoterm.db-journal",
    ]
    .into_iter()
    .map(String::from)
    .collect::<Vec<_>>();
    if let Ok(rd) = fs::read_dir(&dd) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            let digits = n
                .strip_prefix("nekoterm-export-")
                .and_then(|r| r.strip_suffix(".json"));
            if digits.is_some_and(|d| !d.is_empty() && d.chars().all(|c| c.is_ascii_digit())) {
                victims.push(n);
            }
        }
    }
    log(&format!(
        "purge: removing NekoTerm data files in {}",
        dd.display()
    ));
    for v in victims {
        match fs::remove_file(dd.join(&v)) {
            Ok(()) => log(&format!("purge: removed {v}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot remove {}: {e}", dd.join(&v).display())),
        }
    }
    Ok(())
}

fn uninstall(o: &Options) -> R<()> {
    let exe = std::env::current_exe().map_err(|e| s2f(format!("cannot find this program: {e}")))?;
    let dir = match &o.dir {
        Some(_) => resolve_dir(o)?,
        None => match exe.parent() {
            Some(p) if p.join(MANIFEST).is_file() => p.to_path_buf(),
            _ => default_dir()?,
        },
    };
    let m = match read_manifest(&dir).map_err(s2f)? {
        Some(m) => m,
        None => return fail(format!("{} is not a NekoTerm installation made by NekoTerm Setup (no {MANIFEST}). Nothing was removed.", dir.display())),
    };
    let pids = sys::processes_running_from(&dir);
    if !pids.is_empty() {
        return Err(running_error(&dir, &pids));
    }
    let inside = exe.starts_with(&dir)
        || exe.to_string_lossy().to_lowercase().starts_with(&format!(
            "{}\\",
            dir.to_string_lossy().to_lowercase().trim_end_matches('\\')
        ));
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
    if inside && !o.relocated {
        // A running exe cannot delete itself or its folder: continue from a copy in %TEMP%, and wait for it.
        let tmp =
            std::env::temp_dir().join(format!("NekoTerm-Uninstall-{}.exe", std::process::id()));
        fs::copy(&exe, &tmp).map_err(|e| {
            s2f(format!(
                "cannot copy the uninstaller to {}: {e}",
                tmp.display()
            ))
        })?;
        let mut args = vec![
            "/uninstall".to_string(),
            "/relocated".into(),
            format!("/dir={}", dir.display()),
        ];
        if o.silent {
            args.push("/S".into());
        }
        if o.purge {
            args.push("/purge".into());
        }
        log(&format!("continuing from {}", tmp.display()));
        let st = Command::new(&tmp)
            .args(&args)
            .current_dir(std::env::temp_dir())
            .status()
            .map_err(|e| s2f(format!("cannot start the uninstaller copy: {e}")))?;
        // The copy has ended (its cleanup helper may try the same delete later: harmless).
        let _ = remove_file_retry(&tmp);
        return match st.code() {
            Some(0) => Ok(()),
            c => Err(Fail {
                code: c.unwrap_or(1),
                msg: String::new(),
            }),
        };
    }
    let _ = std::env::set_current_dir(std::env::temp_dir());

    let exe_path = dir.join("nekoterm.exe");
    let mut failures = Vec::new();
    for rel in &m.files {
        if rel.eq_ignore_ascii_case(MANIFEST) || rel.eq_ignore_ascii_case(UNINSTALLER) {
            continue;
        }
        match remove_file_retry(&dir.join(rel)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => failures.push(format!("{rel}: {e}")),
        }
    }
    if !failures.is_empty() {
        return fail(format!(
            "Some files could not be removed, so the uninstall was stopped (it can be run again):\n{}",
            failures.iter().take(4).cloned().collect::<Vec<_>>().join("\n")
        ));
    }
    if o.purge {
        purge_user_data().map_err(s2f)?;
    }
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
    // The registry entry goes only if it is this install's.
    if let Some(loc) = sys::read_uninstall_string(&m.regkey, "InstallLocation") {
        if same(Path::new(&loc), &dir) && !sys::delete_uninstall_entry(&m.regkey) {
            log("warning: could not delete the uninstall registry entry");
        }
    }
    let _ = fs::remove_file(dir.join(MANIFEST));
    // Empty subfolders, deepest first.
    let mut subs: Vec<PathBuf> = m
        .files
        .iter()
        .filter_map(|r| Path::new(r).parent().map(|p| dir.join(p)))
        .filter(|p| *p != dir)
        .collect();
    subs.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    subs.dedup();
    for s in subs {
        let _ = fs::remove_dir(s);
    }

    let unin = dir.join(UNINSTALLER);
    if o.relocated {
        // uninstall.exe is still mapped by the process that started us. A detached cmd removes it, the
        // folder (only if empty) and this copy a moment after both processes have ended.
        let paths = [unin.clone(), dir.clone(), exe.clone()];
        let bad = |p: &Path| {
            p.to_string_lossy()
                .chars()
                .any(|c| matches!(c, '&' | '^' | '%' | '!' | '"'))
        };
        if paths.iter().any(|p| bad(p)) {
            log("warning: a path has special characters; uninstall.exe and its copy are left behind");
        } else {
            let sys_root = std::env::var_os("SystemRoot")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("C:\\Windows"));
            let cmdline = format!(
                "/d /c \"ping -n 3 127.0.0.1 >nul & del /f /q \"{}\" & rmdir \"{}\" & del /f /q \"{}\"\"",
                unin.display(),
                dir.display(),
                exe.display()
            );
            let sp = Command::new(sys_root.join("System32").join("cmd.exe"))
                .raw_arg(cmdline)
                .current_dir(std::env::temp_dir())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn();
            if let Err(e) = sp {
                log(&format!("warning: cannot start the cleanup helper: {e}"));
            }
        }
    } else {
        let _ = fs::remove_file(&unin);
        let _ = fs::remove_dir(&dir);
    }
    if !o.silent {
        sys::message("NekoTerm was uninstalled.", Icon::Info);
    }
    Ok(())
}

/// Removes a file, retrying for a few seconds: a process that just exited (or a virus scanner) can still hold
/// the file for a moment, and a freshly killed process under emulation holds it longer.
fn remove_file_retry(p: &Path) -> std::io::Result<()> {
    let mut last = None;
    for i in 0..24 {
        match fs::remove_file(p) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                last = Some(e);
                if i < 23 {
                    std::thread::sleep(std::time::Duration::from_millis(250));
                }
            }
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("remove failed")))
}

fn rename_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut last = None;
    for i in 0..24 {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last = Some(e);
                if i < 23 {
                    std::thread::sleep(std::time::Duration::from_millis(250));
                }
            }
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("rename failed")))
}
