//! Telnet and serial tabs, session logging, and the one adapter that makes every kind of session
//! (local shell, SSH shell, telnet, serial) look the same to the terminal view.
//!
//! * `adapter`: core `ByteSession` + `SessionEvent` stream to the terminal's `Session` + `EventSource`.
//! * `status`: connection state and NekoTerm's own notice lines.
//! * `plan`: bookmark or quick-connect text to engine options and the leased login password.
//! * `quick`: `telnet://host[:port]` and `serial:<port>[?baud=...]`.
//! * `logging`: settings, file names, start and stop.
//! * `view`: the telnet / serial tab.
//! * `form`: the editor's model for these kinds (pure, tested).

pub mod adapter;
pub mod echo;
pub mod file_send_ui;
pub mod form;
pub mod gate;
pub mod hex_view;
pub mod logging;
pub mod plan;
pub mod pro;
pub mod quick;
pub mod restart;
pub mod send_panel;
pub mod status;
pub mod view;

pub use plan::StreamPlan;
pub use view::{StreamEvent, StreamView};
