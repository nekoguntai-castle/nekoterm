//! Per-user HKCU OS integration registry plan: URL protocol handlers (`ssh://`, `sftp://`,
//! `telnet://`, `rdp://`, `vnc://`) and Windows Explorer "Open in NekoTerm here" context menu
//! entries.
//!
//! Pure data and decision rules; Win32 registry calls live in `sys.rs`.

#![cfg_attr(not(windows), allow(dead_code))]

pub const DEFAULT_REGKEY: &str = "NekoTerm";

pub const CAPABILITIES_ROOT: &str = r"Software\NekoTerm";
pub const CAPABILITIES_KEY: &str = r"Software\NekoTerm\Capabilities";
pub const URL_ASSOC_KEY: &str = r"Software\NekoTerm\Capabilities\URLAssociations";
pub const REGISTERED_APPS_KEY: &str = r"Software\RegisteredApplications";
pub const REGISTERED_APP_NAME: &str = "NekoTerm";
pub const EXPLORER_BG_KEY: &str = r"Software\Classes\Directory\Background\shell\NekoTerm";
pub const EXPLORER_DIR_KEY: &str = r"Software\Classes\Directory\shell\NekoTerm";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SchemeSpec {
    pub scheme: &'static str,
    pub prog_id: &'static str,
    pub description: &'static str,
}

pub const SCHEMES: &[SchemeSpec] = &[
    SchemeSpec {
        scheme: "ssh",
        prog_id: "NekoTerm.URL.ssh",
        description: "URL:SSH Protocol",
    },
    SchemeSpec {
        scheme: "sftp",
        prog_id: "NekoTerm.URL.sftp",
        description: "URL:SFTP Protocol",
    },
    SchemeSpec {
        scheme: "telnet",
        prog_id: "NekoTerm.URL.telnet",
        description: "URL:Telnet Protocol",
    },
    SchemeSpec {
        scheme: "rdp",
        prog_id: "NekoTerm.URL.rdp",
        description: "URL:RDP Protocol",
    },
    SchemeSpec {
        scheme: "vnc",
        prog_id: "NekoTerm.URL.vnc",
        description: "URL:VNC Protocol",
    },
];

pub fn is_valid_scheme(s: &str) -> bool {
    SCHEMES.iter().any(|spec| spec.scheme == s)
}

