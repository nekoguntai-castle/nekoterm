//! Shell integration: what a shell or another program tells the terminal about itself through
//! escape sequences it already knows how to send, and nothing is injected into the shell.
//!
//! * [`cwd`]: the working directory (OSC 7 and OSC 9;9), parsed from untrusted text.
//! * [`marks`]: prompt and command marks (OSC 133) as a state machine over scrollback lines.
//! * [`osc`]: finds those sequences in the byte stream without changing it.
//!
//! The foreground process's own directory, for a local shell that never says where it is, comes
//! from [`crate::platform::process_cwd`].

pub mod cwd;
pub mod marks;
pub mod osc;

pub use cwd::WorkingDir;
pub use marks::{LineId, MarkKind, MarkTracker, Pos, Record};
pub use osc::{OscScanner, ShellEvent};
