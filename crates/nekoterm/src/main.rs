//! NekoTerm: a native terminal client.

// Release builds on Windows are GUI-subsystem executables (no console window).
// Debug builds keep the console so `println!`/panics are visible. (`nekoterm_gui_subsystem` is set
// by build.rs for Windows targets when the cargo PROFILE is release.)
#![cfg_attr(nekoterm_gui_subsystem, windows_subsystem = "windows")]

fn main() -> std::process::ExitCode {
    nekoterm::run()
}
