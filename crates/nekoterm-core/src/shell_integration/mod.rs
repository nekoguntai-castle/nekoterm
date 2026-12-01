//! Shell integration: what a shell or another program tells the terminal about itself through
//! escape sequences it already knows how to send, and nothing is injected into the shell.
//!
//! # The rule: terminal output never chooses a directory this app acts on
//!
//! Whatever a program prints (OSC 7, OSC 9;9) is text from the other end of the wire: `cat` of a
//! file, a remote host behind `ssh`, a container shell, a hostile page of output. It may be
//! *shown* (window title, tab label) and nothing more. It is never turned into a path, never
//! looked up on disk, never used as the place a new tab or split starts.
//!
//! * The start directory of a new local shell comes only from the operating system: the pane's
//!   foreground process group's directory, else the shell's ([`crate::platform::foreground`],
//!   type [`OsDir`]). Where the OS cannot say (macOS for now) a new shell starts in the
//!   default directory.
//! * [`WorkingDir`], the type that carries a reported directory, has no method that gives a
//!   filesystem path and its source file uses no path or file-system type (a test enforces it).
//!   Only [`OsDir`] has a path.
//! * What is shown for a local pane that has an OS source: while the shell itself is in the
//!   foreground, the OS directory, whatever was reported; while another program is in the
//!   foreground, the last report received since that program became the foreground, else that
//!   program's OS directory. A report cannot outlive the program that printed it. Panes with no
//!   OS source (SSH, telnet, serial, other platforms) show the last report, as display only.
//! * Network-style paths (`\\host\share`, `//host/share`, `\\?\`, `\\.\`) are not accepted as a
//!   path at all, so not even the text of one is kept.
//!
//! # Parts
//!
//! * [`cwd`]: the reported directory (OSC 7 and OSC 9;9), parsed from untrusted text.
//! * [`marks`]: prompt and command marks (OSC 133) as a state machine over scrollback lines.
//! * [`osc`]: finds those sequences in the byte stream without changing it.

pub mod cwd;
pub mod marks;
pub mod osc;
pub mod osc_notify;

pub use crate::platform::OsDir;
pub use cwd::WorkingDir;
pub use marks::{LineId, MarkKind, MarkTracker, Pos, Record};
pub use osc::{OscScanner, ShellEvent};
pub use osc_notify::{MAX_BODY_CHARS, MAX_TITLE_CHARS, TermNotification};
