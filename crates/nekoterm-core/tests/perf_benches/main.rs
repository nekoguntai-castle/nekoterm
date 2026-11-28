//! Consolidated ignored performance benchmarks.

#[cfg(all(feature = "ssh", unix))]
#[macro_use]
#[path = "../common/mod.rs"]
mod common;
#[cfg(all(feature = "inband", unix))]
#[macro_use]
#[path = "../inband_common/mod.rs"]
mod inband_common;

#[cfg(all(feature = "inband", unix))]
mod inband_bench;
#[cfg(all(feature = "ssh", unix))]
mod sftp_bench;
#[cfg(all(feature = "ssh", unix))]
mod sftp_bench_compare;
#[cfg(all(unix, feature = "telnet", feature = "serial", target_os = "linux"))]
mod stream_bench;
