//! NekoTerm: a native terminal client.

// The `.res` builder shared with build.rs; included here only so its unit tests run.
#[cfg(test)]
#[path = "../windows/manifest_res.rs"]
mod manifest_res;
#[cfg(test)]
mod step_budgets;
#[cfg(test)]
#[path = "../windows/version_res.rs"]
mod version_res;
#[cfg(test)]
mod words_guard;

#[macro_use]
mod diag_log;
mod agent_fwd;
mod agent_fwd_dialog;
mod ai_markdown;
mod ai_panel;
mod alloc_tuning;
mod app;
mod appearance;
mod audio;
mod backdrop_setting;
mod banner;
mod bar_text;
mod bell;
mod bg_effect;
mod bg_image;
mod bg_pack;
mod binding_trust;
mod cast_replay;
mod cli;
mod clock;
mod confirm;
mod conn_mode;
mod connect;
mod containers_ui;
mod crash_report;
mod dialogs;
mod disconnect;
mod discover;
mod discover_ui;
mod discovery_sources_ui;
mod drop_escape;
mod drop_upload_dialog;
mod edit_merge;
mod editor;
mod entry_menus;
mod env_source;
mod ext_connect;
mod ext_secrets_bridge;
mod ext_secrets_dest;
mod ext_turns;
mod files;
mod files_follow;
mod files_place;
mod files_toggle;
mod fleet_diff_panel;
mod flight_recorder;
mod flight_recorder_panel;
mod folder_open;
mod forwards_dialog;
mod forwards_ui;
mod host_discovery_ui;
mod host_question;
mod i18n;
mod image_clipboard;
mod import_export;
mod inband_ui;
mod kept_password;
mod keygen_ui;
mod keys;
mod keys_ui;
mod known_hosts_ui;
mod lasting_status;
mod layouts_ui;
mod left_panel;
mod ligatures;
mod list_edit;
mod main_bounds;
mod mark_cache;
mod mcp_bridge;
mod mcp_modal;
mod mcp_server;
mod multi_runner;
mod multi_runner_connect;
mod multi_runner_ui;
mod native_window;
mod notice_view;
mod notifications;
mod output_file;
mod pacer;
mod palette_view;
mod pane_origin;
mod pane_question;
mod password_managers_ui;
mod paste_confirm;
mod paste_dialog;
mod path_pick;
mod prod_shield;
mod profile_events;
mod quick_connect;
mod quick_drawer;
mod quick_form;
mod quick_prompt;
mod quick_review;
mod quick_run;
mod quick_save;
mod quit;
mod rail_place;
mod rail_window;
mod rdp_pins;
mod rdp_security;
mod readable;
mod recent;
mod reconnect;
mod reconnect_group;
mod remote_desktop_view;
mod report_ui;
mod resilient;
mod root;
mod route_identity;
mod search_all;
mod secrets_ui;
mod selftest;
mod session;
mod session_down;
mod session_restore;
mod settings_ui;
mod share_chip;
mod shell_hint;
mod shell_picker;
mod shell_ui;
mod sidebar;
mod snapshot;
mod ssh_import;
mod ssh_session;
mod ssh_view;
mod stats;
mod status_bar;
mod streams;
mod stuck_folders;
mod swatches;
mod sync_auto;
mod sync_ui;
mod tab_move;
mod term_drop;
mod term_menu;
mod terminal;
mod text_edit;
mod theme;
mod theme_edit;
mod tmux_ui;
mod toolbar_editor;
mod transfer_strip;
mod transfer_strip_view;
mod transfers_data;
mod transfers_panel;
mod transfers_view;
mod tray;
mod triggers_ui;
mod update;
mod view;
mod view_window;
mod visor;
mod watch_only;
mod welcome;
mod whats_new;
mod widgets_panel;
mod window_hub;
mod x11;
mod x11_dialog;

pub(crate) use nekoterm_ipc::{deep_link, single_instance};
pub(crate) use nekoterm_report as report;
pub(crate) use nekoterm_term_core::{find, history, mouse, osc52, runs, shell_state};
pub(crate) use nekoterm_ui::{actions, tab_activity, tab_label, tab_mark, tab_tint, ui};

