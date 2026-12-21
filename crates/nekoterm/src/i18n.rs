//! Lightweight, compile-time-keyed translations and locale resolution (`ui.locale`).
//!
//! `t(locale, Msg::...) -> &'static str` resolves `Locale::Auto` via the OS locale
//! (`nekoterm_core::platform::system_locale`) and falls back to English for any key not yet
//! translated in a target locale.

use nekoterm_store::settings::AppSettings;

/// Settings key in `AppSettings::extra`.
pub const SETTING_KEY: &str = "ui.locale";

/// Supported interface locales (plus `Auto` which resolves from the OS).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Locale {
    #[default]
    Auto,
    En,
    Ja,
    ZhCn,
    Es,
}

impl Locale {
    pub const ALL: &'static [Locale] = &[
        Locale::Auto,
        Locale::En,
        Locale::Ja,
        Locale::ZhCn,
        Locale::Es,
    ];

    pub fn from_setting(val: Option<&str>) -> Locale {
        match val.map(str::trim) {
            None | Some("") | Some("auto") => Locale::Auto,
            Some("en") => Locale::En,
            Some("ja") => Locale::Ja,
            Some("zh-CN") | Some("zh_CN") | Some("zh-cn") => Locale::ZhCn,
            Some("es") => Locale::Es,
            Some(_) => Locale::Auto,
        }
    }

    pub fn as_setting_str(self) -> &'static str {
        match self {
            Locale::Auto => "auto",
            Locale::En => "en",
            Locale::Ja => "ja",
            Locale::ZhCn => "zh-CN",
            Locale::Es => "es",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Locale::Auto => "Automatic",
            Locale::En => "English",
            Locale::Ja => "日本語 (Japanese)",
            Locale::ZhCn => "Chinese (English only)",
            Locale::Es => "Spanish (English only)",
        }
    }

    /// Resolve `Auto` to a concrete display locale using the OS environment/locale.
    pub fn resolve(self) -> Locale {
        match self {
            Locale::Auto => resolve_auto_locale(),
            other => other,
        }
    }
}

/// Read the active locale from `AppSettings` (unresolved `Auto` resolves on `t` or `.resolve()`).
pub fn from_settings(s: &AppSettings) -> Locale {
    Locale::from_setting(s.extra.get(SETTING_KEY).and_then(|v| v.as_str()))
}

/// Parse a POSIX (`ja_JP.UTF-8`) or BCP-47 (`ja-JP`, `zh-Hans-CN`) locale tag.
pub fn parse_locale_tag(tag: &str) -> Locale {
    let base = tag
        .trim()
        .split(['.', '@'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if base.is_empty() || base == "c" || base == "posix" {
        return Locale::En;
    }
    let primary = base.split(['_', '-']).next().unwrap_or("");
    match primary {
        "ja" => Locale::Ja,
        "zh" => Locale::ZhCn,
        "es" => Locale::Es,
        "en" => Locale::En,
        _ => Locale::En,
    }
}

/// Resolve the OS locale into a concrete [`Locale`] (cached in a `OnceLock` so `Locale::Auto`
/// requires zero allocations or OS queries per frame).
pub fn resolve_auto_locale() -> Locale {
    static SYSTEM_LOCALE: std::sync::OnceLock<Locale> = std::sync::OnceLock::new();
    *SYSTEM_LOCALE.get_or_init(|| {
        nekoterm_core::platform::system_locale()
            .map(|tag| parse_locale_tag(&tag))
            .unwrap_or(Locale::En)
    })
}

/// Declares every UI message once, as `Variant => ("English", "Japanese")`, and generates the
/// [`Msg`] enum, `Msg::ALL` (test builds) and the per-locale lookups `en` and `ja`.
macro_rules! messages {
    ($($v:ident => ($en:expr, $ja:expr),)*) => {
        /// Compile-time-checked UI message keys.
        #[allow(dead_code)]
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum Msg {
            $($v,)*
        }

        #[cfg(test)]
        impl Msg {
            /// Every `Msg` variant, for exhaustiveness tests.
            pub const ALL: &'static [Msg] = &[$(Msg::$v,)*];
        }

        fn en(msg: Msg) -> &'static str {
            match msg {
                $(Msg::$v => $en,)*
            }
        }

        fn ja(msg: Msg) -> &'static str {
            match msg {
                $(Msg::$v => $ja,)*
            }
        }
    };
}

