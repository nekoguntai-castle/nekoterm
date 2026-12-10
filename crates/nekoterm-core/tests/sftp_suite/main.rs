//! Consolidated non-Docker SFTP and SSH security integration tests.
#![cfg(feature = "ssh")]

#[path = "../common/mod.rs"]
mod common;

mod support;

mod sftp_hostile;
mod sftp_pipeline_fstat;
#[cfg(all(feature = "ssh", unix))]
mod sftp_random;
mod sftp_resume_checkpoint;
#[cfg(all(feature = "ssh", unix))]
mod sftp_review;
#[cfg(all(feature = "ssh", unix))]
mod sftp_review2;
#[cfg(all(feature = "ssh", unix))]
mod sftp_review3;
#[cfg(all(feature = "ssh", unix))]
mod sftp_review5;
#[cfg(all(feature = "ssh", unix))]
mod sftp_review5_fixes;
#[cfg(all(feature = "ssh", unix))]
mod sftp_review6;
#[cfg(all(feature = "ssh", unix))]
mod sftp_review7;
#[cfg(all(feature = "ssh", unix))]
mod sftp_review8;
mod sftp_scripted_client;
mod sftp_scripted_selftest;
#[cfg(all(feature = "ssh", unix))]
mod sftp_simple;
mod ssh_security;
