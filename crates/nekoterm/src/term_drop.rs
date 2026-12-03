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

/// Shown when the browser the files came from is not open any more.
pub const BROWSER_GONE_NOTICE: &str =
    "The Files view these files came from was closed, so they were not pasted.";

/// What is being dragged over a terminal pane right now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Hover {
    #[default]
    NotOver,
    /// Files from the desktop.
    Desktop,
    /// Local items out of the app's Files view.
    LocalItems,
    /// Server items out of the app's Files view.
    RemoteItems,
}

/// The badge shown over the pane while dragging, or `None` for no badge and no highlight (the
/// drop would only show a notice).
pub fn badge(hover: Hover, target: DropTargetKind) -> Option<&'static str> {
    let paste = "Drop to paste path(s)";
    match (hover, target) {
        (Hover::NotOver, _) => None,
        (Hover::Desktop | Hover::LocalItems, DropTargetKind::SshRemote) => {
            Some("Drop to upload or paste")
        }
        (Hover::Desktop | Hover::LocalItems, _) => Some(paste),
        (Hover::RemoteItems, t) => match outcome(true, t) {
            Outcome::PasteRemotePaths => Some(paste),
            Outcome::OnServerNotice | Outcome::AsDesktopDrop => None,
        },
    }
}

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

/// May server paths be pasted into the terminal of `terminal`? `Err` holds the notice.
pub fn paste_allowed(terminal: &HostKey, browser: Option<&HostKey>) -> Result<(), &'static str> {
    match browser {
        None => Err(BROWSER_GONE_NOTICE),
        Some(b) if same_host(terminal, Some(b)) => Ok(()),
        Some(_) => Err(OTHER_HOST_NOTICE),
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
        if !s.starts_with('/') || s.chars().any(crate::quick_review::is_invisible) {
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

    #[test]
    fn refuses_bidi_and_zero_width_names() {
        let dir = RemotePath::from("/d");
        for bad in ["a\u{202e}b", "a\u{200b}b", "a\u{feff}", "a\u{2066}b"] {
            assert_eq!(
                remote_paste_text(&dir, &[item(bad.as_bytes())]),
                Err(UNSAFE_NAME_NOTICE),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn a_gone_browser_and_another_host_have_their_own_notices() {
        assert_eq!(paste_allowed(&target("a"), Some(&target("a"))), Ok(()));
        assert_eq!(
            paste_allowed(&target("a"), Some(&target("b"))),
            Err(OTHER_HOST_NOTICE)
        );
        assert_eq!(paste_allowed(&target("a"), None), Err(BROWSER_GONE_NOTICE));
        assert!(!BROWSER_GONE_NOTICE.contains("another server"));
    }

    #[test]
    fn same_host_tells_private_and_bookmark_apart() {
        let plain = target("u");
        let mut private = target("u");
        if let HostKey::Target { private: p, .. } = &mut private {
            *p = true;
        }
        assert!(!same_host(&plain, Some(&private)));
        assert!(!same_host(&private, Some(&plain)));
        assert!(same_host(&private, Some(&private.clone())));
        let bm = HostKey::Bookmark("b1".into());
        assert!(!same_host(&bm, Some(&plain)));
        assert!(!same_host(&plain, Some(&bm)));
        assert!(same_host(&bm, Some(&HostKey::Bookmark("b1".into()))));
        assert!(!same_host(&bm, Some(&HostKey::Bookmark("b2".into()))));
    }

    #[test]
    fn badge_follows_what_the_drop_will_do() {
        use Hover::*;
        let all = [
            DropTargetKind::LocalShell,
            DropTargetKind::SshRemote,
            DropTargetKind::StreamPaste,
        ];
        for k in all {
            assert_eq!(badge(NotOver, k), None);
        }
        assert_eq!(
            badge(Desktop, DropTargetKind::SshRemote),
            Some("Drop to upload or paste")
        );
        assert_eq!(
            badge(LocalItems, DropTargetKind::SshRemote),
            Some("Drop to upload or paste")
        );
        for k in [DropTargetKind::LocalShell, DropTargetKind::StreamPaste] {
            assert_eq!(badge(Desktop, k), Some("Drop to paste path(s)"));
            assert_eq!(badge(LocalItems, k), Some("Drop to paste path(s)"));
            // Server files only show the notice: no highlight, no badge.
            assert_eq!(badge(RemoteItems, k), None);
        }
        assert_eq!(
            badge(RemoteItems, DropTargetKind::SshRemote),
            Some("Drop to paste path(s)")
        );
    }
}