messages! {
    SettingsTitle => ("Settings", "設定"),
    SecAppearance => ("Appearance", "外観"),
    SecBackground => ("Background", "背景"),
    SecTerminal => ("Terminal", "ターミナル"),
    SecShell => ("Shell", "シェル"),
    SecWindow => ("Window", "ウィンドウ"),
    SecConnections => ("Connections", "接続"),
    SecKeybindings => ("Keybindings", "キーバインド"),
    SecQuickCommands => ("Quick commands", "クイックコマンド"),
    SecProfiles => ("Profiles", "プロファイル"),
    SecLogging => ("Logging", "ログ"),
    SecSecrets => ("Security", "セキュリティ"),
    SecUpdates => ("Updates and sync", "更新と同期"),
    SecAi => ("AI assistant", "AI アシスタント"),
    LanguageTitle => ("Language", "言語"),
    LanguageHint => ("Interface language. Automatic follows your system locale (Japanese covers core labels; Chinese and Spanish currently show English)", "表示言語を設定します（自動はシステムロケールに従います）。日本語は主要ラベルに対応し、中国語とスペイン語は現在英語で表示されます"),
    ConfirmOnClose => ("Ask before closing tabs, panes or windows with running sessions", "実行中のセッションがあるタブ・ペイン・ウィンドウを閉じる前に確認する"),
    ShowTabNumbers => ("Show tab numbers (Ctrl+Alt+1 to 9 switch to a tab)", "タブ番号を表示する（Ctrl+Alt+1〜9で切り替え）"),
    ShowTabActivity => ("Show activity on background tabs", "バックグラウンドタブのアクティビティを表示する"),
    UpdatesSection => ("Updates", "アップデート"),
    CheckUpdates => ("Check for updates automatically", "アップデートを自動的に確認する"),
    ReopenTabsAfterUpdate => ("Bring my tabs back after an update", "アップデート後にタブを復元する"),
    UpdateChannel => ("Update channel", "アップデートチャンネル"),
    AboutApp => ("About NekoTerm", "NekoTerm について"),
    ReportProblem => ("Report a problem", "問題を報告"),
    HistorySection => ("History", "履歴"),
    HistoryEnabled => ("Remember connections and quick-connect entries", "接続とクイック接続の履歴を記録する"),
    ConnectionsKept => ("Connections kept", "保持する接続数"),
    QuickConnectKept => ("Quick-connect entries kept", "保持するクイック接続数"),
    ClearConnHistory => ("Clear connection history", "接続履歴を消去"),
    ClearQuickHistory => ("Clear quick-connect history", "クイック接続履歴を消去"),
    FontSection => ("Font", "フォント"),
    FontFamily => ("Font family", "フォントファミリー"),
    FontSize => ("Font size", "フォントサイズ"),
    AppearanceSection => ("Appearance", "外観"),
    ThemeLabel => ("Theme", "テーマ"),
    CursorLabel => ("Cursor", "カーソル"),
    CursorBlink => ("Blinking cursor", "カーソルを点滅させる"),
    BehaviourSection => ("Behaviour", "動作"),
    ScrollbackLines => ("Scrollback lines", "スクロールバック行数"),
    CopyOnSelect => ("Copy selection to the clipboard automatically", "選択したテキストを自動的にコピーする"),
    PasteConfirm => ("Ask before pasting several lines", "複数行の貼り付け前に確認する"),
    RightClick => ("Right-click", "右クリック"),
    ShellIntegrationSection => ("Shell integration", "シェル統合"),
    NewInCwd => ("New tab and split open in the pane's working directory", "新しいタブと分割を現在の作業ディレクトリで開く"),
    TriggersLabel => ("Highlights & triggers", "ハイライトとトリガー"),
    TriggersHint => ("Highlight matching terminal output and raise notifications or bell alerts", "出力パターンに一致する行を強調表示し、通知やベルを発火します"),
    TriggersManageBtn => ("Highlights & triggers...", "ハイライトとトリガー..."),
    SshResourceBarLabel => ("Show SSH server resource bar", "SSHサーバーのリソースバーを表示"),
    SshResourceBarHint => ("Polls /proc every 5s on live Linux SSH shells (off for Private tabs and Files)", "Linux SSHシェルで5秒ごとに /proc を取得（PrivateタブとFilesでは無効）"),
    LocalShellSection => ("Local shell (this computer only)", "ローカルシェル（このマシン専用）"),
    ShellLabel => ("Shell", "シェル"),
    ShellArgsLabel => ("Shell arguments", "シェル引数"),
    SshKeysSection => ("SSH keys", "SSH鍵"),
    GenerateSshKeyBtn => ("Generate SSH key...", "SSH鍵を生成..."),
    ViewSshKeysLabel => ("SSH keys on this computer", "このコンピュータのSSH鍵"),
    ViewSshKeysHint => ("Key files and agent keys, with fingerprints", "鍵ファイルとエージェントの鍵（フィンガープリント付き）"),
    ViewSshKeysBtn => ("View keys...", "鍵を表示..."),
    NewLocalTab => ("New local tab", "新しいローカルタブ"),
    CloseTab => ("Close tab", "タブを閉じる"),
    QuickConnect => ("Quick connect", "クイック接続"),
    CommandPalette => ("Command palette", "コマンドパレット"),
    ContainersTitle => ("Containers (Docker / Kubernetes)", "コンテナ (Docker / Kubernetes)"),
    HostDiscoveryTitle => ("Discover Hosts (Tailscale / Cloud / VMs)", "ホスト検出 (Tailscale / クラウド / VM)"),
    TriggersTitle => ("Highlights & Triggers", "ハイライトとトリガー"),
    KeygenTitle => ("Generate SSH Key", "SSH鍵の生成"),
    BtnClose => ("Close", "閉じる"),
    BtnCancel => ("Cancel", "キャンセル"),
    BtnSave => ("Save", "保存"),
    BtnApply => ("Apply", "適用"),
    BtnAdd => ("Add", "追加"),
    BtnEdit => ("Edit", "編集"),
    BtnDelete => ("Delete", "削除"),
    BtnRefresh => ("Refresh", "更新"),
    BtnCopy => ("Copy", "コピー"),
}

