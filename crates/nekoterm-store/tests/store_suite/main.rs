//! Consolidated nekoterm-store integration tests (excluding per-process D-Bus and resolver suites).

mod import_hostile;
mod import_keychain;
mod keybinding_report;
mod migrations;
mod perf;
mod quick_commands_exchange;
mod review_fixes;
mod secrets_no_leak;
mod telnet_secrets;
