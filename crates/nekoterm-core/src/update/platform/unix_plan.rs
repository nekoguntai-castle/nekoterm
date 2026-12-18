//! Pure decision, validation, archive extraction, and script-building helpers for macOS and Linux
//! auto-update.
//!
//! Kept free of OS-specific APIs so Windows, macOS, and Linux builds all compile and unit-test
//! every rule, path check, tar validation guard, and detached-updater argument list.

use super::super::MAX_DOWNLOAD_BYTES;
use flate2::read::GzDecoder;
use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};

/// Where the macOS detached updater writes its log, for the "update was not installed" toast.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) const MACOS_LOG_HINT: &str = "~/Library/Logs/NekoTerm-Update.log";

/// Where the Linux detached updater writes its log, for the "update was not installed" toast.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const LINUX_LOG_HINT: &str = "~/.local/state/nekoterm/update.log";

/// First line of a valid Linux package install manifest (`install-manifest.txt`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const LINUX_MANIFEST_HEADER: &str = "NekoTerm-linux-install-manifest 1";

/// Detached POSIX `/bin/sh` script for macOS `.dmg` updates.
///
/// Every runtime value is passed strictly via positional argv (`$1..$4`); this string is never
/// formatted or interpolated.
///
/// Positional parameters:
/// - `$1`: verified `.dmg` path
/// - `$2`: writable `NekoTerm.app` bundle path
/// - `$3`: PID of the running NekoTerm process to wait for (up to 60 s)
/// - `$4`: log file path
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) const STATIC_MACOS_SCRIPT: &str = r#"set -u
dmg=$1
app=$2
pid=$3
log=$4

log_dir=$(dirname "$log")
mkdir -p "$log_dir" 2>/dev/null || true
if touch "$log" 2>/dev/null; then
  exec >>"$log" 2>&1
fi
printf '\n=== NekoTerm macOS update started pid=%s ===\n' "$pid"

mnt=""
new_app=""
old_app=""
moved_old=0
# Set once the old process is gone: from then on a failed update starts the old app again.
app_gone=0
relaunched=0
cleanup() {
  if [ "$moved_old" -eq 1 ] && [ ! -e "$app" ] && [ -e "$old_app" ]; then
    mv "$old_app" "$app" || true
  fi
  if [ -n "$mnt" ]; then
    hdiutil detach -force "$mnt" >/dev/null 2>&1 || true
    rmdir "$mnt" >/dev/null 2>&1 || true
  fi
  if [ -n "$new_app" ]; then
    rm -rf "$new_app" >/dev/null 2>&1 || true
  fi
  if [ "$app_gone" -eq 1 ] && [ "$relaunched" -eq 0 ] && [ -e "$app" ]; then
    echo "update failed; starting the old version again"
    relaunched=1
    open -n "$app" || true
  fi
}
trap cleanup EXIT
trap 'exit 130' HUP INT TERM

i=0
while kill -0 "$pid" 2>/dev/null; do
  if [ "$i" -ge 120 ]; then
    echo "timed out waiting for pid $pid to exit"
    exit 4
  fi
  i=$((i + 1))
  sleep 0.5
done
app_gone=1

mnt=$(mktemp -d "${TMPDIR:-/tmp}/nekoterm-upd.XXXXXX") || exit 1
chmod 700 "$mnt"
parent=$(dirname "$app")
base=$(basename "$app")
new_app="${parent}/.${base}.new.${$}"
old_app="${parent}/.${base}.old.${$}"

if ! hdiutil attach -nobrowse -readonly -noverify -noautoopen -mountpoint "$mnt" "$dmg"; then
  echo "hdiutil attach failed"
  exit 1
fi

src_app="${mnt}/NekoTerm.app"
src_bin="${src_app}/Contents/MacOS/nekoterm"
if [ ! -d "$src_app" ] || [ -L "$src_app" ]; then
  echo "missing or symlinked NekoTerm.app in DMG"
  exit 1
fi
if [ ! -f "$src_bin" ] || [ -L "$src_bin" ] || [ ! -x "$src_bin" ]; then
  echo "missing or invalid NekoTerm executable in DMG"
  exit 1
fi

rm -rf "$new_app" || exit 1
if ! ditto "$src_app" "$new_app"; then
  echo "ditto staging failed"
  exit 1
fi

rm -rf "$old_app" || exit 1
if ! mv "$app" "$old_app"; then
  echo "failed to move existing app aside"
  exit 1
fi
moved_old=1
if ! mv "$new_app" "$app"; then
  echo "failed to move new app into place; rolling back"
  if mv "$old_app" "$app"; then
    moved_old=0
  fi
  exit 1
fi
moved_old=0

rm -rf "$old_app" || true
hdiutil detach "$mnt" -quiet || hdiutil detach -force "$mnt" >/dev/null 2>&1 || true
rmdir "$mnt" >/dev/null 2>&1 || true
mnt=""
rm -f "$dmg" || true
if [ "$relaunched" -eq 0 ]; then
  relaunched=1
  echo "relaunching $app"
  open -n "$app"
fi
"#;

/// Detached POSIX `/bin/sh` script for Linux `.tar.gz` updates.
///
/// Every runtime value is passed strictly via positional argv (`$1..$5`); this string is never
/// formatted or interpolated.
///
/// Positional parameters:
/// - `$1`: staged directory (`<install_dir>/.nekoterm-update-<pid>`)
/// - `$2`: writable install directory containing `nekoterm` and `install-manifest.txt`
/// - `$3`: PID of the running NekoTerm process to wait for (up to 60 s)
/// - `$4`: verified `.tar.gz` path
/// - `$5`: log file path
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const STATIC_LINUX_SCRIPT: &str = r#"set -u
staged=$1
install_dir=$2
pid=$3
tarball=$4
log=$5

log_dir=$(dirname "$log")
mkdir -p "$log_dir" 2>/dev/null || true
if touch "$log" 2>/dev/null; then
  exec >>"$log" 2>&1
fi
printf '\n=== NekoTerm Linux update started pid=%s ===\n' "$pid"

cur_bin="${install_dir}/nekoterm"
old_bin="${install_dir}/nekoterm.old.${pid}"
new_bin="${staged}/nekoterm"
cur_manifest="${install_dir}/install-manifest.txt"
old_manifest="${install_dir}/install-manifest.txt.old.${pid}"
new_manifest="${staged}/install-manifest.txt"
cur_readme="${install_dir}/README.txt"
old_readme="${install_dir}/README.txt.old.${pid}"
new_readme="${staged}/README.txt"
cur_assets="${install_dir}/assets"
old_assets="${install_dir}/.assets.old.${pid}"
new_assets="${staged}/assets"
cur_licenses="${install_dir}/licenses"
old_licenses="${install_dir}/.licenses.old.${pid}"
new_licenses="${staged}/licenses"

need_rollback=0
# Set once the old process is gone: from then on a failed update starts the old version again.
app_gone=0
relaunched=0

rollback() {
  echo "update failed; rolling back"
  if [ -e "$old_bin" ]; then
    mv -f "$old_bin" "$cur_bin" || true
  fi
  if [ -e "$old_manifest" ]; then
    mv -f "$old_manifest" "$cur_manifest" || true
  fi
  if [ -e "$old_readme" ]; then
    mv -f "$old_readme" "$cur_readme" || true
  fi
  if [ -e "$old_assets" ]; then
    rm -rf "$cur_assets" 2>/dev/null || true
    mv -f "$old_assets" "$cur_assets" || true
  fi
  if [ -e "$old_licenses" ]; then
    rm -rf "$cur_licenses" 2>/dev/null || true
    mv -f "$old_licenses" "$cur_licenses" || true
  fi
  need_rollback=0
}

cleanup() {
  if [ "$need_rollback" -eq 1 ]; then
    rollback
  fi
  if [ "$app_gone" -eq 1 ] && [ "$relaunched" -eq 0 ] && [ -x "$cur_bin" ]; then
    echo "update failed; starting the old version again"
    relaunched=1
    nohup "$cur_bin" </dev/null >/dev/null 2>&1 &
  fi
  rm -rf "$staged" >/dev/null 2>&1 || true
}
trap cleanup EXIT
trap 'exit 130' HUP INT TERM