pub(crate) mod close_ask {
    pub(crate) use nekoterm_term_core::close_ask::*;

    #[cfg(test)]
    thread_local! {
        /// For app tests whose shell sits idle at its prompt but that need the "still running"
        /// question (quit, close): every live session asks.
        pub static ASK_FOR_EVERY_LIVE_SESSION: std::cell::Cell<bool> =
            const { std::cell::Cell::new(false) };
    }

    #[cfg(test)]
    pub fn needs_question(live: bool, session: Session) -> bool {
        if live && ASK_FOR_EVERY_LIVE_SESSION.with(std::cell::Cell::get) {
            return true;
        }
        nekoterm_term_core::close_ask::needs_question(live, session)
    }
}

use gpui::Application;
use std::path::PathBuf;

fn usage() {
    eprint!("{}", cli::HELP);
}

/// `nekoterm telnet host[:port]` and `nekoterm serial port [baud]`: one tab each. Returns the
/// quick-connect text too (what is handed to a running instance).
fn parse_stream(
    kind: &str,
    args: &mut impl Iterator<Item = String>,
) -> Result<(String, streams::StreamPlan), String> {
    let target = args
        .next()
        .ok_or_else(|| "no host or port given".to_string())?;
    let text = match kind {
        "telnet" => format!("telnet://{target}"),
        _ => match args.next() {
            Some(baud) => format!("serial:{target}?baud={baud}"),
            None => format!("serial:{target}"),
        },
    };
    let plan = streams::quick::parse(&text).unwrap_or_else(|| Err("not an address".into()))?;
    Ok((text, plan))
}

/// `nekoterm ssh ...`: everything after `ssh` describes one SSH tab.
fn parse_ssh(args: &mut impl Iterator<Item = String>) -> Result<ssh_view::SshArgs, String> {
    let mut out = ssh_view::SshArgs::default();
    while let Some(a) = args.next() {
        let mut value = |name: &str| args.next().ok_or_else(|| format!("{name} needs a value"));
        match a.as_str() {
            "--mosh" => out.transport = nekoterm_store::model::SshTransport::Mosh,
            "--et" => out.transport = nekoterm_store::model::SshTransport::EternalTerminal,
            "-p" => out.port = Some(value("-p")?.parse().map_err(|_| "bad port".to_string())?),
            "-l" => out.user = Some(value("-l")?),
            "-i" => out.identity_files.push(PathBuf::from(value("-i")?)),
            o if o.starts_with('-') => return Err(format!("unknown ssh option {o}")),
            t if out.target.is_empty() => out.target = t.to_string(),
            _ => return Err("only one host may be given".into()),
        }
    }
    if out.target.is_empty() {
        return Err("no host given".into());
    }
    Ok(out)
}

/// The command line as text. An argument that is not valid Unicode is refused: converted lossily
/// it would name a different file or folder than the one asked for.
fn args_as_text(args: impl Iterator<Item = std::ffi::OsString>) -> Result<Vec<String>, String> {
    args.enumerate()
        .map(|(i, a)| {
            a.into_string()
                .map_err(|_| format!("argument {} is not valid Unicode and was not used", i + 1))
        })
        .collect()
}

