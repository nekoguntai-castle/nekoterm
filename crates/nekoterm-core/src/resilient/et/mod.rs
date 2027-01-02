//! The Eternal Terminal client.

use super::EtOptions;
use crate::stream::{SessionKind, SessionPair, failed};

pub(super) fn connect(_o: EtOptions) -> SessionPair {
    failed(
        SessionKind::Et,
        "Eternal Terminal sessions are not built yet",
    )
}
