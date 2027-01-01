//! One session shape for the GUI, whatever the transport.
//!
//! * `session`: the types the GUI programs against: [`ByteSession`], [`SessionEvent`],
//!   [`SessionEnd`], [`SessionState`], and one constructor per kind ([`spawn_pty`],
//!   `adopt_ssh_shell`, `connect_telnet`, `open_serial`) returning
//!   `(Box<dyn ByteSession>, Receiver<SessionEvent>)`. Read its module docs for the guarantees.
//! * `engine` (telnet and serial only): the shared machinery under those two kinds: lifecycle,
//!   bounded input, output coalescing, writer and reader threads.
//! * [`text`]: making text from outside safe to show.

mod fault;
mod session;
pub mod text;

#[cfg(any(feature = "telnet", feature = "serial"))]
mod engine;

pub use fault::{Fault, NameNotResolved, name_not_resolved};
pub use session::*;

#[cfg(feature = "telnet")]
pub(crate) use engine::WriteQueue;
#[cfg(any(feature = "telnet", feature = "serial"))]
pub(crate) use engine::{
    Backend, Chunk, Encoder, Parts, Read, Shared, Side, Source, finish_early, new_session,
    run_reader, spawn_writer, try_send_tagged_shared,
};
#[cfg(any(feature = "telnet", feature = "serial"))]
pub use engine::{CTL_CAP, DATA_CAP, IN_CHANNEL, StreamSession};