/// Look up a translated string for `locale`, falling back to English for untranslated locales.
pub fn t(locale: Locale, msg: Msg) -> &'static str {
    let resolved = locale.resolve();
    match resolved {
        Locale::Ja => ja(msg),
        Locale::En | Locale::ZhCn | Locale::Es | Locale::Auto => en(msg),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn parses_system_locale_tags_and_falls_back_to_english() {
        assert_eq!(parse_locale_tag("ja_JP.UTF-8"), Locale::Ja);
        assert_eq!(parse_locale_tag("ja-JP"), Locale::Ja);
        assert_eq!(parse_locale_tag("ja"), Locale::Ja);
        assert_eq!(parse_locale_tag("zh_CN.UTF-8"), Locale::ZhCn);
        assert_eq!(parse_locale_tag("zh-Hans-CN"), Locale::ZhCn);
        assert_eq!(parse_locale_tag("es_ES.UTF-8"), Locale::Es);
        assert_eq!(parse_locale_tag("en_US.UTF-8"), Locale::En);
        assert_eq!(parse_locale_tag("C"), Locale::En);
        assert_eq!(parse_locale_tag("POSIX"), Locale::En);
        assert_eq!(parse_locale_tag("fr_FR.UTF-8"), Locale::En);
        assert_eq!(parse_locale_tag(""), Locale::En);
    }

    #[test]
    fn setting_round_trip_and_fallback_behavior() {
        for loc in Locale::ALL {
            assert_eq!(Locale::from_setting(Some(loc.as_setting_str())), *loc);
        }
        assert_eq!(Locale::from_setting(None), Locale::Auto);
        assert_eq!(Locale::from_setting(Some("unknown")), Locale::Auto);

        // Untranslated locales cleanly fall back to English strings.
        for msg in Msg::ALL {
            let en_s = t(Locale::En, *msg);
            assert!(!en_s.is_empty());
            assert_eq!(t(Locale::ZhCn, *msg), en_s);
            assert_eq!(t(Locale::Es, *msg), en_s);
            let ja_s = t(Locale::Ja, *msg);
            assert!(!ja_s.is_empty());
        }
    }

    #[test]
    fn locale_coverage_and_labels_are_honest() {
        // Every Msg variant in `ja()` is non-empty and `Ja` translates the set rather than
        // silently mirroring English everywhere.
        let mut ja_translated = 0usize;
        for msg in Msg::ALL {
            let en_s = en(*msg);
            let ja_s = ja(*msg);
            assert!(!en_s.is_empty(), "empty En string for {msg:?}");
            assert!(!ja_s.is_empty(), "empty Ja string for {msg:?}");
            if ja_s != en_s {
                ja_translated += 1;
            }
        }
        assert!(
            ja_translated >= Msg::ALL.len() - 2,
            "expected Ja to translate nearly all Msg keys, got {ja_translated}/{}",
            Msg::ALL.len()
        );

        // Fallback-only locales must honestly indicate English-only output in their label
        // and LanguageHint must match that status.
        assert!(Locale::ZhCn.label().contains("English"));
        assert!(Locale::Es.label().contains("English"));
        assert!(t(Locale::En, Msg::LanguageHint).contains("Chinese and Spanish"));
        assert!(t(Locale::Ja, Msg::LanguageHint).contains("英語"));
    }

    #[test]
    fn msg_all_covers_every_variant_without_duplicates() {
        let mut seen = HashSet::new();
        for msg in Msg::ALL {
            assert!(seen.insert(*msg), "duplicate Msg variant: {msg:?}");
        }
        // Exhaustive match ensures `Msg::ALL` stays complete if a variant is added.
        let check_all = |m: Msg| match m {
            Msg::SettingsTitle
            | Msg::SecAppearance
            | Msg::SecBackground
            | Msg::SecTerminal
            | Msg::SecShell
            | Msg::SecWindow
            | Msg::SecConnections
            | Msg::SecKeybindings
            | Msg::SecQuickCommands
            | Msg::SecProfiles
            | Msg::SecLogging
            | Msg::SecSecrets
            | Msg::SecUpdates
            | Msg::SecAi
            | Msg::LanguageTitle
            | Msg::LanguageHint
            | Msg::ConfirmOnClose
            | Msg::ShowTabNumbers
            | Msg::ShowTabActivity
            | Msg::UpdatesSection
            | Msg::CheckUpdates
            | Msg::ReopenTabsAfterUpdate
            | Msg::UpdateChannel
            | Msg::AboutApp
            | Msg::ReportProblem
            | Msg::HistorySection
            | Msg::HistoryEnabled
            | Msg::ConnectionsKept
            | Msg::QuickConnectKept
            | Msg::ClearConnHistory
            | Msg::ClearQuickHistory
            | Msg::FontSection
            | Msg::FontFamily
            | Msg::FontSize
            | Msg::AppearanceSection
            | Msg::ThemeLabel
            | Msg::CursorLabel
            | Msg::CursorBlink
            | Msg::BehaviourSection
            | Msg::ScrollbackLines
            | Msg::CopyOnSelect
            | Msg::PasteConfirm
            | Msg::RightClick
            | Msg::ShellIntegrationSection
            | Msg::NewInCwd
            | Msg::TriggersLabel
            | Msg::TriggersHint
            | Msg::TriggersManageBtn
            | Msg::SshResourceBarLabel
            | Msg::SshResourceBarHint
            | Msg::LocalShellSection
            | Msg::ShellLabel
            | Msg::ShellArgsLabel
            | Msg::SshKeysSection
            | Msg::GenerateSshKeyBtn
            | Msg::ViewSshKeysLabel
            | Msg::ViewSshKeysHint
            | Msg::ViewSshKeysBtn
            | Msg::NewLocalTab
            | Msg::CloseTab
            | Msg::QuickConnect
            | Msg::CommandPalette
            | Msg::ContainersTitle
            | Msg::HostDiscoveryTitle
            | Msg::TriggersTitle
            | Msg::KeygenTitle
            | Msg::BtnClose
            | Msg::BtnCancel
            | Msg::BtnSave
            | Msg::BtnApply
            | Msg::BtnAdd
            | Msg::BtnEdit
            | Msg::BtnDelete
            | Msg::BtnRefresh
            | Msg::BtnCopy => {}
        };
        for m in Msg::ALL {
            check_all(*m);
        }
        assert_eq!(Msg::ALL.len(), 75);
    }
}