i=0
while kill -0 "$pid" 2>/dev/null; do
  if [ "$i" -ge 120 ]; then
    echo "timed out waiting for pid $pid to exit"
    exit 4
  fi
  i=$((i + 1))
  sleep 0.5
done
app_gone=1

if [ ! -f "$new_bin" ] || [ ! -f "$new_manifest" ]; then
  echo "staged update is incomplete"
  exit 1
fi

rm -f "$old_bin" "$old_manifest" "$old_readme" || exit 1
rm -rf "$old_assets" || exit 1
rm -rf "$old_licenses" || exit 1

need_rollback=1
if [ -e "$cur_bin" ]; then
  mv "$cur_bin" "$old_bin" || { rollback; exit 1; }
fi
if [ -e "$cur_manifest" ]; then
  mv "$cur_manifest" "$old_manifest" || { rollback; exit 1; }
fi
if [ -f "$new_readme" ] && [ -e "$cur_readme" ]; then
  mv "$cur_readme" "$old_readme" || { rollback; exit 1; }
fi
if [ -d "$new_assets" ] && [ -e "$cur_assets" ]; then
  mv "$cur_assets" "$old_assets" || { rollback; exit 1; }
fi
if [ -d "$new_licenses" ] && [ -e "$cur_licenses" ]; then
  mv "$cur_licenses" "$old_licenses" || { rollback; exit 1; }
fi

mv "$new_bin" "$cur_bin" || { rollback; exit 1; }
mv "$new_manifest" "$cur_manifest" || { rollback; exit 1; }
if [ -f "$new_readme" ]; then
  mv "$new_readme" "$cur_readme" || { rollback; exit 1; }
fi
if [ -d "$new_assets" ]; then
  mv "$new_assets" "$cur_assets" || { rollback; exit 1; }
fi
if [ -d "$new_licenses" ]; then
  mv "$new_licenses" "$cur_licenses" || { rollback; exit 1; }
fi

need_rollback=0

rm -f "$old_bin" "$old_manifest" "$old_readme" || true
rm -rf "$old_assets" "$old_licenses" || true
rm -rf "$staged" || true
rm -f "$tarball" || true

if [ "$relaunched" -eq 0 ]; then
  relaunched=1
  echo "relaunching $cur_bin"
  nohup "$cur_bin" </dev/null >/dev/null 2>&1 &
fi
"#;

/// Clean POSIX absolute path check that works identically in Windows and Unix unit tests.
#[cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code))]
fn is_posix_clean_abs(p: &Path) -> bool {
    let bytes = p.as_os_str().as_encoded_bytes();
    if !bytes.starts_with(b"/") || bytes.starts_with(b"//") || bytes.contains(&0) {
        return false;
    }
    let mut comps = p.components();
    if !matches!(comps.next(), Some(Component::RootDir)) {
        return false;
    }
    let mut has_normal = false;
    for c in comps {
        match c {
            Component::Normal(_) => has_normal = true,
            _ => return false,
        }
    }
    has_normal
}

#[cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code))]
fn posix_normal_components(p: &Path) -> Option<Vec<&str>> {
    if !is_posix_clean_abs(p) {
        return None;
    }
    p.components()
        .skip(1)
        .map(|c| match c {
            Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect()
}

/// Pure rule for whether a macOS executable path is an in-app-updatable `NekoTerm.app` bundle.
///
/// Returns `Some(<path>/NekoTerm.app)` only when:
/// - `exe_path` is a clean POSIX absolute path ending with `NekoTerm.app/Contents/MacOS/nekoterm`
/// - it is NOT under `/Volumes/` (mounted DMG) and has NO `AppTranslocation` path component
/// - both the `.app` bundle and its parent directory are writable (`bundle_writable && parent_writable`).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn macos_app_bundle_for_exe(
    exe_path: &Path,
    bundle_writable: bool,
    parent_writable: bool,
) -> Option<PathBuf> {
    if !bundle_writable || !parent_writable {
        return None;
    }
    let parts = posix_normal_components(exe_path)?;
    if parts.len() < 4 {
        return None;
    }
    if parts.first() == Some(&"Volumes") || parts.contains(&"AppTranslocation") {
        return None;
    }
    let n = parts.len();
    if parts[n - 1] != "nekoterm"
        || parts[n - 2] != "MacOS"
        || parts[n - 3] != "Contents"
        || !parts[n - 4].eq_ignore_ascii_case("NekoTerm.app")
    {
        return None;
    }
    let macos_dir = exe_path.parent()?;
    let contents_dir = macos_dir.parent()?;
    let bundle_dir = contents_dir.parent()?;
    bundle_dir.parent()?;
    Some(bundle_dir.to_path_buf())
}

/// Build the `/bin/sh` argument vector for [`STATIC_MACOS_SCRIPT`] with all runtime paths passed
/// strictly as positional argv (`$1..$4`).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn macos_updater_args(
    dmg_path: &Path,
    app_bundle: &Path,
    pid: u32,
    log_path: &Path,
) -> Result<Vec<OsString>, String> {
    if pid == 0 {
        return Err("invalid process id".into());
    }
    for (label, path) in [
        ("dmg path", dmg_path),
        ("app bundle path", app_bundle),
        ("log path", log_path),
    ] {
        if !is_posix_clean_abs(path) {
            return Err(format!("{label} must be a clean absolute path"));
        }
    }
    Ok(vec![
        OsString::from("-c"),
        OsString::from(STATIC_MACOS_SCRIPT),
        OsString::from("nekoterm-updater"),
        dmg_path.as_os_str().to_os_string(),
        app_bundle.as_os_str().to_os_string(),
        OsString::from(pid.to_string()),
        log_path.as_os_str().to_os_string(),
    ])
}

/// Pure rule for whether a Linux executable path is an in-app-updatable user install.
///
/// Returns `Some(install_dir)` only when:
/// - `exe_path` is a clean POSIX absolute path whose file name is `nekoterm`
/// - `install-manifest.txt` is present in the same directory (`manifest_exists`)
/// - not running inside Flatpak (`!is_flatpak`)
/// - path does not start with `/usr/`, `/bin/`, `/sbin/`, `/nix/store/`, or `/snap/`
/// - the install directory and binary are writable by the current user (`dir_writable`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn linux_install_target(
    exe_path: &Path,
    manifest_exists: bool,
    dir_writable: bool,
    is_flatpak: bool,
) -> Option<PathBuf> {
    if !manifest_exists || !dir_writable || is_flatpak {
        return None;
    }
    let parts = posix_normal_components(exe_path)?;
    if parts.len() < 2 {
        return None;
    }
    if parts.last() != Some(&"nekoterm") {
        return None;
    }
    if matches!(parts.first(), Some(&"usr" | &"bin" | &"sbin" | &"snap")) {
        return None;
    }
    if parts.len() >= 2 && parts[0] == "nix" && parts[1] == "store" {
        return None;
    }
    exe_path.parent().map(Path::to_path_buf)
}

/// Build the `/bin/sh` argument vector for [`STATIC_LINUX_SCRIPT`] with all runtime paths passed
/// strictly as positional argv (`$1..$5`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn linux_updater_args(
    staged_dir: &Path,
    install_dir: &Path,
    pid: u32,
    tarball_path: &Path,
    log_path: &Path,
) -> Result<Vec<OsString>, String> {
    if pid == 0 {
        return Err("invalid process id".into());
    }
    for (label, path) in [
        ("staged directory", staged_dir),
        ("install directory", install_dir),
        ("tarball path", tarball_path),
        ("log path", log_path),
    ] {
        if !is_posix_clean_abs(path) {
            return Err(format!("{label} must be a clean absolute path"));
        }
    }
    Ok(vec![
        OsString::from("-c"),
        OsString::from(STATIC_LINUX_SCRIPT),
        OsString::from("nekoterm-updater"),
        staged_dir.as_os_str().to_os_string(),
        install_dir.as_os_str().to_os_string(),
        OsString::from(pid.to_string()),
        tarball_path.as_os_str().to_os_string(),
        log_path.as_os_str().to_os_string(),
    ])
}

