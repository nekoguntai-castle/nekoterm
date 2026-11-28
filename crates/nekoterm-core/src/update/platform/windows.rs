//! Windows: the setup exe. **Compiled for both Windows targets, not run on Windows.**

use std::fs::OpenOptions;
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;

const FILE_SHARE_READ: u32 = 0x1;
const FILE_SHARE_DELETE: u32 = 0x4;

/// The part file while it is written: others may read it and it may be renamed, nobody else may write it.
pub(super) fn configure_download_file(opts: &mut OpenOptions) {
    opts.share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE);
}

/// The verified handle: others may read the file, nobody may write, rename or delete it while the
/// handle is held (no `FILE_SHARE_WRITE`, no `FILE_SHARE_DELETE`).
pub(super) fn configure_sealed(opts: &mut OpenOptions) {
    opts.share_mode(FILE_SHARE_READ);
}

/// Nothing to do: the owner-only access list was set when the file was created, and a read-only
/// attribute would only make the clean-up fail.
pub(super) fn seal_file(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// The setup puts `uninstall.exe` and `install-manifest.txt` next to the exe it installs
/// (`crates/nekoterm-setup/src/install.rs`). The portable exe has neither.
pub(super) fn installer_supported() -> bool {
    let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(Path::to_path_buf))
    else {
        return false;
    };
    dir.join("uninstall.exe").is_file() && dir.join("install-manifest.txt").is_file()
}

pub(super) fn installer_log_hint() -> Option<&'static str> {
    Some(r"%TEMP%\NekoTerm-Setup.log")
}

/// Start the setup exe silently, waiting for this process to exit and relaunching the app afterwards:
/// `/S /waitpid=<this pid> /relaunch`. The pid and the path are the only things the app puts on the
/// command line, passed as an argument list (never one string). The setup gives up after 60 s of
/// waiting, so the caller starts it only once the app is certain to quit (after every question).
/// Setup exit codes (the app has quit by then and cannot read them): 0 done, 1 update failed (the old
/// version is relaunched), 2 bad command line, 3 NekoTerm still running, 4 timed out waiting for the pid.
pub(super) fn start_installer(path: &Path) -> io::Result<()> {
    installer_command(path, std::process::id())
        .spawn()
        .map(|_child| ())
}

fn installer_command(path: &Path, pid: u32) -> std::process::Command {
    let mut c = std::process::Command::new(path);
    c.arg("/S").arg(format!("/waitpid={pid}")).arg("/relaunch");
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_line_is_an_argument_list_with_the_pid() {
        let c = installer_command(Path::new("setup.exe"), 4242);
        let args: Vec<String> = c
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, ["/S", "/waitpid=4242", "/relaunch"]);
    }
}
