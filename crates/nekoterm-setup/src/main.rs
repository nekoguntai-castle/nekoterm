//! NekoTerm setup: per-user installer and uninstaller (Windows only). See README.md.

#![cfg_attr(windows, windows_subsystem = "windows")]

mod cli;
// The data folder rule of the app's store, the same file (standard library only), so `/purge`
// removes the folder the app uses and not a copy of the rule that could drift (audit 2 L11).
#[path = "../../nekoterm-store/src/data_dir_rule.rs"]
#[cfg_attr(not(windows), allow(dead_code))]
mod data_dir_rule;
mod os_reg;
mod payload;
mod plain;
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

#[cfg(test)]
mod manifest_tests {
    /// The embedded manifest keeps Setup unelevated and asks for Common Controls 6 (the task dialog needs it).
    #[test]
    fn setup_manifest_is_as_invoker_and_asks_for_common_controls_6() {
        let m = include_str!("../setup.manifest");
        assert!(
            m.contains(r#"<requestedExecutionLevel level="asInvoker""#),
            "{m}"
        );
        assert!(!m.contains("requireAdministrator") && !m.contains("highestAvailable"));
        let dep = m
            .split("<dependentAssembly>")
            .nth(1)
            .and_then(|s| s.split("</dependentAssembly>").next())
            .unwrap_or("");
        assert!(
            dep.contains(r#"name="Microsoft.Windows.Common-Controls""#),
            "{dep}"
        );
        assert!(dep.contains(r#"version="6.0.0.0""#), "{dep}");
        assert!(
            dep.contains(r#"publicKeyToken="6595b64144ccf1df""#),
            "{dep}"
        );
        // Well-formed enough: every opened assembly tag is closed.
        assert!(m.trim_end().ends_with("</assembly>"));
    }
}