pub fn run() -> std::process::ExitCode {
    crash_report::install();
    alloc_tuning::tune();
    stats::mark_process_start();
    let mut selftest_dir: Option<PathBuf> = None;
    let mut initial: Vec<root::Initial> = Vec::new();
    let mut stream_texts: Vec<String> = Vec::new();
    let mut opens: Vec<deep_link::Open> = Vec::new();
    let mut new_window = false;
    let mut toggle_visor = false;
    // `std::env::args()` panics on an argument that is not valid Unicode (Explorer "Open in
    // NekoTerm here" on a folder name with an unpaired surrogate): refuse it with a message.
    let mut argv: Vec<String> = match args_as_text(std::env::args_os().skip(1)) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("nekoterm: {e}");
            return std::process::ExitCode::from(2);
        }
    };
    // macOS LaunchServices passes `-psn_0_...` when launching an app bundle.
    if cfg!(target_os = "macos") {
        argv.retain(|a| !a.starts_with("-psn_"));
    }
    // The older forms (`ssh`, `telnet`, `serial`, `--selftest`) keep their own parsing; every
    // other command line is the launcher form (`cli.rs`: a link, --bookmark, --connect, --help).
    let older = matches!(
        argv.first().map(String::as_str),
        Some("ssh" | "telnet" | "serial" | "--selftest")
    );
    if !older {
        match cli::parse(&argv) {
            Ok(cli::Cli::Help) => {
                print!("{}", cli::HELP);
                return std::process::ExitCode::SUCCESS;
            }
            Ok(cli::Cli::Version) => {
                println!("{}", cli::version_text());
                return std::process::ExitCode::SUCCESS;
            }
            Ok(cli::Cli::License) => {
                print!("{}{}", cli::LICENSE_TEXT, cli::LICENSE_POINTER);
                return std::process::ExitCode::SUCCESS;
            }
            Ok(cli::Cli::ThirdParty) => {
                print!("{}", cli::third_party_text());
                return std::process::ExitCode::SUCCESS;
            }
            Ok(cli::Cli::Mcp) => return mcp_server::run_stdio(),
            Ok(cli::Cli::Run {
                open,
                new_window: nw,
                toggle_visor: tv,
            }) => {
                opens.extend(open.map(resolve_open_dir));
                new_window = nw;
                toggle_visor = tv;
            }
            Err(e) => {
                eprintln!("nekoterm: {e}");
                return std::process::ExitCode::from(2);
            }
        }
    }
    if let Some(b) = update::hooks_banner() {
        eprintln!("nekoterm: {b}");
    }
    let mut args = argv.into_iter().filter(|_| older);
    while let Some(a) = args.next() {
        match a.as_str() {
            "ssh" => match parse_ssh(&mut args) {
                Ok(a) => initial.push(root::Initial::Ssh(a)),
                Err(e) => {
                    eprintln!("nekoterm: ssh: {e}");
                    usage();
                    return std::process::ExitCode::from(2);
                }
            },
            k @ ("telnet" | "serial") => match parse_stream(k, &mut args) {
                Ok((text, p)) => {
                    stream_texts.push(text);
                    initial.push(root::Initial::Stream(Box::new(p)));
                }
                Err(e) => {
                    eprintln!("nekoterm: {k}: {e}");
                    usage();
                    return std::process::ExitCode::from(2);
                }
            },
            "--selftest" => match args.next() {
                Some(d) => selftest_dir = Some(PathBuf::from(d)),
                None => {
                    usage();
                    return std::process::ExitCode::from(2);
                }
            },
            // Not reached for the launcher forms (they were parsed above); kept so the older
            // loop is complete on its own.
            other => {
                eprintln!("nekoterm: unknown argument {other}");
                usage();
                return std::process::ExitCode::from(2);
            }
        }
    }
    initial.extend(opens.iter().cloned().map(root::Initial::Open));

    // Saved secrets are bound to where a connection really goes, which ssh_config decides.
    nekoterm_store::secrets::set_destination_resolver(Some(std::sync::Arc::new(
        connect::resolved_destination,
    )));

    // One running instance per profile: a second launch hands its request over and exits instead
    // of opening the same database and vault. (The self-test uses its own throwaway profile.)
    let mut requests = None;
    let mut _guard = None;
    if selftest_dir.is_none() {
        let dir = nekoterm_store::default_data_dir();
        let ask = single_instance::Request {
            ssh: initial
                .iter()
                .filter_map(|i| match i {
                    root::Initial::Ssh(a) => {
                        let mut r = single_instance::SshReq::from(a);
                        // The running instance has another working directory: hand over absolute key paths.
                        r.identity_files = r
                            .identity_files
                            .iter()
                            .map(|p| std::path::absolute(p).unwrap_or_else(|_| p.clone()))
                            .collect();
                        Some(r)
                    }
                    root::Initial::Stream(_)
                    | root::Initial::Open(_)
                    | root::Initial::RestoredWindow(_) => None,
                })
                .collect(),
            stream: stream_texts,
            open: opens,
            new_window,
            toggle_visor,
        };
        match dir.map(|d| single_instance::acquire(&d, &ask)) {
            Ok(single_instance::Outcome::Primary(mut g)) => {
                requests = g.requests.take();
                _guard = Some(g);
            }
            Ok(single_instance::Outcome::HandedOver(note)) => {
                eprintln!(
                    "nekoterm: already running for this profile; the request was handed to that window."
                );
                if let Some(n) = note {
                    eprintln!("nekoterm: {n}");
                }
                return std::process::ExitCode::SUCCESS;
            }
            Ok(single_instance::Outcome::Refused(why)) => {
                eprintln!("nekoterm: {why}");
                return std::process::ExitCode::FAILURE;
            }
            Ok(single_instance::Outcome::Unguarded(why)) => {
                eprintln!("nekoterm: not guarding against a second instance: {why}")
            }
            Err(e) => eprintln!("nekoterm: not guarding against a second instance: {e}"),
        }
    }

    // Read the creation-only title bar preference and startup window bounds before `prefetch_store()`
    // spawns `"store-open"` so read-only lookups avoid SQLite lock contention with migrations/WAL setup.
    let custom_titlebar = ui::titlebar::read_startup_custom_titlebar();
    let startup_main_bounds = nekoterm_store::settings::peek_extra_str(main_bounds::KEY)
        .as_deref()
        .and_then(main_bounds::MainWindowBounds::parse);
    // The first window of a session that will be restored opens where that window was (each
    // window's place is in the session snapshot; the key above is only where a brand-new first
    // window opens).
    let startup_place = if initial.is_empty() && selftest_dir.is_none() {
        session_restore::startup_first_place()
    } else {
        None
    };

    // Open the store while gpui starts and the window is created (see `root::prefetch_store`).
    root::prefetch_store();
    // And the first local shell, unless a command-line request opens the first tab instead.
    if initial.is_empty() {
        root::prefetch_shell();
    }
    let failed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let failed_in = failed.clone();
    let (mut url_tx, mut url_rx) =
        futures::channel::mpsc::channel::<root::OpenUrlBatch>(root::MAX_OPEN_URL_BATCHES);
    let url_dropped = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let url_dropped_cb = url_dropped.clone();
    let gpui_app = Application::new();
    // macOS delivers `ssh://` and `telnet://` deep links via Apple Events (`application:openURLs:`)
    // rather than argv; buffer them through a bounded channel so URLs arriving during cold launch
    // or while running go through `Root::on_open_urls` and its confirmation queue.
    gpui_app.on_open_urls(move |urls| {
        match root::enqueue_open_url_batch(&mut url_tx, &url_dropped_cb, urls) {
            Ok(()) => {}
            Err(root::OpenUrlSendError::Full(count)) => {
                eprintln!(
                    "nekoterm: dropped an incoming open-URL batch ({count} link(s); queue full)"
                );
            }
            Err(root::OpenUrlSendError::Disconnected) => {
                eprintln!("nekoterm: open-URL channel disconnected; ignoring incoming URLs");
            }
        }
    });
    gpui_app.on_reopen(|cx| {
        cx.activate(true);
        if let Some(w) = window_hub::target_terminal_window(cx) {
            let _ = w.update(cx, |_, window, _| window.activate_window());
        } else {
            window_hub::open_new_window(Vec::new(), cx);
        }
    });
    gpui_app.run(move |cx| {
        window_hub::init_with_startup(
            custom_titlebar,
            startup_main_bounds,
            startup_place,
            selftest_dir.is_some(),
            cx,
        );
        let root = if toggle_visor && initial.is_empty() && selftest_dir.is_none() {
            window_hub::toggle_visor(cx)
        } else {
            window_hub::open_new_window(initial, cx)
        };
        let Some(root) = root else {
            failed_in.store(true, std::sync::atomic::Ordering::SeqCst);
            cx.quit();
            return;
        };
        // Each window's close button goes through `Root::request_close_window` (and closing the
        // last window or `Action::Quit` goes through `window_hub::request_app_quit`); this ends
        // the process once all windows are gone.
        cx.on_window_closed(|cx| {
            window_hub::prune_closed_windows(cx);
            if cx.windows().is_empty() && !window_hub::is_quitting(cx) {
                window_hub::quit_now_all(false, cx);
            }
        })
        .detach();
        cx.on_app_quit(|cx| {
            let store = cx.try_global::<app::Services>().map(|s| s.store().clone());
            cx.background_executor().spawn(async move {
                if let Some(s) = store {
                    let _ = s.close_gracefully();
                }
            })
        })
        .detach();
        cx.activate(true);
        {
            use futures::StreamExt;
            cx.spawn(async move |cx| {
                while let Some(batch) = url_rx.next().await {
                    let overflow = url_dropped.swap(0, std::sync::atomic::Ordering::AcqRel);
                    let res = cx.update(|cx| {
                        let target = window_hub::target_terminal_window(cx).or_else(|| {
                            window_hub::open_new_window(Vec::new(), cx).map(Into::into)
                        });
                        if let Some(handle) = target {
                            let _ = handle.update(cx, |view, window, cx| {
                                if let Ok(root) = view.downcast::<root::Root>() {
                                    root.update(cx, |root, cx| {
                                        root.on_open_urls(batch, overflow, window, cx)
                                    });
                                }
                            });
                        }
                    });
                    if res.is_err() {
                        break;
                    }
                }
            })
            .detach();
        }
        if let Some(mut rx) = requests {
            use futures::StreamExt;
            cx.spawn(async move |cx| {
                while let Some(req) = rx.next().await {
                    if cx.update(|cx| window_hub::handle_handoff(req, cx)).is_err() {
                        break;
                    }
                }
            })
            .detach();
        }
        if let Some(dir) = selftest_dir.clone() {
            let entity = root.entity(cx).ok();
            if let Some(entity) = entity {
                selftest::start(entity, dir, failed_in.clone(), cx);
            }
        }
    });
    root::discard_prefetched_shell();
    if failed.load(std::sync::atomic::Ordering::SeqCst) {
        std::process::ExitCode::FAILURE
    } else {
        std::process::ExitCode::SUCCESS
    }
}