/// Only the default `"NekoTerm"` registration manages global HKCU protocol and Explorer entries;
/// test runs using a redirected `/regkey=<name>` must leave the real user registration untouched.
pub fn should_manage(regkey: &str, no_os_integration: bool) -> bool {
    !no_os_integration && regkey == DEFAULT_REGKEY
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegKeySpec {
    pub subkey: String,
    /// `(value_name, data)` where `""` sets the `(Default)` value.
    pub values: Vec<(&'static str, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OsIntegrationPlan {
    /// HKCU keys always written when OS integration is enabled (ProgIds, Capabilities,
    /// RegisteredApplications value, and Explorer context menu entries).
    pub keys: Vec<RegKeySpec>,
    /// Candidate direct `Software\Classes\<scheme>` trees. Written only when unclaimed or already
    /// pointing to NekoTerm so another configured handler is never clobbered.
    pub direct_schemes: Vec<(&'static str, Vec<RegKeySpec>)>,
}

pub fn icon_value(exe_path: &str) -> String {
    format!("\"{exe_path}\",0")
}

pub fn url_command(exe_path: &str) -> String {
    format!("\"{exe_path}\" -- \"%1\"")
}

pub fn explorer_bg_command(exe_path: &str) -> String {
    format!("\"{exe_path}\" --dir \"%V\\.\"")
}

pub fn explorer_dir_command(exe_path: &str) -> String {
    format!("\"{exe_path}\" --dir \"%1\\.\"")
}

pub fn prog_id_subkey(prog_id: &str) -> String {
    format!(r"Software\Classes\{prog_id}")
}

pub fn scheme_subkey(scheme: &str) -> String {
    format!(r"Software\Classes\{scheme}")
}

pub fn scheme_command_subkey(scheme: &str) -> String {
    format!(r"Software\Classes\{scheme}\shell\open\command")
}

fn protocol_tree(base_subkey: &str, description: &str, exe_path: &str) -> Vec<RegKeySpec> {
    let icon = icon_value(exe_path);
    let cmd = url_command(exe_path);
    vec![
        RegKeySpec {
            subkey: base_subkey.to_string(),
            values: vec![
                ("", description.to_string()),
                ("URL Protocol", String::new()),
            ],
        },
        RegKeySpec {
            subkey: format!(r"{base_subkey}\DefaultIcon"),
            values: vec![("", icon)],
        },
        RegKeySpec {
            subkey: format!(r"{base_subkey}\shell\open\command"),
            values: vec![("", cmd)],
        },
    ]
}

/// Build the full per-user HKCU OS integration registry plan for `exe_path`.
pub fn build_plan(exe_path: &str) -> OsIntegrationPlan {
    let mut keys = Vec::new();
    let mut url_assocs = Vec::with_capacity(SCHEMES.len());
    let mut direct_schemes = Vec::with_capacity(SCHEMES.len());

    for spec in SCHEMES {
        keys.extend(protocol_tree(
            &prog_id_subkey(spec.prog_id),
            spec.description,
            exe_path,
        ));
        url_assocs.push((spec.scheme, spec.prog_id.to_string()));
        direct_schemes.push((
            spec.scheme,
            protocol_tree(&scheme_subkey(spec.scheme), spec.description, exe_path),
        ));
    }

    keys.push(RegKeySpec {
        subkey: CAPABILITIES_KEY.to_string(),
        values: vec![
            ("ApplicationName", "NekoTerm".to_string()),
            (
                "ApplicationDescription",
                "Native terminal and remote-access client".to_string(),
            ),
        ],
    });
    keys.push(RegKeySpec {
        subkey: URL_ASSOC_KEY.to_string(),
        values: url_assocs,
    });
    keys.push(RegKeySpec {
        subkey: REGISTERED_APPS_KEY.to_string(),
        values: vec![(REGISTERED_APP_NAME, CAPABILITIES_KEY.to_string())],
    });

    let icon = icon_value(exe_path);
    keys.push(RegKeySpec {
        subkey: EXPLORER_BG_KEY.to_string(),
        values: vec![
            ("", "Open in NekoTerm here".to_string()),
            ("Icon", icon.clone()),
        ],
    });
    keys.push(RegKeySpec {
        subkey: format!(r"{EXPLORER_BG_KEY}\command"),
        values: vec![("", explorer_bg_command(exe_path))],
    });
    keys.push(RegKeySpec {
        subkey: EXPLORER_DIR_KEY.to_string(),
        values: vec![("", "Open in NekoTerm here".to_string()), ("Icon", icon)],
    });
    keys.push(RegKeySpec {
        subkey: format!(r"{EXPLORER_DIR_KEY}\command"),
        values: vec![("", explorer_dir_command(exe_path))],
    });

    OsIntegrationPlan {
        keys,
        direct_schemes,
    }
}

/// Extract the executable path from a Windows shell command line (`"C:\...\foo.exe" ...`).
pub fn command_exe_path(cmd: &str) -> Option<&str> {
    let t = cmd.trim_start();
    if let Some(rest) = t.strip_prefix('"') {
        rest.split('"').next().filter(|s| !s.is_empty())
    } else {
        t.split_whitespace().next().filter(|s| !s.is_empty())
    }
}

fn norm_win_path(p: &str) -> String {
    p.replace('/', "\\").trim_end_matches('\\').to_lowercase()
}

/// True when `cmd` invokes `nekoterm.exe` (regardless of install folder).
pub fn command_is_nekoterm(cmd: &str) -> bool {
    let Some(exe) = command_exe_path(cmd) else {
        return false;
    };
    let leaf = exe.rsplit(['\\', '/']).next().unwrap_or("");
    leaf.eq_ignore_ascii_case("nekoterm.exe")
}

/// True when `cmd` invokes specifically `our_exe` (case-insensitive, normalized separators).
pub fn command_matches_exe(cmd: &str, our_exe: &str) -> bool {
    let Some(exe) = command_exe_path(cmd) else {
        return false;
    };
    norm_win_path(exe) == norm_win_path(our_exe)
}

/// Whether install/upgrade should write `Software\Classes\<scheme>`.
/// Never clobbers an existing non-NekoTerm handler.
pub fn should_claim_scheme(key_exists: bool, existing_command: Option<&str>) -> bool {
    !key_exists || existing_command.is_some_and(command_is_nekoterm)
}

/// Whether uninstall should remove `Software\Classes\<scheme>` for an owned scheme.
/// Only removes when a command exists and still points to `our_exe`; missing/empty commands or
/// commands pointing elsewhere are left alone.
pub fn should_remove_direct_scheme(existing_command: Option<&str>, our_exe: &str) -> bool {
    existing_command.is_some_and(|cmd| command_matches_exe(cmd, our_exe))
}

/// Resolve the `ManifestOs` to record in `install-manifest.txt`.
/// When OS integration is disabled for this run (`manage_os == false`, e.g. `/no-os-integration`
/// or a redirected `/regkey`), any existing `old` ownership is preserved so a later uninstall
/// still cleans up previously registered keys.
pub fn resolve_manifest_os(
    manage_os: bool,
    claimed_schemes: Vec<String>,
    old: Option<&ManifestOs>,
) -> ManifestOs {
    if manage_os {
        ManifestOs {
            os_integration: true,
            owned_schemes: claimed_schemes,
        }
    } else {
        old.cloned().unwrap_or_default()
    }
}

/// Subkeys under HKCU to delete recursively on uninstall when NekoTerm owns OS integration.
pub fn owned_trees_to_delete(
    owned_schemes: &[String],
    scheme_commands: &[(String, Option<String>)],
    our_exe: &str,
) -> Vec<String> {
    let mut trees: Vec<String> = SCHEMES.iter().map(|s| prog_id_subkey(s.prog_id)).collect();
    trees.push(CAPABILITIES_KEY.to_string());
    trees.push(EXPLORER_BG_KEY.to_string());
    trees.push(EXPLORER_DIR_KEY.to_string());
    for scheme in owned_schemes {
        if !is_valid_scheme(scheme) {
            continue;
        }
        let existing_cmd = scheme_commands
            .iter()
            .find(|(s, _)| s == scheme)
            .and_then(|(_, c)| c.as_deref());
        if should_remove_direct_scheme(existing_cmd, our_exe) {
            trees.push(scheme_subkey(scheme));
        }
    }
    trees
}

/// Manifest state for OS integration (additive fields in `install-manifest.txt`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ManifestOs {
    pub os_integration: bool,
    pub owned_schemes: Vec<String>,
}

impl ManifestOs {
    pub fn parse_line(&mut self, line: &str) -> bool {
        if let Some(v) = line.strip_prefix("os_integration=") {
            self.os_integration = v == "1";
            return true;
        }
        if let Some(v) = line.strip_prefix("scheme=") {
            if is_valid_scheme(v) && !self.owned_schemes.iter().any(|s| s == v) {
                self.owned_schemes.push(v.to_string());
            }
            return true;
        }
        false
    }

    pub fn append_lines(&self, out: &mut String) {
        if self.os_integration {
            out.push_str("os_integration=1\n");
            for s in &self.owned_schemes {
                if is_valid_scheme(s) {
                    out.push_str(&format!("scheme={s}\n"));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_contains_all_progids_capabilities_and_explorer_entries() {
        let exe = r"C:\Users\demo\AppData\Local\Programs\NekoTerm\nekoterm.exe";
        let plan = build_plan(exe);

        let find = |subkey: &str| -> &RegKeySpec {
            plan.keys
                .iter()
                .find(|k| k.subkey == subkey)
                .unwrap_or_else(|| panic!("missing key {subkey}"))
        };

        for scheme in ["ssh", "sftp", "telnet", "rdp", "vnc"] {
            let root = find(&format!(r"Software\Classes\NekoTerm.URL.{scheme}"));
            assert!(root
                .values
                .iter()
                .any(|(n, v)| *n == "URL Protocol" && v.is_empty()));
            let icon = find(&format!(
                r"Software\Classes\NekoTerm.URL.{scheme}\DefaultIcon"
            ));
            assert_eq!(icon.values, vec![("", format!("\"{exe}\",0"))]);
            let cmd = find(&format!(
                r"Software\Classes\NekoTerm.URL.{scheme}\shell\open\command"
            ));
            assert_eq!(cmd.values, vec![("", format!("\"{exe}\" -- \"%1\""))]);
        }

        let caps = find(CAPABILITIES_KEY);
        assert!(caps
            .values
            .contains(&("ApplicationName", "NekoTerm".into())));
        assert!(caps
            .values
            .iter()
            .any(|(n, v)| *n == "ApplicationDescription" && !v.is_empty()));

        let assocs = find(URL_ASSOC_KEY);
        for scheme in ["ssh", "sftp", "telnet", "rdp", "vnc"] {
            assert!(assocs
                .values
                .contains(&(scheme, format!("NekoTerm.URL.{scheme}"))));
        }

        let reg_apps = find(REGISTERED_APPS_KEY);
        assert_eq!(
            reg_apps.values,
            vec![("NekoTerm", CAPABILITIES_KEY.to_string())]
        );

        let bg = find(EXPLORER_BG_KEY);
        assert_eq!(
            bg.values,
            vec![
                ("", "Open in NekoTerm here".into()),
                ("Icon", format!("\"{exe}\",0"))
            ]
        );
        let bg_cmd = find(&format!(r"{EXPLORER_BG_KEY}\command"));
        assert_eq!(
            bg_cmd.values,
            vec![("", format!("\"{exe}\" --dir \"%V\\.\""))]
        );

        let dir = find(EXPLORER_DIR_KEY);
        assert_eq!(
            dir.values,
            vec![
                ("", "Open in NekoTerm here".into()),
                ("Icon", format!("\"{exe}\",0"))
            ]
        );
        let dir_cmd = find(&format!(r"{EXPLORER_DIR_KEY}\command"));
        assert_eq!(
            dir_cmd.values,
            vec![("", format!("\"{exe}\" --dir \"%1\\.\""))]
        );

        assert_eq!(plan.direct_schemes.len(), 5);
    }

    #[test]
    fn direct_scheme_never_clobbers_other_handlers() {
        assert!(should_claim_scheme(false, None));
        assert!(should_claim_scheme(
            true,
            Some(r#""C:\Old\NekoTerm\nekoterm.exe" -- "%1""#)
        ));
        assert!(should_claim_scheme(
            true,
            Some(r#"C:\Portable\NekoTerm.EXE "%1""#)
        ));
        assert!(!should_claim_scheme(true, None));
        assert!(!should_claim_scheme(
            true,
            Some(r#""C:\Program Files\PuTTY\putty.exe" "%1""#)
        ));
        assert!(!should_claim_scheme(
            true,
            Some(r#""C:\Windows\System32\mstsc.exe" "%1""#)
        ));
    }

    #[test]
    fn non_default_regkey_and_opt_out_skip_os_integration() {
        assert!(should_manage("NekoTerm", false));
        assert!(!should_manage("NekoTerm", true));
        assert!(!should_manage("NekoTermSetupSmoke", false));
        assert!(!should_manage("NekoTermSetupSmokeX", false));
    }

    #[test]
    fn manifest_round_trips_owned_schemes_and_reads_v1_without_them() {
        // Older v1 manifest without os_integration / scheme lines.
        let mut old = ManifestOs::default();
        for line in [
            "version=0.1.0",
            "arch=arm64",
            "regkey=NekoTerm",
            "file=nekoterm.exe",
        ] {
            assert!(!old.parse_line(line));
        }
        assert!(!old.os_integration);
        assert!(old.owned_schemes.is_empty());

        // New manifest with owned schemes; unknown/duplicate schemes ignored.
        let orig = ManifestOs {
            os_integration: true,
            owned_schemes: vec!["ssh".into(), "vnc".into()],
        };
        let mut text = String::from("NekoTerm-install-manifest 1\nversion=0.1.0\n");
        orig.append_lines(&mut text);
        text.push_str("scheme=bogus\nscheme=ssh\n");

        let mut parsed = ManifestOs::default();
        for line in text.lines() {
            parsed.parse_line(line);
        }
        assert_eq!(parsed, orig);
    }

    #[test]
    fn uninstall_removes_only_direct_schemes_still_pointing_to_this_exe() {
        let exe = r"C:\Users\demo\AppData\Local\Programs\NekoTerm\nekoterm.exe";
        assert!(!should_remove_direct_scheme(None, exe));
        assert!(!should_remove_direct_scheme(Some(""), exe));
        assert!(should_remove_direct_scheme(
            Some(&format!("\"{exe}\" -- \"%1\"")),
            exe
        ));

        let owned = vec!["ssh".into(), "telnet".into(), "rdp".into(), "vnc".into()];
        let cmds = vec![
            ("ssh".into(), Some(format!("\"{exe}\" -- \"%1\""))),
            (
                "telnet".into(),
                Some(r#""C:\Other\PuTTY\putty.exe" "%1""#.into()),
            ),
            (
                "rdp".into(),
                Some(r#""C:\OtherCopy\nekoterm.exe" -- "%1""#.into()),
            ),
            ("vnc".into(), None),
        ];
        let del = owned_trees_to_delete(&owned, &cmds, exe);
        assert!(del.contains(&r"Software\Classes\NekoTerm.URL.ssh".into()));
        assert!(del.contains(&r"Software\Classes\NekoTerm.URL.vnc".into()));
        assert!(del.contains(&CAPABILITIES_KEY.into()));
        assert!(del.contains(&EXPLORER_BG_KEY.into()));
        assert!(del.contains(&EXPLORER_DIR_KEY.into()));
        assert!(del.contains(&r"Software\Classes\ssh".into()));
        assert!(!del.contains(&r"Software\Classes\telnet".into()));
        assert!(!del.contains(&r"Software\Classes\rdp".into()));
        assert!(!del.contains(&r"Software\Classes\vnc".into()));

        // Preserves Software\Classes\ssh when its command is None.
        let del_none = owned_trees_to_delete(&["ssh".into()], &[("ssh".into(), None)], exe);
        assert!(!del_none.contains(&r"Software\Classes\ssh".into()));
    }

    #[test]
    fn upgrade_with_no_os_integration_preserves_previous_manifest_ownership() {
        let old = ManifestOs {
            os_integration: true,
            owned_schemes: vec!["ssh".into(), "rdp".into()],
        };
        let preserved = resolve_manifest_os(false, Vec::new(), Some(&old));
        assert_eq!(preserved, old);

        let fresh_disabled = resolve_manifest_os(false, Vec::new(), None);
        assert_eq!(fresh_disabled, ManifestOs::default());

        let upgraded = resolve_manifest_os(true, vec!["ssh".into()], Some(&old));
        assert_eq!(
            upgraded,
            ManifestOs {
                os_integration: true,
                owned_schemes: vec!["ssh".into()],
            }
        );
    }
}
