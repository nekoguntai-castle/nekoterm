//! What host discovery and external secret lookups share: cleaning untrusted text, running a
//! bounded child process, and a hardened HTTP endpoint and agent.

pub mod endpoint;
pub mod run;
pub mod text;
