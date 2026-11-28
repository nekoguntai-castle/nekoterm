//! Consolidated non-Docker in-band transfer integration tests.
#![cfg(feature = "inband")]

#[macro_use]
#[path = "../inband_common/mod.rs"]
mod inband_common;

mod inband_driver;
mod inband_fuzz;
mod inband_random;
mod inband_sink;
mod inband_sink2;