/// Resolve a relative `--dir` against this process's working directory before putting it into
/// `initial` or `single_instance::Request` (a running instance may have another cwd).
fn resolve_open_dir(open: deep_link::Open) -> deep_link::Open {
    match open {
        deep_link::Open::Dir(raw) => {
            let resolved = std::path::absolute(&raw)
                .ok()
                .and_then(|p| p.into_os_string().into_string().ok())
                .map(|s| deep_link::normalize_dir_path(&s))
                .unwrap_or(raw);
            deep_link::Open::Dir(resolved)
        }
        other => other,
    }
}

#[cfg(test)]
mod main_dir_tests {
    #[test]
    fn the_ssh_command_takes_mosh_and_et() {
        use nekoterm_store::model::SshTransport;
        let parse = |a: &[&str]| super::parse_ssh(&mut a.iter().map(|s| s.to_string()));
        assert_eq!(parse(&["box"]).unwrap().transport, SshTransport::Ssh);
        assert_eq!(
            parse(&["--mosh", "box"]).unwrap().transport,
            SshTransport::Mosh
        );
        assert_eq!(
            parse(&["box", "--et"]).unwrap().transport,
            SshTransport::EternalTerminal
        );
    }
    use super::resolve_open_dir;
    use crate::deep_link::Open;

    #[test]
    fn relative_dir_resolves_against_current_dir_and_normalizes_trailing_dot() {
        let cwd = std::env::current_dir().expect("cwd");
        let Open::Dir(got) = resolve_open_dir(Open::Dir(".".into())) else {
            panic!("expected Open::Dir");
        };
        assert_eq!(std::path::Path::new(&got), cwd.as_path());
        assert!(std::path::Path::new(&got).is_absolute());

        let Open::Dir(sub) = resolve_open_dir(Open::Dir("sub/.".into())) else {
            panic!("expected Open::Dir");
        };
        assert_eq!(std::path::Path::new(&sub), cwd.join("sub").as_path());
    }
}