// ------------------------------------------------------------------ bounded Linux .tar.gz reader

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod tar_extract {
    use super::*;

    const MAX_TAR_ENTRIES: usize = 512;
    const MAX_TAR_COMPONENTS: usize = 16;
    const MAX_PAX_BYTES: u64 = 16 * 1024;
    const MAX_GNU_LONGNAME_BYTES: u64 = 4096;

    pub(super) struct BoundedReader<R> {
        inner: R,
        read: u64,
        limit: u64,
    }

    impl<R: Read> BoundedReader<R> {
        pub(super) fn new(inner: R, limit: u64) -> Self {
            Self {
                inner,
                read: 0,
                limit,
            }
        }
    }

    impl<R: Read> Read for BoundedReader<R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let remaining = self.limit.saturating_sub(self.read);
            let max_read = usize::try_from(remaining)
                .unwrap_or(usize::MAX)
                .min(buf.len());
            if max_read == 0 && !buf.is_empty() {
                // Probe 1 byte to distinguish exact limit from overflow.
                let mut probe = [0u8; 1];
                let n = self.inner.read(&mut probe)?;
                if n > 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "update archive exceeds decompressed size limit",
                    ));
                }
                return Ok(0);
            }
            let n = self.inner.read(&mut buf[..max_read])?;
            self.read += n as u64;
            Ok(n)
        }
    }

    /// Removes `staged_dir` on drop unless disarmed.
    struct StagedCleanup<'a> {
        dir: &'a Path,
        active: bool,
    }

    impl Drop for StagedCleanup<'_> {
        fn drop(&mut self) {
            if self.active {
                let _ = remove_path_no_follow(self.dir);
            }
        }
    }

    fn remove_path_no_follow(path: &Path) -> io::Result<()> {
        match std::fs::symlink_metadata(path) {
            Ok(m) if m.file_type().is_dir() => std::fs::remove_dir_all(path),
            Ok(_) => std::fs::remove_file(path),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn invalid_data(msg: &str) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, msg)
    }

    fn read_exact_or_eof<R: Read>(r: &mut R, buf: &mut [u8]) -> io::Result<bool> {
        let mut got = 0;
        while got < buf.len() {
            match r.read(&mut buf[got..]) {
                Ok(0) => {
                    if got == 0 {
                        return Ok(false);
                    }
                    return Err(invalid_data("truncated tar header"));
                }
                Ok(n) => got += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(true)
    }

    pub(super) fn parse_octal(field: &[u8]) -> io::Result<u64> {
        let s = std::str::from_utf8(field)
            .map_err(|_| invalid_data("non-UTF-8 octal field in tar header"))?;
        let trimmed = s.trim_matches(|c: char| c == '\0' || c == ' ');
        if trimmed.is_empty() {
            return Ok(0);
        }
        if !trimmed.bytes().all(|b| matches!(b, b'0'..=b'7')) {
            return Err(invalid_data("invalid octal field in tar header"));
        }
        u64::from_str_radix(trimmed, 8)
            .map_err(|_| invalid_data("invalid octal field in tar header"))
    }

    pub(super) fn parse_tar_size(field: &[u8]) -> io::Result<u64> {
        if field.first() == Some(&0x80) {
            let mut val = 0u64;
            for &b in &field[1..] {
                val = val
                    .checked_mul(256)
                    .and_then(|v| v.checked_add(u64::from(b)))
                    .ok_or_else(|| invalid_data("tar entry size overflow"))?;
            }
            return Ok(val);
        }
        if field.first().is_some_and(|&b| b & 0x80 != 0) {
            return Err(invalid_data("unsupported tar entry size encoding"));
        }
        parse_octal(field)
    }

    fn verify_tar_checksum(hdr: &[u8; 512]) -> io::Result<()> {
        let expected = parse_octal(&hdr[148..156])?;
        let mut sum = 0u64;
        for (i, &b) in hdr.iter().enumerate() {
            let v = if (148..156).contains(&i) { b' ' } else { b };
            sum += u64::from(v);
        }
        if sum != expected {
            return Err(invalid_data("invalid tar header checksum"));
        }
        Ok(())
    }

    fn cstr_field(bytes: &[u8]) -> io::Result<&str> {
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        std::str::from_utf8(&bytes[..end]).map_err(|_| invalid_data("non-UTF-8 path in tar header"))
    }

    fn header_path(hdr: &[u8; 512]) -> io::Result<String> {
        let name = cstr_field(&hdr[0..100])?;
        if &hdr[257..263] == b"ustar\0" {
            let prefix = cstr_field(&hdr[345..500])?;
            if !prefix.is_empty() {
                return Ok(format!("{prefix}/{name}"));
            }
        }
        Ok(name.to_string())
    }

    fn read_padded_bytes<R: Read>(r: &mut R, size: u64, max: u64) -> io::Result<Vec<u8>> {
        if size > max {
            return Err(invalid_data("metadata entry in tar archive is too large"));
        }
        let len = usize::try_from(size).map_err(|_| invalid_data("tar metadata size overflow"))?;
        let mut buf = vec![0u8; len];
        r.read_exact(&mut buf)?;
        let pad = usize::try_from((512 - (size % 512)) % 512).unwrap_or(0);
        if pad > 0 {
            let mut discard = [0u8; 512];
            r.read_exact(&mut discard[..pad])?;
        }
        Ok(buf)
    }

    fn parse_pax_records(
        data: &[u8],
        allow_overrides: bool,
        pax_path: &mut Option<String>,
        pax_size: &mut Option<u64>,
    ) -> io::Result<()> {
        let mut off = 0usize;
        while off < data.len() {
            let rest = &data[off..];
            let Some(sp) = rest.iter().position(|&b| b == b' ') else {
                return Err(invalid_data("malformed PAX header record"));
            };
            let len_str = std::str::from_utf8(&rest[..sp])
                .map_err(|_| invalid_data("non-UTF-8 PAX record length"))?;
            let rec_len: usize = len_str
                .parse()
                .map_err(|_| invalid_data("invalid PAX record length"))?;
            // Checked: a huge length must not wrap past the bounds test (release has no overflow checks).
            let end = off.checked_add(rec_len).filter(|end| *end <= data.len());
            let Some(end) = end.filter(|_| rec_len >= sp + 3) else {
                return Err(invalid_data("invalid PAX record bounds"));
            };
            let rec = &data[off..end];
            if rec.last() != Some(&b'\n') {
                return Err(invalid_data("PAX record missing newline"));
            }
            let kv = &rec[sp + 1..rec.len() - 1];
            let Some(eq) = kv.iter().position(|&b| b == b'=') else {
                return Err(invalid_data("PAX record missing '='"));
            };
            let key =
                std::str::from_utf8(&kv[..eq]).map_err(|_| invalid_data("non-UTF-8 PAX key"))?;
            let val = std::str::from_utf8(&kv[eq + 1..])
                .map_err(|_| invalid_data("non-UTF-8 PAX value"))?;
            if val.contains('\0') {
                return Err(invalid_data("NUL byte in PAX value"));
            }
            match key {
                "linkpath" => {
                    return Err(invalid_data("links are not permitted in update archive"));
                }
                "path" => {
                    if !allow_overrides {
                        return Err(invalid_data("global PAX header may not set path"));
                    }
                    *pax_path = Some(val.to_string());
                }
                "size" => {
                    if !allow_overrides {
                        return Err(invalid_data("global PAX header may not set size"));
                    }
                    let sz = val
                        .parse::<u64>()
                        .map_err(|_| invalid_data("invalid PAX size"))?;
                    *pax_size = Some(sz);
                }
                _ => {}
            }
            off = end;
        }
        Ok(())
    }

    fn is_valid_linux_pkg_dir_name(name: &str) -> bool {
        !name.is_empty()
            && name.len() <= 128
            && name.starts_with("nekoterm-")
            && name.contains("-linux-")
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    }

    fn parse_tar_entry_path(raw: &str, is_dir: bool) -> io::Result<(String, Vec<String>)> {
        if raw.contains('\0') || raw.contains('\\') || raw.chars().any(char::is_control) {
            return Err(invalid_data("unsafe characters in tar entry path"));
        }
        if raw.starts_with('/') {
            return Err(invalid_data("absolute path in tar archive is forbidden"));
        }
        if !is_dir && raw.ends_with('/') {
            return Err(invalid_data("regular tar entry path ends with '/'"));
        }
        let stripped = raw.strip_prefix("./").unwrap_or(raw).trim_end_matches('/');
        if stripped.is_empty() {
            return Err(invalid_data("empty path in tar archive"));
        }
        let parts: Vec<&str> = stripped.split('/').collect();
        if parts.len() > MAX_TAR_COMPONENTS {
            return Err(invalid_data("tar entry path is nested too deeply"));
        }
        for comp in &parts {
            if comp.is_empty() || *comp == "." || *comp == ".." {
                return Err(invalid_data(
                    "path traversal or empty component in tar archive",
                ));
            }
        }
        let top = parts[0];
        if !is_valid_linux_pkg_dir_name(top) {
            return Err(invalid_data(
                "unexpected top-level directory name in Linux update archive",
            ));
        }
        let rest: Vec<String> = parts[1..].iter().map(|s| (*s).to_string()).collect();
        if !is_dir && rest.is_empty() {
            return Err(invalid_data("top-level entry must be a directory"));
        }
        Ok((top.to_string(), rest))
    }

    fn create_dir_mode(path: &Path, _mode: u32) -> io::Result<()> {
        let builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt;
            let mut b = builder;
            b.mode(_mode);
            b
        };
        builder.create(path)
    }

    fn ensure_real_dirs(root: &Path, dirs: &[String]) -> io::Result<PathBuf> {
        let mut cur = root.to_path_buf();
        for seg in dirs {
            cur.push(seg);
            match std::fs::symlink_metadata(&cur) {
                Ok(m) if m.file_type().is_dir() => {}
                Ok(_) => {
                    return Err(invalid_data(
                        "existing non-directory conflicts with tar directory path",
                    ));
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    create_dir_mode(&cur, 0o755)?;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(cur)
    }

    pub(super) fn copy_exact_streaming<R: Read, W: Write>(
        stream: &mut R,
        out: &mut W,
        mut remaining: u64,
        copy_buf: &mut [u8],
    ) -> io::Result<()> {
        while remaining > 0 {
            let want = usize::try_from(remaining)
                .unwrap_or(usize::MAX)
                .min(copy_buf.len());
            let n = match stream.read(&mut copy_buf[..want]) {
                Ok(0) => return Err(invalid_data("truncated file data in update archive")),
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            out.write_all(&copy_buf[..n])?;
            remaining -= n as u64;
        }
        Ok(())
    }

    /// Extract and validate a verified Linux update `.tar.gz` into `staged_dir` (e.g.
    /// `<install_dir>/.nekoterm-update-<pid>`).
    ///
    /// Enforces:
    /// - `tarball_path` is a regular file (not symlink) within `MAX_DOWNLOAD_BYTES`.
    /// - Bounded decompression (`MAX_DOWNLOAD_BYTES`), no symlinks/hardlinks/devices/FIFOs, no
    ///   absolute or `..` traversal paths, single `nekoterm-<version>-linux-<arch>/` root directory.
    /// - Sets `0755` on `nekoterm` and `0644` on all other regular files.
    /// - Verifies `nekoterm` starts with ELF magic `\x7fELF` and `install-manifest.txt` starts with
    ///   `NekoTerm-linux-install-manifest 1`.
    pub(crate) fn extract_linux_update_tarball(
        tarball_path: &Path,
        staged_dir: &Path,
    ) -> io::Result<()> {
        let tmeta = std::fs::symlink_metadata(tarball_path)?;
        if !tmeta.file_type().is_file() {
            return Err(invalid_data("update archive is not a regular file"));
        }
        if tmeta.len() == 0 || tmeta.len() > MAX_DOWNLOAD_BYTES {
            return Err(invalid_data("update archive size is out of bounds"));
        }

        remove_path_no_follow(staged_dir)?;
        create_dir_mode(staged_dir, 0o700)?;
        let mut guard = StagedCleanup {
            dir: staged_dir,
            active: true,
        };

        let file = File::open(tarball_path)?;
        let gz = GzDecoder::new(BufReader::new(file));
        let mut stream = BoundedReader::new(gz, MAX_DOWNLOAD_BYTES);

        let mut expected_top_dir: Option<String> = None;
        let mut seen_files: HashSet<String> = HashSet::new();
        let mut entries = 0usize;
        let mut total_extracted = 0u64;
        let mut pax_path: Option<String> = None;
        let mut pax_size: Option<u64> = None;
        let mut gnu_longname: Option<String> = None;
        let mut copy_buf = vec![0u8; 64 * 1024];

        let mut hdr = [0u8; 512];
        loop {
            if !read_exact_or_eof(&mut stream, &mut hdr)? {
                break;
            }
            if hdr.iter().all(|&b| b == 0) {
                if pax_path.is_some() || pax_size.is_some() || gnu_longname.is_some() {
                    return Err(invalid_data(
                        "dangling extended header before end of archive",
                    ));
                }
                // Drain any remaining zero padding blocks; reject non-zero trailing garbage.
                while read_exact_or_eof(&mut stream, &mut hdr)? {
                    if !hdr.iter().all(|&b| b == 0) {
                        return Err(invalid_data(
                            "unexpected non-zero block after end of archive",
                        ));
                    }
                }
                break;
            }
            verify_tar_checksum(&hdr)?;
            let raw_size = parse_tar_size(&hdr[124..136])?;
            let typeflag = hdr[156];

            match typeflag {
                b'x' => {
                    let data = read_padded_bytes(&mut stream, raw_size, MAX_PAX_BYTES)?;
                    parse_pax_records(&data, true, &mut pax_path, &mut pax_size)?;
                    continue;
                }
                b'g' => {
                    let data = read_padded_bytes(&mut stream, raw_size, MAX_PAX_BYTES)?;
                    let mut unused_p = None;
                    let mut unused_s = None;
                    parse_pax_records(&data, false, &mut unused_p, &mut unused_s)?;
                    continue;
                }
                b'L' => {
                    let data = read_padded_bytes(&mut stream, raw_size, MAX_GNU_LONGNAME_BYTES)?;
                    let trimmed = match data.iter().position(|&b| b == 0) {
                        Some(pos) => &data[..pos],
                        None => &data[..],
                    };
                    let s = std::str::from_utf8(trimmed)
                        .map_err(|_| invalid_data("non-UTF-8 GNU longname in tar archive"))?;
                    gnu_longname = Some(s.to_string());
                    continue;
                }
                b'0' | b'\0' | b'5' => {}
                _ => {
                    return Err(invalid_data(
                        "unsupported or unsafe entry type in update archive",
                    ));
                }
            }

            entries += 1;
            if entries > MAX_TAR_ENTRIES {
                return Err(invalid_data("too many entries in update archive"));
            }

            let is_dir = typeflag == b'5';
            let raw_path = match (pax_path.take(), gnu_longname.take()) {
                (Some(p), _) => p,
                (None, Some(p)) => p,
                (None, None) => header_path(&hdr)?,
            };
            let entry_size = pax_size.take().unwrap_or(raw_size);
            if is_dir && entry_size != 0 {
                return Err(invalid_data(
                    "directory entry in tar archive has non-zero size",
                ));
            }
            total_extracted = total_extracted
                .checked_add(entry_size)
                .ok_or_else(|| invalid_data("tar archive extracted size overflow"))?;
            if total_extracted > MAX_DOWNLOAD_BYTES {
                return Err(invalid_data("update archive extracted bytes exceed limit"));
            }

            let (top_dir, rel_parts) = parse_tar_entry_path(&raw_path, is_dir)?;
            match &expected_top_dir {
                Some(existing) if *existing != top_dir => {
                    return Err(invalid_data(
                        "update archive contains multiple top-level directories",
                    ));
                }
                None => expected_top_dir = Some(top_dir),
                Some(_) => {}
            }

            if is_dir {
                if !rel_parts.is_empty() {
                    let _ = ensure_real_dirs(staged_dir, &rel_parts)?;
                }
                continue;
            }

            let rel_key = rel_parts.join("/");
            if !seen_files.insert(rel_key.clone()) {
                return Err(invalid_data("duplicate file entry in update archive"));
            }

            let parent_dir = ensure_real_dirs(staged_dir, &rel_parts[..rel_parts.len() - 1])?;
            let dest = parent_dir.join(&rel_parts[rel_parts.len() - 1]);
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                let mode = if rel_key == "nekoterm" { 0o755 } else { 0o644 };
                opts.mode(mode).custom_flags(libc::O_NOFOLLOW);
            }
            let mut out = opts.open(&dest)?;
            copy_exact_streaming(&mut stream, &mut out, entry_size, &mut copy_buf)?;
            out.flush()?;
            drop(out);

            let pad = usize::try_from((512 - (entry_size % 512)) % 512).unwrap_or(0);
            if pad > 0 {
                let mut discard = [0u8; 512];
                stream
                    .read_exact(&mut discard[..pad])
                    .map_err(|_| invalid_data("truncated tar block padding"))?;
            }
        }

        if pax_path.is_some() || pax_size.is_some() || gnu_longname.is_some() {
            return Err(invalid_data("dangling extended header at end of archive"));
        }

        // Verify required payload files: ELF `nekoterm` binary + `install-manifest.txt`.
        let bin_path = staged_dir.join("nekoterm");
        let bin_meta = std::fs::symlink_metadata(&bin_path)
            .map_err(|_| invalid_data("update archive is missing nekoterm binary"))?;
        if !bin_meta.file_type().is_file() || bin_meta.len() < 4 {
            return Err(invalid_data("extracted nekoterm is not a valid executable"));
        }
        let mut magic = [0u8; 4];
        File::open(&bin_path)?.read_exact(&mut magic)?;
        if magic != *b"\x7fELF" {
            return Err(invalid_data(
                "extracted nekoterm binary is not a valid ELF executable",
            ));
        }

        let manifest_path = staged_dir.join("install-manifest.txt");
        let man_meta = std::fs::symlink_metadata(&manifest_path)
            .map_err(|_| invalid_data("update archive is missing install-manifest.txt"))?;
        if !man_meta.file_type().is_file() || man_meta.len() > 256 * 1024 {
            return Err(invalid_data(
                "invalid install-manifest.txt in update archive",
            ));
        }
        let manifest_text = std::fs::read_to_string(&manifest_path)
            .map_err(|_| invalid_data("install-manifest.txt is not valid UTF-8"))?;
        let first_line = manifest_text
            .lines()
            .next()
            .map(|l| l.trim_end_matches('\r'))
            .unwrap_or("");
        if first_line != LINUX_MANIFEST_HEADER {
            return Err(invalid_data(
                "install-manifest.txt in update archive has an unexpected header",
            ));
        }

        guard.active = false;
        Ok(())
    }

    #[cfg(test)]
    mod pax_tests {
        use super::*;

        fn parse(data: &[u8]) -> io::Result<()> {
            parse_pax_records(data, true, &mut None, &mut None)
        }

        #[test]
        fn a_record_length_that_would_wrap_is_refused_not_sliced() {
            // A good first record, then one whose length is usize::MAX: `off + rec_len` wraps below
            // `off` when added unchecked and the slice that follows panics (an abort in release).
            let mut data = b"22 mtime=1700000000.0\n".to_vec();
            data.extend_from_slice(format!("{} path=x\n", usize::MAX).as_bytes());
            let e = parse(&data).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData);
            assert!(e.to_string().contains("bounds"), "{e}");
        }

        #[test]
        fn ordinary_records_still_parse() {
            let mut p = None;
            parse_pax_records(b"12 path=abc\n", true, &mut p, &mut None).unwrap();
            assert_eq!(p.as_deref(), Some("abc"));
            assert!(parse(b"5 path=abc\n").is_err());
        }
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code, unused_imports))]
pub(crate) use tar_extract::extract_linux_update_tarball;

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;

    // ---- macOS bundle tests

    #[test]
    fn macos_accepts_writable_app_bundle_in_user_or_system_applications() {
        for exe in [
            "/Users/someone/Applications/NekoTerm.app/Contents/MacOS/nekoterm",
            "/Applications/NekoTerm.app/Contents/MacOS/nekoterm",
            "/Applications/nekoterm.app/Contents/MacOS/nekoterm",
        ] {
            let expected = Path::new(exe)
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .to_path_buf();
            assert_eq!(
                macos_app_bundle_for_exe(Path::new(exe), true, true),
                Some(expected),
                "{exe}"
            );
        }
    }

    #[test]
    fn macos_rejects_readonly_dmg_translocated_and_dev_binaries() {
        let ok_exe = Path::new("/Applications/NekoTerm.app/Contents/MacOS/nekoterm");
        assert_eq!(macos_app_bundle_for_exe(ok_exe, false, true), None);
        assert_eq!(macos_app_bundle_for_exe(ok_exe, true, false), None);
        assert_eq!(macos_app_bundle_for_exe(ok_exe, false, false), None);

        for bad in [
            "/Volumes/NekoTerm 0.1.0/NekoTerm.app/Contents/MacOS/nekoterm",
            "/AppTranslocation/1234-5678/d/NekoTerm.app/Contents/MacOS/nekoterm",
            "/private/var/folders/aa/bb/T/AppTranslocation/1234/d/NekoTerm.app/Contents/MacOS/nekoterm",
            "/Users/someone/src/nekoterm/target/release/nekoterm",
            "/Users/someone/Applications/OtherApp.app/Contents/MacOS/nekoterm",
            "/Users/someone/Applications/NekoTerm.app/Contents/MacOS/other",
            "/Users/someone/Applications/NekoTerm.app/Contents/Resources/nekoterm",
            "relative/NekoTerm.app/Contents/MacOS/nekoterm",
            "/Applications/NekoTerm.app/Contents/MacOS/../MacOS/nekoterm",
        ] {
            assert_eq!(
                macos_app_bundle_for_exe(Path::new(bad), true, true),
                None,
                "{bad}"
            );
        }
    }

    #[test]
    fn macos_updater_args_use_static_script_and_positional_argv() {
        let dmg = Path::new(
            "/Users/a b/Library/Application Support/nekoterm/updates/NekoTerm-0.2.0-macos-arm64.dmg",
        );
        let app = Path::new("/Users/a b/Applications/NekoTerm.app");
        let log = Path::new("/Users/a b/Library/Logs/NekoTerm-Update.log");
        let args = macos_updater_args(dmg, app, 4321, log).unwrap();
        assert_eq!(args.len(), 7);
        assert_eq!(args[0], "-c");
        assert_eq!(args[1], STATIC_MACOS_SCRIPT);
        assert_eq!(args[2], "nekoterm-updater");
        assert_eq!(args[3], dmg.as_os_str());
        assert_eq!(args[4], app.as_os_str());
        assert_eq!(args[5], "4321");
        assert_eq!(args[6], log.as_os_str());
        // The static script never embeds any runtime path.
        assert!(!STATIC_MACOS_SCRIPT.contains("a b"));
        assert!(!STATIC_MACOS_SCRIPT.contains("4321"));

        assert!(macos_updater_args(Path::new("rel.dmg"), app, 1, log).is_err());
        assert!(macos_updater_args(dmg, app, 0, log).is_err());
        assert!(macos_updater_args(dmg, Path::new("/app/../x"), 1, log).is_err());
    }

    // ---- Linux install target & script args tests

    #[test]
    fn linux_accepts_user_writable_install_with_manifest() {
        for exe in [
            "/home/user/.local/opt/nekoterm/nekoterm",
            "/home/user/Applications/nekoterm/nekoterm",
            "/opt/nekoterm/nekoterm",
        ] {
            let expected = Path::new(exe).parent().unwrap().to_path_buf();
            assert_eq!(
                linux_install_target(Path::new(exe), true, true, false),
                Some(expected),
                "{exe}"
            );
        }
    }

    #[test]
    fn linux_rejects_system_flatpak_missing_manifest_readonly_and_dev_paths() {
        let user_exe = Path::new("/home/user/.local/opt/nekoterm/nekoterm");
        assert_eq!(linux_install_target(user_exe, false, true, false), None);
        assert_eq!(linux_install_target(user_exe, true, false, false), None);
        assert_eq!(linux_install_target(user_exe, true, true, true), None);

        for bad in [
            "/usr/bin/nekoterm",
            "/usr/local/bin/nekoterm",
            "/bin/nekoterm",
            "/sbin/nekoterm",
            "/nix/store/abc-nekoterm/bin/nekoterm",
            "/snap/nekoterm/current/nekoterm",
            "/home/user/src/target/release/nekoterm-other",
            "relative/nekoterm",
            "/home/user/../opt/nekoterm",
        ] {
            assert_eq!(
                linux_install_target(Path::new(bad), true, true, false),
                None,
                "{bad}"
            );
        }
        // Without manifest (typical dev build in target/release): rejected.
        assert_eq!(
            linux_install_target(
                Path::new("/home/user/src/target/release/nekoterm"),
                false,
                true,
                false
            ),
            None
        );
    }

    #[test]
    fn linux_updater_args_use_static_script_and_positional_argv() {
        let staged = Path::new("/home/a b/.local/opt/nekoterm/.nekoterm-update-99");
        let install = Path::new("/home/a b/.local/opt/nekoterm");
        let tarball =
            Path::new("/home/a b/.local/share/nekoterm/updates/NekoTerm-0.2.0-linux-x64.tar.gz");
        let log = Path::new("/home/a b/.local/state/nekoterm/update.log");
        let args = linux_updater_args(staged, install, 99, tarball, log).unwrap();
        assert_eq!(args.len(), 8);
        assert_eq!(args[0], "-c");
        assert_eq!(args[1], STATIC_LINUX_SCRIPT);
        assert_eq!(args[2], "nekoterm-updater");
        assert_eq!(args[3], staged.as_os_str());
        assert_eq!(args[4], install.as_os_str());
        assert_eq!(args[5], "99");
        assert_eq!(args[6], tarball.as_os_str());
        assert_eq!(args[7], log.as_os_str());
        assert!(!STATIC_LINUX_SCRIPT.contains("a b"));

        assert!(linux_updater_args(Path::new("rel"), install, 99, tarball, log).is_err());
        assert!(linux_updater_args(staged, install, 0, tarball, log).is_err());
    }

    // ---- Linux tar.gz extraction & validation tests

    fn tar_header(name: &str, typeflag: u8, size: u64, mode: u32) -> [u8; 512] {
        let mut hdr = [0u8; 512];
        let nb = name.as_bytes();
        assert!(nb.len() <= 100);
        hdr[..nb.len()].copy_from_slice(nb);
        let mode_s = format!("{mode:07o}\0");
        hdr[100..108].copy_from_slice(mode_s.as_bytes());
        hdr[108..116].copy_from_slice(b"0000000\0");
        hdr[116..124].copy_from_slice(b"0000000\0");
        let size_s = format!("{size:011o}\0");
        hdr[124..136].copy_from_slice(size_s.as_bytes());
        hdr[136..148].copy_from_slice(b"00000000000\0");
        hdr[148..156].fill(b' ');
        hdr[156] = typeflag;
        hdr[257..263].copy_from_slice(b"ustar\0");
        hdr[263..265].copy_from_slice(b"00");
        let sum: u64 = hdr.iter().map(|&b| u64::from(b)).sum();
        let chk_s = format!("{sum:06o}\0 ");
        hdr[148..156].copy_from_slice(chk_s.as_bytes());
        hdr
    }

    fn append_tar_entry(out: &mut Vec<u8>, name: &str, typeflag: u8, data: &[u8], mode: u32) {
        out.extend_from_slice(&tar_header(name, typeflag, data.len() as u64, mode));
        out.extend_from_slice(data);
        let pad = (512 - (data.len() % 512)) % 512;
        out.resize(out.len() + pad, 0);
    }

    fn write_tar_gz(path: &Path, tar_bytes: &[u8]) {
        let f = File::create(path).unwrap();
        let mut gz = GzEncoder::new(f, Compression::default());
        gz.write_all(tar_bytes).unwrap();
        gz.finish().unwrap();
    }

    fn build_tar(entries: &[(&str, u8, &[u8], u32)]) -> Vec<u8> {
        let mut raw = Vec::new();
        for &(name, tf, data, mode) in entries {
            append_tar_entry(&mut raw, name, tf, data, mode);
        }
        raw.resize(raw.len() + 1024, 0);
        raw
    }

    #[test]
    fn extract_linux_tarball_round_trip_valid_archive() {
        let tmp = tempfile::tempdir().unwrap();
        let tgz = tmp.path().join("NekoTerm-0.2.0-linux-x64.tar.gz");
        let staged = tmp.path().join(".nekoterm-update-123");

        let elf_bytes = b"\x7fELF\x02\x01\x01\x00fake-linux-binary";
        let manifest = b"NekoTerm-linux-install-manifest 1\nversion=0.2.0\narch=x64\n";
        let raw = build_tar(&[
            ("nekoterm-0.2.0-linux-x64/", b'5', b"", 0o755),
            ("nekoterm-0.2.0-linux-x64/nekoterm", b'0', elf_bytes, 0o755),
            (
                "nekoterm-0.2.0-linux-x64/install-manifest.txt",
                b'0',
                manifest,
                0o644,
            ),
            (
                "nekoterm-0.2.0-linux-x64/README.txt",
                b'0',
                b"readme\n",
                0o644,
            ),
            ("nekoterm-0.2.0-linux-x64/assets/", b'5', b"", 0o755),
            (
                "nekoterm-0.2.0-linux-x64/assets/nekoterm-url-handler.desktop",
                b'0',
                b"[Desktop Entry]\n",
                0o644,
            ),
            ("nekoterm-0.2.0-linux-x64/licenses/", b'5', b"", 0o755),
            (
                "nekoterm-0.2.0-linux-x64/licenses/NekoTerm-LICENSE.txt",
                b'0',
                b"license\n",
                0o644,
            ),
        ]);
        write_tar_gz(&tgz, &raw);

        extract_linux_update_tarball(&tgz, &staged).unwrap();
        assert_eq!(std::fs::read(staged.join("nekoterm")).unwrap(), elf_bytes);
        assert_eq!(
            std::fs::read(staged.join("install-manifest.txt")).unwrap(),
            manifest
        );
        assert!(staged.join("assets/nekoterm-url-handler.desktop").is_file());
        assert!(staged.join("licenses/NekoTerm-LICENSE.txt").is_file());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let bm = std::fs::metadata(staged.join("nekoterm"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            let mm = std::fs::metadata(staged.join("install-manifest.txt"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            // Created as 0755 and 0644, so under the developer's umask (not changed here).
            let um = crate::platform::umask();
            assert_eq!(bm, 0o755 & !um);
            assert_eq!(mm, 0o644 & !um);
        }
    }

    #[test]
    fn extract_linux_tarball_rejects_traversal_symlinks_hardlinks_and_bad_payloads() {
        let tmp = tempfile::tempdir().unwrap();
        let elf = b"\x7fELF\x02\x01\x01\x00";
        let manifest = b"NekoTerm-linux-install-manifest 1\n";

        type TarEntry<'a> = (&'a str, u8, &'a [u8], u32);
        let cases: &[(&str, &[TarEntry<'_>])] = &[
            (
                "path traversal ..",
                &[
                    ("nekoterm-0.2.0-linux-x64/nekoterm", b'0', elf, 0o755),
                    (
                        "nekoterm-0.2.0-linux-x64/install-manifest.txt",
                        b'0',
                        manifest,
                        0o644,
                    ),
                    ("nekoterm-0.2.0-linux-x64/../evil", b'0', b"x", 0o644),
                ],
            ),
            (
                "absolute path",
                &[
                    ("/etc/passwd", b'0', b"x", 0o644),
                    ("nekoterm-0.2.0-linux-x64/nekoterm", b'0', elf, 0o755),
                    (
                        "nekoterm-0.2.0-linux-x64/install-manifest.txt",
                        b'0',
                        manifest,
                        0o644,
                    ),
                ],
            ),
            (
                "symlink",
                &[
                    ("nekoterm-0.2.0-linux-x64/nekoterm", b'0', elf, 0o755),
                    (
                        "nekoterm-0.2.0-linux-x64/install-manifest.txt",
                        b'0',
                        manifest,
                        0o644,
                    ),
                    ("nekoterm-0.2.0-linux-x64/link", b'2', b"", 0o777),
                ],
            ),
            (
                "hardlink",
                &[
                    ("nekoterm-0.2.0-linux-x64/nekoterm", b'0', elf, 0o755),
                    (
                        "nekoterm-0.2.0-linux-x64/install-manifest.txt",
                        b'0',
                        manifest,
                        0o644,
                    ),
                    ("nekoterm-0.2.0-linux-x64/hlink", b'1', b"", 0o644),
                ],
            ),
            (
                "fifo",
                &[
                    ("nekoterm-0.2.0-linux-x64/nekoterm", b'0', elf, 0o755),
                    (
                        "nekoterm-0.2.0-linux-x64/install-manifest.txt",
                        b'0',
                        manifest,
                        0o644,
                    ),
                    ("nekoterm-0.2.0-linux-x64/pipe", b'6', b"", 0o644),
                ],
            ),
            (
                "non-ELF binary",
                &[
                    (
                        "nekoterm-0.2.0-linux-x64/nekoterm",
                        b'0',
                        b"#!/bin/sh\necho hi\n",
                        0o755,
                    ),
                    (
                        "nekoterm-0.2.0-linux-x64/install-manifest.txt",
                        b'0',
                        manifest,
                        0o644,
                    ),
                ],
            ),
            (
                "bad manifest header",
                &[
                    ("nekoterm-0.2.0-linux-x64/nekoterm", b'0', elf, 0o755),
                    (
                        "nekoterm-0.2.0-linux-x64/install-manifest.txt",
                        b'0',
                        b"wrong\n",
                        0o644,
                    ),
                ],
            ),
            (
                "missing manifest",
                &[("nekoterm-0.2.0-linux-x64/nekoterm", b'0', elf, 0o755)],
            ),
            (
                "two top-level dirs",
                &[
                    ("nekoterm-0.2.0-linux-x64/nekoterm", b'0', elf, 0o755),
                    (
                        "nekoterm-0.2.0-linux-x64/install-manifest.txt",
                        b'0',
                        manifest,
                        0o644,
                    ),
                    ("nekoterm-0.2.0-linux-arm64/extra", b'0', b"x", 0o644),
                ],
            ),
            (
                "duplicate file",
                &[
                    ("nekoterm-0.2.0-linux-x64/nekoterm", b'0', elf, 0o755),
                    ("nekoterm-0.2.0-linux-x64/nekoterm", b'0', elf, 0o755),
                    (
                        "nekoterm-0.2.0-linux-x64/install-manifest.txt",
                        b'0',
                        manifest,
                        0o644,
                    ),
                ],
            ),
        ];

        for (label, entries) in cases {
            let tgz = tmp.path().join("bad.tar.gz");
            let staged = tmp.path().join("staged");
            write_tar_gz(&tgz, &build_tar(entries));
            let err = extract_linux_update_tarball(&tgz, &staged).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{label}: {err}");
            assert!(!staged.exists(), "{label} left staged dir behind");
        }
    }

    #[test]
    fn extract_linux_tarball_rejects_bad_checksum_and_oversized_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let tgz = tmp.path().join("corrupt.tar.gz");
        let staged = tmp.path().join("staged");

        let mut raw = build_tar(&[(
            "nekoterm-0.2.0-linux-x64/nekoterm",
            b'0',
            b"\x7fELF\x02\x01",
            0o755,
        )]);
        raw[10] ^= 0xff; // breaks checksum
        write_tar_gz(&tgz, &raw);
        assert!(extract_linux_update_tarball(&tgz, &staged).is_err());
        assert!(!staged.exists());

        // Entry declaring size > MAX_DOWNLOAD_BYTES
        let oversized_hdr = tar_header(
            "nekoterm-0.2.0-linux-x64/nekoterm",
            b'0',
            MAX_DOWNLOAD_BYTES + 1,
            0o755,
        );
        let mut raw_over = Vec::new();
        raw_over.extend_from_slice(&oversized_hdr);
        raw_over.resize(raw_over.len() + 1024, 0);
        write_tar_gz(&tgz, &raw_over);
        assert!(extract_linux_update_tarball(&tgz, &staged).is_err());
        assert!(!staged.exists());
    }

    #[test]
    fn extract_linux_tarball_handles_pax_and_gnu_longname_and_rejects_pax_linkpath() {
        let tmp = tempfile::tempdir().unwrap();
        let tgz = tmp.path().join("pax.tar.gz");
        let staged = tmp.path().join("staged");

        let elf = b"\x7fELF\x02\x01\x01\x00pax";
        let manifest = b"NekoTerm-linux-install-manifest 1\n";
        let pax_rec = b"22 mtime=1700000000.0\n";
        let mut raw = Vec::new();
        append_tar_entry(&mut raw, "PaxHeaders.0/nekoterm", b'x', pax_rec, 0o644);
        append_tar_entry(
            &mut raw,
            "nekoterm-0.2.0-linux-x64/nekoterm",
            b'0',
            elf,
            0o755,
        );
        append_tar_entry(
            &mut raw,
            "nekoterm-0.2.0-linux-x64/install-manifest.txt",
            b'0',
            manifest,
            0o644,
        );
        let long_name = b"nekoterm-0.2.0-linux-x64/assets/shell-integration/extra.txt\0";
        append_tar_entry(&mut raw, "././@LongLink", b'L', long_name, 0o644);
        append_tar_entry(&mut raw, "placeholder", b'0', b"ok\n", 0o644);
        raw.resize(raw.len() + 1024, 0);
        write_tar_gz(&tgz, &raw);

        extract_linux_update_tarball(&tgz, &staged).unwrap();
        assert_eq!(std::fs::read(staged.join("nekoterm")).unwrap(), elf);
        assert_eq!(
            std::fs::read(staged.join("assets/shell-integration/extra.txt")).unwrap(),
            b"ok\n"
        );

        // PAX linkpath must be refused.
        let mut bad_pax = Vec::new();
        let link_rec = b"22 linkpath=/etc/pass\n";
        append_tar_entry(&mut bad_pax, "PaxHeaders.0/x", b'x', link_rec, 0o644);
        append_tar_entry(
            &mut bad_pax,
            "nekoterm-0.2.0-linux-x64/nekoterm",
            b'0',
            elf,
            0o755,
        );
        bad_pax.resize(bad_pax.len() + 1024, 0);
        write_tar_gz(&tgz, &bad_pax);
        assert!(extract_linux_update_tarball(&tgz, &staged).is_err());
        assert!(!staged.exists());

        // GNU longname traversal must be refused.
        let mut bad_long = Vec::new();
        append_tar_entry(
            &mut bad_long,
            "././@LongLink",
            b'L',
            b"nekoterm-0.2.0-linux-x64/../../evil\0",
            0o644,
        );
        append_tar_entry(&mut bad_long, "placeholder", b'0', b"x", 0o644);
        bad_long.resize(bad_long.len() + 1024, 0);
        write_tar_gz(&tgz, &bad_long);
        assert!(extract_linux_update_tarball(&tgz, &staged).is_err());
        assert!(!staged.exists());
    }

    #[test]
    fn bounded_reader_enforces_exact_byte_cap() {
        let data = b"12345";
        let mut ok = tar_extract::BoundedReader::new(&data[..], 5);
        let mut out = Vec::new();
        assert_eq!(ok.read_to_end(&mut out).unwrap(), 5);

        let mut over = tar_extract::BoundedReader::new(&data[..], 4);
        let mut out2 = Vec::new();
        let err = over.read_to_end(&mut out2).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn parse_tar_size_rejects_gnu_base256_overflow_and_parse_octal_rejects_plus() {
        // 12-byte GNU base-256 value >= 2^64 (2^80) must return InvalidData instead of shifting off bits.
        let overflow = [0x80, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let err = tar_extract::parse_tar_size(&overflow).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let exact_u64_max = [
            0x80, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        ];
        assert_eq!(
            tar_extract::parse_tar_size(&exact_u64_max).unwrap(),
            u64::MAX
        );

        let just_over = [0x80, 0, 0, 0x01, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(
            tar_extract::parse_tar_size(&just_over).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        // Leading '+' or '-' or non-octal digits must be rejected strictly.
        for bad in [&b"+12\0"[..], b"-12\0", b"089\0", b"0x10\0"] {
            assert_eq!(
                tar_extract::parse_octal(bad).unwrap_err().kind(),
                io::ErrorKind::InvalidData,
                "{bad:?}"
            );
        }
        assert_eq!(tar_extract::parse_octal(b"0000755\0").unwrap(), 0o755);
    }

    #[test]
    fn copy_exact_streaming_retries_on_eintr() {
        struct FlakyReader<'a> {
            data: &'a [u8],
            pos: usize,
            interrupts: usize,
        }
        impl Read for FlakyReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.interrupts > 0 {
                    self.interrupts -= 1;
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "EINTR"));
                }
                let avail = &self.data[self.pos..];
                let n = avail.len().min(buf.len()).min(3);
                buf[..n].copy_from_slice(&avail[..n]);
                self.pos += n;
                Ok(n)
            }
        }
        let mut r = FlakyReader {
            data: b"hello-eintr-world",
            pos: 0,
            interrupts: 3,
        };
        let mut out = Vec::new();
        let mut scratch = [0u8; 64];
        tar_extract::copy_exact_streaming(&mut r, &mut out, 17, &mut scratch).unwrap();
        assert_eq!(out, b"hello-eintr-world");
    }

    #[test]
    fn static_updater_scripts_register_traps_early_and_cover_full_rollback() {
        // Linux script: trap must precede the wait loop so timeout (exit 4) cleans up $staged.
        let trap_pos = STATIC_LINUX_SCRIPT.find("trap cleanup EXIT\n").unwrap();
        let wait_pos = STATIC_LINUX_SCRIPT.find("while kill -0 \"$pid\"").unwrap();
        assert!(trap_pos < wait_pos);

        // Linux rollback covers binary, manifest, README, assets, licenses, and runs inside cleanup on signal.
        for needle in [
            "need_rollback=1",
            "need_rollback=0",
            "if [ \"$need_rollback\" -eq 1 ]; then",
            "mv -f \"$old_bin\" \"$cur_bin\"",
            "mv -f \"$old_manifest\" \"$cur_manifest\"",
            "mv -f \"$old_readme\" \"$cur_readme\"",
            "mv -f \"$old_assets\" \"$cur_assets\"",
            "mv -f \"$old_licenses\" \"$cur_licenses\"",
            "rm -f \"$old_bin\" \"$old_manifest\" \"$old_readme\" || exit 1",
            "rm -rf \"$old_assets\" || exit 1",
            "rm -rf \"$old_licenses\" || exit 1",
        ] {
            assert!(
                STATIC_LINUX_SCRIPT.contains(needle),
                "missing in STATIC_LINUX_SCRIPT: {needle}"
            );
        }

        // macOS script: trap precedes wait loop, cleanup restores $old_app when moved_old=1, rm -rf checked.
        let mac_trap = STATIC_MACOS_SCRIPT.find("trap cleanup EXIT\n").unwrap();
        let mac_wait = STATIC_MACOS_SCRIPT.find("while kill -0 \"$pid\"").unwrap();
        assert!(mac_trap < mac_wait);
        for needle in [
            "moved_old=0",
            "moved_old=1",
            "if [ \"$moved_old\" -eq 1 ] && [ ! -e \"$app\" ] && [ -e \"$old_app\" ]; then",
            "rm -rf \"$new_app\" || exit 1",
            "rm -rf \"$old_app\" || exit 1",
        ] {
            assert!(
                STATIC_MACOS_SCRIPT.contains(needle),
                "missing in STATIC_MACOS_SCRIPT: {needle}"
            );
        }
    }

    /// E-2 (Unix only: runs the real script with `/bin/sh`): a failed update puts the old version
    /// back and starts it again; the app is not left closed.
    #[cfg(unix)]
    #[test]
    fn linux_script_relaunches_the_old_version_after_a_failed_update() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let install = dir.path().join("install");
        let staged = install.join(".nekoterm-update-1");
        std::fs::create_dir_all(&staged).unwrap();
        let marker = dir.path().join("relaunched");
        let old = install.join("nekoterm");
        // Written, synced and closed before the script runs it: another test thread's fork
        // could otherwise still hold the write descriptor (ETXTBSY on exec).
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&old).unwrap();
            f.write_all(format!("#!/bin/sh\necho old > '{}'\n", marker.display()).as_bytes())
                .unwrap();
            f.sync_all().unwrap();
        }
        std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(install.join("install-manifest.txt"), "old").unwrap();
        // The staged directory has no binary: the update fails after the app has exited.
        let mut gone = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let pid = gone.id();
        gone.wait().unwrap();
        let log = dir.path().join("update.log");
        let status = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(STATIC_LINUX_SCRIPT)
            .arg("sh")
            .arg(&staged)
            .arg(&install)
            .arg(pid.to_string())
            .arg(dir.path().join("update.tar.gz"))
            .arg(&log)
            .status()
            .unwrap();
        assert!(!status.success());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !marker.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(marker.exists(), "the old version was not started again");
        assert_eq!(
            std::fs::read(install.join("install-manifest.txt")).unwrap(),
            b"old"
        );
    }

    /// A signal must end the script (through the EXIT trap), not run the cleanup and carry on
    /// moving files, and the old version is started at most once.
    #[test]
    fn updater_scripts_end_on_a_signal_and_start_an_app_once() {
        for script in [STATIC_LINUX_SCRIPT, STATIC_MACOS_SCRIPT] {
            assert!(script.contains("trap cleanup EXIT\n"));
            assert!(script.contains("trap 'exit 130' HUP INT TERM\n"));
            assert!(!script.contains("trap cleanup EXIT HUP"));
            assert!(
                script.contains("if [ \"$relaunched\" -eq 0 ]; then\n  relaunched=1\n"),
                "the success path must check and set `relaunched`"
            );
        }
    }

    /// E-2: the macOS script starts the old app again when it fails after the app has exited.
    #[test]
    fn macos_script_relaunches_the_old_app_after_a_failed_update() {
        let cleanup = STATIC_MACOS_SCRIPT.split("trap cleanup").next().unwrap();
        assert!(
            cleanup.contains("open -n \"$app\""),
            "no relaunch in cleanup"
        );
    }
}
