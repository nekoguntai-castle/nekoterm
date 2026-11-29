//! NekoTerm setup: per-user installer and uninstaller (Windows only). See README.md.

#![cfg_attr(windows, windows_subsystem = "windows")]

mod cli;
mod payload;
mod running;

#[cfg(windows)]
mod install;
#[cfg(windows)]
mod sys;

#[cfg(windows)]
fn main() {
    install::run();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("Windows only");
    std::process::exit(1);
}
