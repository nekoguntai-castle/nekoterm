//! Dragging files out of the app's own Files view onto a terminal pane: which outcome a source and
//! a target give, and the text pasted for files that live on a server. Pure, so it is unit tested.

use crate::files::drag::{Item, plain_name};
use crate::files::local::path_from_raw;
use crate::files_toggle::HostKey;
use crate::view::DropTargetKind;
use nekoterm_core::ssh::sftp::RemotePath;
use std::path::PathBuf;

/// Shown when files on a server are dropped where they cannot be pasted as paths.
pub const ON_SERVER_NOTICE: &str =
    "These files are on the server. Drag them to the local side first to download them.";

/// Shown when the dragged names cannot be pasted safely.
pub const UNSAFE_NAME_NOTICE: &str =
    "Did not paste the dropped path(s): a name has characters that are not safe in a terminal.";

/// Shown when the files come from another host than the terminal's.
pub const OTHER_HOST_NOTICE: &str =
    "These files are on another server. Drag them to the local side first to download them.";

/// What a drop of in-app files does on a terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Local files: exactly what dropping those paths from the desktop does.
    AsDesktopDrop,
    /// Server files on an SSH terminal: paste their paths if it is the same host.
    PasteRemotePaths,
    /// Server files where they mean nothing: say so.
    OnServerNotice,
}

pub fn outcome(from_remote: bool, target: DropTargetKind) -> Outcome {
    match (from_remote, target) {
        (false, _) => Outcome::AsDesktopDrop,
        (true, DropTargetKind::SshRemote) => Outcome::PasteRemotePaths,
        (true, DropTargetKind::LocalShell | DropTargetKind::StreamPaste) => Outcome::OnServerNotice,
    }
}

/// Is the terminal's session to the host the browser belongs to? An unknown browser host is
/// never the same.
pub fn same_host(terminal: &HostKey, browser: Option<&HostKey>) -> bool {
    browser == Some(terminal)
}

/// The local paths of dragged items (names with a separator, `.` or `..` are left out).
pub fn local_paths(dir: &std::path::Path, items: &[Item]) -> Vec<PathBuf> {
    items
        .iter()
        .filter(|i| plain_name(&i.raw))
        .map(|i| path_from_raw(dir, &i.raw))
        .collect()
}

/// The text to paste for items of the server folder `dir`: absolute paths, POSIX-escaped, joined
/// by spaces. Names come from the server, so anything that is not UTF-8, or holds NUL or a
/// control character, refuses the whole drop (`Err` holds the notice).
pub fn remote_paste_text(dir: &RemotePath, items: &[Item]) -> Result<String, &'static str> {
    let mut parts = Vec::with_capacity(items.len());
    for it in items {
        if !plain_name(&it.raw) {
            return Err(UNSAFE_NAME_NOTICE);
        }
        let full = dir.join(&it.raw);
        let s = std::str::from_utf8(full.as_bytes()).map_err(|_| UNSAFE_NAME_NOTICE)?;
        if !s.starts_with('/') || s.chars().any(char::is_control) {
            return Err(UNSAFE_NAME_NOTICE);
        }
        parts.push(crate::drop_escape::escape_posix_text(s).ok_or(UNSAFE_NAME_NOTICE)?);
    }
    if parts.is_empty() {
        return Err(UNSAFE_NAME_NOTICE);
    }
    Ok(parts.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_core::ssh::sftp::FileType;

    fn item(n: &[u8]) -> Item {
        Item {
            raw: n.to_vec(),
            kind: FileType::File,
        }
    }

    fn target(user: &str) -> HostKey {
        HostKey::Target {
            user: user.into(),
            host: "h".into(),
            port: 22,
            private: false,
        }
    }

    #[test]
    fn local_files_act_like_a_desktop_drop_everywhere() {
        for t in [
            DropTargetKind::LocalShell,
            DropTargetKind::SshRemote,
            DropTargetKind::StreamPaste,
        ] {
            assert_eq!(outcome(false, t), Outcome::AsDesktopDrop);
        }
    }

    #[test]
    fn server_files_paste_only_on_ssh() {
        assert_eq!(
            outcome(true, DropTargetKind::SshRemote),
            Outcome::PasteRemotePaths
        );
        assert_eq!(
            outcome(true, DropTargetKind::LocalShell),
            Outcome::OnServerNotice
        );
        assert_eq!(
            outcome(true, DropTargetKind::StreamPaste),
            Outcome::OnServerNotice
        );
    }

    #[test]
    fn same_host_needs_a_known_equal_host() {
        assert!(same_host(&target("a"), Some(&target("a"))));
        assert!(!same_host(&target("a"), Some(&target("b"))));
        assert!(!same_host(&target("a"), None));
    }

    #[test]
    fn remote_paths_are_absolute_and_escaped() {
        let dir = RemotePath::from("/srv/my dir");
        let t = remote_paste_text(&dir, &[item(b"a.txt"), item(b"it's; rm")]).unwrap();
        assert_eq!(t, "'/srv/my dir/a.txt' '/srv/my dir/it'\\''s; rm'");
    }

    #[test]
    fn root_folder_does_not_double_the_slash() {
        let t = remote_paste_text(&RemotePath::from("/"), &[item(b"x")]).unwrap();
        assert_eq!(t, "/x");
    }

    #[test]
    fn refuses_non_utf8_nul_and_control_names() {
        let dir = RemotePath::from("/d");
        for bad in [&b"a\xff"[..], b"a\0b", b"a\nb", b"a\x1bb"] {
            assert_eq!(
                remote_paste_text(&dir, &[item(b"ok"), item(bad)]),
                Err(UNSAFE_NAME_NOTICE)
            );
        }
    }

    #[test]
    fn refuses_a_relative_folder_and_separator_names() {
        assert!(remote_paste_text(&RemotePath::from("rel"), &[item(b"a")]).is_err());
        assert!(remote_paste_text(&RemotePath::from("/d"), &[item(b"../x"), item(b"..")]).is_err());
    }

    #[test]
    fn local_paths_drop_bad_names() {
        let dir = std::path::Path::new("base");
        let p = local_paths(dir, &[item(b"a"), item(b".."), item(b"b/c")]);
        assert_eq!(p, vec![dir.join("a")]);
    }
}
