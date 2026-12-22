//! The release document: parsed strictly into the few fields used, then turned into an [`Offer`]
//! or "no update". Everything in it is the server's word: the tag and the sizes are only checked,
//! the title and notes are bounded and written out as plain text ([`super::text`]), and the file to
//! download is chosen by the exact name this app expects for this system and version, never by
//! position and never by anything in the notes.

use super::MAX_DOWNLOAD_BYTES;
use super::MAX_SIGNATURE_BYTES;
use super::config::Config;
use super::error::{UpdateError, short};
use super::text;
use super::version::Version;
use serde::Deserialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Os {
    Windows,
    Linux,
    MacOs,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arch {
    X64,
    Arm64,
    Other,
}

/// The system this build runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    pub os: Os,
    pub arch: Arch,
}

impl Target {
    pub fn current() -> Target {
        let os = if cfg!(windows) {
            Os::Windows
        } else if cfg!(target_os = "macos") {
            Os::MacOs
        } else if cfg!(target_os = "linux") {
            Os::Linux
        } else {
            Os::Other
        };
        let arch = if cfg!(target_arch = "aarch64") {
            Arch::Arm64
        } else if cfg!(target_arch = "x86_64") {
            Arch::X64
        } else {
            Arch::Other
        };
        Target { os, arch }
    }

    /// The exact file name of the installer/package of `version` for this system, or `None` when
    /// this OS or CPU architecture has no release asset (`Os::Other` or `Arch::Other`).
    ///
    /// * Windows: `NekoTerm-Setup-<version>-<arch>.exe` (`arm64` / `x64`)
    /// * macOS: `NekoTerm-<version>-macos-<arch>.dmg` (`arm64` / `x64`)
    /// * Linux: `NekoTerm-<version>-linux-<arch>.tar.gz` (`x64` / `arm64`)
    pub fn installer_name(&self, version: &Version) -> Option<String> {
        match (self.os, self.arch) {
            (Os::Windows, Arch::Arm64) => Some(format!("NekoTerm-Setup-{version}-arm64.exe")),
            (Os::Windows, Arch::X64) => Some(format!("NekoTerm-Setup-{version}-x64.exe")),
            (Os::MacOs, Arch::Arm64) => Some(format!("NekoTerm-{version}-macos-arm64.dmg")),
            (Os::MacOs, Arch::X64) => Some(format!("NekoTerm-{version}-macos-x64.dmg")),
            (Os::Linux, Arch::X64) => Some(format!("NekoTerm-{version}-linux-x64.tar.gz")),
            (Os::Linux, Arch::Arm64) => Some(format!("NekoTerm-{version}-linux-arm64.tar.gz")),
            _ => None,
        }
    }
}

/// The installer file and its signature, as the release lists them (already checked).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Installer {
    pub name: String,
    pub url: String,
    /// Declared size in bytes, `1..=MAX_DOWNLOAD_BYTES`. The download must be exactly this long.
    pub size: u64,
    pub signature_url: String,
    pub signature_size: u64,
}

/// A newer release this system could be told about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    pub version: Version,
    /// One line, bounded, control and bidi characters written out.
    pub title: String,
    /// Plain multi-line text, bounded, control and bidi characters written out.
    pub notes: String,
    /// `None` only on a system that has no package name at all (`Os::Other` / `Arch::Other`): the
    /// user is told a new version exists and where to get it. On a supported system a release
    /// without a usable installer is not offered ([`NoUpdate::NoPackage`]).
    pub installer: Option<Installer>,
}

/// Why a document is not an update (this is not an error).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoUpdate {
    /// The newest release is the running version.
    Same,
    /// The newest release is older than the running version (never a downgrade).
    Older,
    Draft,
    /// Release-candidate channel, automatic check: every newer version in the list is the one the
    /// person chose to skip.
    Skipped,
    /// Stable channel only: marked a prerelease, or a release candidate by its tag
    /// (`vX.Y.Z-rc.N`): never offered there.
    Prerelease,
    /// The tag is not `vX.Y.Z` or `vX.Y.Z-rc.N`.
    UnrecognisedTag,
    /// The lookup answered `404`: the repository has no published release (GitHub says the same when
    /// only prereleases or drafts exist).
    NoRelease,
    /// A newer release exists, but it has no usable installer for this computer yet (for example
    /// Linux files not uploaded yet, or no macOS package at all). Only for a supported system: one
    /// without any package name still gets an offer with no installer.
    NoPackage,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckOutcome {
    NoUpdate(NoUpdate),
    Available(Offer),
}

#[derive(Deserialize)]
struct RawRelease {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<RawAsset>,
}

#[derive(Deserialize)]
struct RawAsset {
    name: String,
    size: u64,
    browser_download_url: String,
}

/// Turn the API's answer into an outcome. `body` is at most [`super::MAX_API_BYTES`] already.
pub(crate) fn parse_release(
    body: &[u8],
    current: &Version,
    target: Target,
    cfg: &Config,
) -> Result<CheckOutcome, UpdateError> {
    let raw: RawRelease = serde_json::from_slice(body)
        .map_err(|e| UpdateError::BadResponse(short(&format!("not a release document: {e}"))))?;
    if raw.draft {
        return Ok(CheckOutcome::NoUpdate(NoUpdate::Draft));
    }
    if raw.prerelease {
        return Ok(CheckOutcome::NoUpdate(NoUpdate::Prerelease));
    }
    let Some(version) = Version::parse_tag(&raw.tag_name) else {
        return Ok(CheckOutcome::NoUpdate(NoUpdate::UnrecognisedTag));
    };
    // On the stable channel a release candidate is never offered, whatever the document says about
    // "prerelease": the lookup is "the latest release", which GitHub keeps to final releases, and
    // this is the second line.
    if version.is_rc() {
        return Ok(CheckOutcome::NoUpdate(NoUpdate::Prerelease));
    }
    if version == *current {
        return Ok(CheckOutcome::NoUpdate(NoUpdate::Same));
    }
    if version < *current {
        return Ok(CheckOutcome::NoUpdate(NoUpdate::Older));
    }
    Ok(match make_offer(raw, version, target, cfg) {
        Some(offer) => CheckOutcome::Available(offer),
        None => CheckOutcome::NoUpdate(NoUpdate::NoPackage),
    })
}

/// Turn the API's answer for the release list (the release-candidate channel) into an outcome.
/// `body` is at most [`super::MAX_API_LIST_BYTES`] already.
/// The list is decoded entry by entry: an entry that does not have the expected shape is skipped,
/// like a draft or a tag that is not strictly `vX.Y.Z` or `vX.Y.Z-rc.N` (the `prerelease` flag is
/// not looked at: GitHub sets it on every candidate). Only a body that is not a JSON array is an
/// error. The highest version above `current` that is not `skipped` is the offer, a candidate or a
/// final release; nothing at or below `current` ever is. When several entries carry the same tag,
/// the one with a usable installer for this system is preferred. On a supported system a newer
/// entry without a usable installer is passed over like a skipped one, so a lower version that has
/// one can still be offered. When nothing is offered the answer is, in this order: `Skipped` (a
/// skipped version was passed over), `NoPackage` (a newer version without a package was), `Same`,
/// `Older`, `UnrecognisedTag`; a skip is checked first, so the person's own choice is reported
/// rather than a missing package.
pub(crate) fn parse_release_list(
    body: &[u8],
    current: &Version,
    skipped: Option<Version>,
    target: Target,
    cfg: &Config,
) -> Result<CheckOutcome, UpdateError> {
    let list: Vec<serde_json::Value> = serde_json::from_slice(body)
        .map_err(|e| UpdateError::BadResponse(short(&format!("not a release list: {e}"))))?;
    if list.is_empty() {
        return Ok(CheckOutcome::NoUpdate(NoUpdate::NoRelease));
    }
    let mut best: Option<(Version, RawRelease)> = None;
    let mut seen_same = false;
    let mut seen_any = false;
    let mut seen_skipped = false;
    let mut seen_no_package = false;
    for item in list {
        let Ok(raw) = serde_json::from_value::<RawRelease>(item) else {
            continue;
        };
        if raw.draft {
            continue;
        }
        let Some(version) = Version::parse_tag(&raw.tag_name) else {
            continue;
        };
        seen_any = true;
        if version == *current {
            seen_same = true;
        }
        if version <= *current {
            continue;
        }
        if skipped == Some(version) {
            seen_skipped = true;
            continue;
        }
        if !offerable(&raw.assets, &version, target, cfg) {
            seen_no_package = true;
            continue;
        }
        let better = match &best {
            None => true,
            Some((b, held)) => {
                version > *b
                    || (version == *b
                        && choose_installer(&held.assets, b, target, cfg).is_none()
                        && choose_installer(&raw.assets, &version, target, cfg).is_some())
            }
        };
        if better {
            best = Some((version, raw));
        }
    }
    Ok(match best {
        Some((version, raw)) => match make_offer(raw, version, target, cfg) {
            Some(offer) => CheckOutcome::Available(offer),
            None => CheckOutcome::NoUpdate(NoUpdate::NoPackage),
        },
        None if seen_skipped => CheckOutcome::NoUpdate(NoUpdate::Skipped),
        None if seen_no_package => CheckOutcome::NoUpdate(NoUpdate::NoPackage),
        None if seen_same => CheckOutcome::NoUpdate(NoUpdate::Same),
        None if seen_any => CheckOutcome::NoUpdate(NoUpdate::Older),
        None => CheckOutcome::NoUpdate(NoUpdate::UnrecognisedTag),
    })
}

/// Whether a release is worth offering on this system: it has a usable installer, or the system
/// has no package name at all (`Os::Other` / `Arch::Other`), where the person is only told that a
/// new version exists and where to get it.
fn offerable(assets: &[RawAsset], version: &Version, target: Target, cfg: &Config) -> bool {
    target.installer_name(version).is_none()
        || choose_installer(assets, version, target, cfg).is_some()
}

/// The offer for a chosen release: the same for both channels (asset names come from the tag).
/// `None` when this system has packages but the release has no usable one for it.
fn make_offer(raw: RawRelease, version: Version, target: Target, cfg: &Config) -> Option<Offer> {
    if !offerable(&raw.assets, &version, target, cfg) {
        return None;
    }
    let installer = choose_installer(&raw.assets, &version, target, cfg);
    let title = text::title(raw.name.as_deref().unwrap_or(""), text::TITLE_MAX);
    let notes = text::notes(raw.body.as_deref().unwrap_or(""));
    Some(Offer {
        version,
        title,
        notes,
        installer,
    })
}

/// The one asset with exactly the expected name (and its `.minisig`), at exactly the expected
/// address, with a sane declared size. Anything else gives `None`: two assets of one name, a
/// different address, a size of zero or over the cap.
fn choose_installer(
    assets: &[RawAsset],
    version: &Version,
    target: Target,
    cfg: &Config,
) -> Option<Installer> {
    let name = target.installer_name(version)?;
    let sig_name = format!("{name}.minisig");
    let tag = version.tag();
    let one = |wanted: &str| -> Option<&RawAsset> {
        let mut it = assets.iter().filter(|a| a.name == wanted);
        let first = it.next()?;
        it.next().is_none().then_some(first)
    };
    let file = one(&name)?;
    let sig = one(&sig_name)?;
    if file.browser_download_url != cfg.asset_url(&tag, &name)
        || sig.browser_download_url != cfg.asset_url(&tag, &sig_name)
    {
        return None;
    }
    if file.size == 0 || file.size > MAX_DOWNLOAD_BYTES {
        return None;
    }
    if sig.size == 0 || sig.size > MAX_SIGNATURE_BYTES {
        return None;
    }
    Some(Installer {
        name,
        url: file.browser_download_url.clone(),
        size: file.size,
        signature_url: sig.browser_download_url.clone(),
        signature_size: sig.size,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(arch: Arch) -> Target {
        Target {
            os: Os::Windows,
            arch,
        }
    }

    fn mac(arch: Arch) -> Target {
        Target {
            os: Os::MacOs,
            arch,
        }
    }

    fn linux(arch: Arch) -> Target {
        Target {
            os: Os::Linux,
            arch,
        }
    }

    fn cfg() -> Config {
        Config::production()
    }

    fn v(a: u32, b: u32, c: u32) -> Version {
        Version::new(a, b, c)
    }

    fn release(tag: &str, draft: bool, pre: bool, assets: &str) -> String {
        format!(
            r#"{{"tag_name":"{tag}","draft":{draft},"prerelease":{pre},"name":"N","body":"B","assets":[{assets}],"extra":{{"x":[1,2]}}}}"#
        )
    }

    fn asset(name: &str, size: u64, tag: &str) -> String {
        format!(
            r#"{{"name":"{name}","size":{size},"browser_download_url":"https://github.com/nekoguntai-castle/nekoterm/releases/download/{tag}/{name}","id":1}}"#
        )
    }

    fn both(tag: &str, arch: &str) -> String {
        let n = format!("NekoTerm-Setup-{}-{arch}.exe", &tag[1..]);
        format!(
            "{},{}",
            asset(&n, 1000, tag),
            asset(&format!("{n}.minisig"), 300, tag)
        )
    }

    fn parse(json: &str, cur: Version, t: Target) -> Result<CheckOutcome, UpdateError> {
        parse_release(json.as_bytes(), &cur, t, &cfg())
    }

    #[test]
    fn installer_names_match_all_supported_desktop_platforms() {
        assert_eq!(
            win(Arch::Arm64).installer_name(&v(1, 2, 3)).as_deref(),
            Some("NekoTerm-Setup-1.2.3-arm64.exe")
        );
        assert_eq!(
            win(Arch::X64).installer_name(&v(1, 2, 3)).as_deref(),
            Some("NekoTerm-Setup-1.2.3-x64.exe")
        );
        assert_eq!(
            mac(Arch::Arm64).installer_name(&v(1, 2, 3)).as_deref(),
            Some("NekoTerm-1.2.3-macos-arm64.dmg")
        );
        assert_eq!(
            mac(Arch::X64).installer_name(&v(1, 2, 3)).as_deref(),
            Some("NekoTerm-1.2.3-macos-x64.dmg")
        );
        assert_eq!(
            linux(Arch::X64).installer_name(&v(1, 2, 3)).as_deref(),
            Some("NekoTerm-1.2.3-linux-x64.tar.gz")
        );
        assert_eq!(
            linux(Arch::Arm64).installer_name(&v(1, 2, 3)).as_deref(),
            Some("NekoTerm-1.2.3-linux-arm64.tar.gz")
        );
        assert_eq!(
            Target {
                os: Os::Other,
                arch: Arch::X64,
            }
            .installer_name(&v(1, 2, 3)),
            None
        );
        assert_eq!(
            Target {
                os: Os::Linux,
                arch: Arch::Other,
            }
            .installer_name(&v(1, 2, 3)),
            None
        );
    }

    #[test]
    fn macos_and_linux_releases_select_their_signed_assets() {
        let tag = "v0.2.0";
        let assets = [
            asset("NekoTerm-0.2.0-macos-arm64.dmg", 2000, tag),
            asset("NekoTerm-0.2.0-macos-arm64.dmg.minisig", 300, tag),
            asset("NekoTerm-0.2.0-linux-x64.tar.gz", 3000, tag),
            asset("NekoTerm-0.2.0-linux-x64.tar.gz.minisig", 300, tag),
        ]
        .join(",");
        let j = release(tag, false, false, &assets);

        let CheckOutcome::Available(m) = parse(&j, v(0, 1, 0), mac(Arch::Arm64)).unwrap() else {
            panic!("macos not offered");
        };
        let mi = m.installer.unwrap();
        assert_eq!(mi.name, "NekoTerm-0.2.0-macos-arm64.dmg");
        assert_eq!(
            mi.signature_url,
            "https://github.com/nekoguntai-castle/nekoterm/releases/download/v0.2.0/NekoTerm-0.2.0-macos-arm64.dmg.minisig"
        );

        let CheckOutcome::Available(l) = parse(&j, v(0, 1, 0), linux(Arch::X64)).unwrap() else {
            panic!("linux not offered");
        };
        let li = l.installer.unwrap();
        assert_eq!(li.name, "NekoTerm-0.2.0-linux-x64.tar.gz");
        assert_eq!(
            li.signature_url,
            "https://github.com/nekoguntai-castle/nekoterm/releases/download/v0.2.0/NekoTerm-0.2.0-linux-x64.tar.gz.minisig"
        );

        // An architecture the release does not list is not offered anything.
        assert_eq!(
            parse(&j, v(0, 1, 0), linux(Arch::Arm64)).unwrap(),
            CheckOutcome::NoUpdate(NoUpdate::NoPackage)
        );
    }

    #[test]
    fn a_newer_release_without_this_systems_package_is_no_update_on_every_supported_system() {
        // A release that only carries a Windows x64 installer.
        let j = release("v0.2.0", false, false, &both("v0.2.0", "x64"));
        for t in [
            win(Arch::Arm64),
            mac(Arch::Arm64),
            mac(Arch::X64),
            linux(Arch::X64),
            linux(Arch::Arm64),
        ] {
            assert_eq!(
                parse(&j, v(0, 1, 0), t).unwrap(),
                CheckOutcome::NoUpdate(NoUpdate::NoPackage),
                "{t:?}"
            );
        }
        // No assets at all (published, files not uploaded yet).
        let bare = release("v0.2.0", false, false, "");
        assert_eq!(
            parse(&bare, v(0, 1, 0), mac(Arch::Arm64)).unwrap(),
            CheckOutcome::NoUpdate(NoUpdate::NoPackage)
        );
        // The running version or an older one is still reported as such.
        assert_eq!(
            parse(&bare, v(0, 2, 0), linux(Arch::X64)).unwrap(),
            CheckOutcome::NoUpdate(NoUpdate::Same)
        );
    }

    #[test]
    fn an_unsupported_system_is_still_told_about_a_newer_release() {
        let j = release("v0.2.0", false, false, "");
        for t in [
            Target {
                os: Os::Other,
                arch: Arch::X64,
            },
            Target {
                os: Os::Linux,
                arch: Arch::Other,
            },
        ] {
            let CheckOutcome::Available(o) = parse(&j, v(0, 1, 0), t).unwrap() else {
                panic!("{t:?} not told");
            };
            assert_eq!(o.version, v(0, 2, 0));
            assert!(o.installer.is_none());
        }
        // Same on the release-candidate channel.
        let body = format!("[{}]", release("v0.2.0", false, false, ""));
        let t = Target {
            os: Os::Other,
            arch: Arch::Other,
        };
        let CheckOutcome::Available(o) =
            parse_release_list(body.as_bytes(), &v(0, 1, 0), None, t, &cfg()).unwrap()
        else {
            panic!("not told on the list");
        };
        assert!(o.installer.is_none());
    }

    #[test]
    fn the_list_skips_entries_without_a_package_and_offers_a_lower_one_that_has_it() {
        let rc3 = doc("v0.1.0-rc.3", &both("v0.1.0-rc.3", "arm64"));
        let rc4 = doc("v0.1.0-rc.4", ""); // newest, files not uploaded
        let CheckOutcome::Available(o) =
            list_with(&[rc4.clone(), rc3], rc(0, 1, 0, 1), None).unwrap()
        else {
            panic!("rc.3 not offered");
        };
        assert_eq!(o.version, rc(0, 1, 0, 3));
        assert!(o.installer.is_some());
        // Every newer entry lacks it.
        let rc5 = doc("v0.1.0-rc.5", &both("v0.1.0-rc.5", "x64"));
        assert_eq!(
            list_with(&[rc4.clone(), rc5.clone()], rc(0, 1, 0, 1), None).unwrap(),
            CheckOutcome::NoUpdate(NoUpdate::NoPackage)
        );
        // A skipped version is reported as skipped before a missing package is.
        assert_eq!(
            list_with(&[rc4, rc5], rc(0, 1, 0, 1), Some(rc(0, 1, 0, 5))).unwrap(),
            CheckOutcome::NoUpdate(NoUpdate::Skipped)
        );
    }

    #[test]
    fn a_newer_release_is_offered_with_its_installer() {
        let j = release("v0.2.0", false, false, &both("v0.2.0", "arm64"));
        let CheckOutcome::Available(o) = parse(&j, v(0, 1, 0), win(Arch::Arm64)).unwrap() else {
            panic!("not offered");
        };
        assert_eq!(o.version, v(0, 2, 0));
        let i = o.installer.unwrap();
        assert_eq!(i.name, "NekoTerm-Setup-0.2.0-arm64.exe");
        assert_eq!(i.size, 1000);
    }

    #[test]
    fn same_older_draft_prerelease_and_odd_tags_are_no_update() {
        let a = both("v0.2.0", "x64");
        let t = win(Arch::X64);
        let no = |j: String, cur| match parse(&j, cur, t).unwrap() {
            CheckOutcome::NoUpdate(n) => n,
            other => panic!("offered {other:?}"),
        };
        assert_eq!(
            no(release("v0.2.0", false, false, &a), v(0, 2, 0)),
            NoUpdate::Same
        );
        assert_eq!(
            no(release("v0.2.0", false, false, &a), v(0, 3, 0)),
            NoUpdate::Older
        );
        assert_eq!(
            no(release("v0.2.0", true, false, &a), v(0, 1, 0)),
            NoUpdate::Draft
        );
        assert_eq!(
            no(release("v0.2.0", false, true, &a), v(0, 1, 0)),
            NoUpdate::Prerelease
        );
        for tag in [
            "0.2.0",
            "v0.2",
            "v0.2.0-rc1",
            "v0.2.0-rc.0",
            "v0.2.0-beta.1",
            "V0.2.0",
            "latest",
            "v1.2.3.4",
            "v01.2.3",
            "",
        ] {
            assert_eq!(
                no(release(tag, false, false, &a), v(0, 1, 0)),
                NoUpdate::UnrecognisedTag,
                "{tag}"
            );
        }
    }

    fn rc(a: u32, b: u32, c: u32, n: u32) -> Version {
        Version {
            rc: Some(n),
            ..Version::new(a, b, c)
        }
    }

    #[test]
    fn a_release_candidate_is_never_offered_on_the_stable_channel() {
        let t = win(Arch::Arm64);
        let tag = "v0.2.0-rc.1";
        let a = both(tag, "arm64");
        // Even when the document does not say prerelease, and whatever is running.
        for pre in [false, true] {
            for cur in [
                v(0, 1, 0),
                v(0, 1, 99),
                rc(0, 1, 0, 3),
                rc(0, 2, 0, 1),
                v(0, 2, 0),
            ] {
                let j = release(tag, false, pre, &a);
                assert_eq!(
                    parse(&j, cur, t).unwrap(),
                    CheckOutcome::NoUpdate(NoUpdate::Prerelease),
                    "pre={pre} running {cur}"
                );
            }
        }
    }

    #[test]
    fn an_rc_build_on_the_stable_channel_is_offered_the_final_release() {
        let t = win(Arch::Arm64);
        let j = release("v0.2.0", false, false, &both("v0.2.0", "arm64"));
        for cur in [rc(0, 2, 0, 1), rc(0, 2, 0, 7), rc(0, 1, 5, 2)] {
            let CheckOutcome::Available(o) = parse(&j, cur, t).unwrap() else {
                panic!("not offered to {cur}");
            };
            assert_eq!(o.version, v(0, 2, 0));
            assert_eq!(o.installer.unwrap().name, "NekoTerm-Setup-0.2.0-arm64.exe");
        }
        // An rc of the next version is newer than the latest final release: no downgrade.
        assert_eq!(
            parse(&j, rc(0, 3, 0, 1), t).unwrap(),
            CheckOutcome::NoUpdate(NoUpdate::Older)
        );
    }

    fn list(items: &[(&str, bool)]) -> String {
        let docs: Vec<String> = items
            .iter()
            .map(|(tag, draft)| release(tag, *draft, tag.contains("-rc"), &both(tag, "arm64")))
            .collect();
        format!("[{}]", docs.join(","))
    }

    fn offered(items: &[(&str, bool)], cur: Version) -> Option<Version> {
        match parse_release_list(list(items).as_bytes(), &cur, None, win(Arch::Arm64), &cfg())
            .unwrap()
        {
            CheckOutcome::Available(o) => Some(o.version),
            CheckOutcome::NoUpdate(_) => None,
        }
    }

    #[test]
    fn the_list_offers_the_highest_version_above_the_running_one() {
        let items = [
            ("v0.1.0-rc.2", false),
            ("v0.1.0-rc.4", false),
            ("v0.1.0-rc.3", false),
            ("v0.0.9", false),
        ];
        assert_eq!(offered(&items, rc(0, 1, 0, 1)), Some(rc(0, 1, 0, 4)));
        assert_eq!(offered(&items, rc(0, 1, 0, 4)), None);
        // A final release beats its own candidates, and an rc build is offered it.
        let with_final = [("v0.1.0-rc.4", false), ("v0.1.0", false)];
        assert_eq!(offered(&with_final, rc(0, 1, 0, 1)), Some(v(0, 1, 0)));
        // Never a downgrade: a final build is not offered a candidate of its own version.
        assert_eq!(offered(&with_final, v(0, 1, 0)), None);
        // An rc of the next version is an upgrade for a final build.
        assert_eq!(
            offered(&[("v0.1.1-rc.1", false)], v(0, 1, 0)),
            Some(rc(0, 1, 1, 1))
        );
    }

    #[test]
    fn the_list_skips_drafts_and_unrecognised_tags() {
        let items = [
            ("v0.3.0", true),
            ("v0.2.0-rc1", false),
            ("latest", false),
            ("v0.2.0-beta.1", false),
            ("v0.1.5", false),
        ];
        assert_eq!(offered(&items, v(0, 1, 0)), Some(v(0, 1, 5)));
        assert_eq!(offered(&items[..4], v(0, 1, 0)), None);
        let empty = parse_release_list(b"[]", &v(0, 1, 0), None, win(Arch::Arm64), &cfg()).unwrap();
        assert_eq!(empty, CheckOutcome::NoUpdate(NoUpdate::NoRelease));
        for bad in ["", "{}", "null", "[] x", "[1,"] {
            assert!(
                matches!(
                    parse_release_list(bad.as_bytes(), &v(0, 1, 0), None, win(Arch::Arm64), &cfg()),
                    Err(UpdateError::BadResponse(_))
                ),
                "{bad}"
            );
        }
    }

    fn list_with(
        docs: &[String],
        cur: Version,
        skipped: Option<Version>,
    ) -> Result<CheckOutcome, UpdateError> {
        let body = format!("[{}]", docs.join(","));
        parse_release_list(body.as_bytes(), &cur, skipped, win(Arch::Arm64), &cfg())
    }

    fn doc(tag: &str, assets: &str) -> String {
        release(tag, false, tag.contains("-rc"), assets)
    }

    #[test]
    fn a_bad_entry_is_skipped_and_the_rest_of_the_list_is_used() {
        let good = doc("v0.1.0-rc.3", &both("v0.1.0-rc.3", "arm64"));
        let docs = vec![
            r#"{"tag_name":"v9.9.9"}"#.to_string(),
            "17".to_string(),
            "null".to_string(),
            r#"{"tag_name":5,"draft":false,"prerelease":false}"#.to_string(),
            good,
        ];
        let CheckOutcome::Available(o) = list_with(&docs, rc(0, 1, 0, 1), None).unwrap() else {
            panic!("not offered");
        };
        assert_eq!(o.version, rc(0, 1, 0, 3));
        // Only bad entries: nothing offered, and not an error.
        let only_bad = vec!["1".to_string(), r#"{"tag_name":"v9.9.9"}"#.to_string()];
        assert_eq!(
            list_with(&only_bad, rc(0, 1, 0, 1), None).unwrap(),
            CheckOutcome::NoUpdate(NoUpdate::UnrecognisedTag)
        );
    }

    #[test]
    fn a_skipped_version_does_not_hide_another_one() {
        let rc3 = doc("v0.1.0-rc.3", &both("v0.1.0-rc.3", "arm64"));
        let rc4 = doc("v0.1.0-rc.4", &both("v0.1.0-rc.4", "arm64"));
        let fin = doc("v0.1.0", &both("v0.1.0", "arm64"));
        let pick =
            |docs: &[String], skip: Option<Version>| match list_with(docs, rc(0, 1, 0, 1), skip)
                .unwrap()
            {
                CheckOutcome::Available(o) => Some(o.version),
                CheckOutcome::NoUpdate(_) => None,
            };
        // The newest is skipped: the next highest that is not skipped is offered.
        assert_eq!(
            pick(&[rc3.clone(), rc4.clone()], Some(rc(0, 1, 0, 4))),
            Some(rc(0, 1, 0, 3))
        );
        // A skip of an older candidate never hides the newer final release.
        assert_eq!(
            pick(&[rc3.clone(), fin.clone()], Some(rc(0, 1, 0, 3))),
            Some(v(0, 1, 0))
        );
        // A skip of something that is not in the list changes nothing.
        assert_eq!(
            pick(std::slice::from_ref(&rc3), Some(rc(0, 1, 0, 9))),
            Some(rc(0, 1, 0, 3))
        );
        // Everything newer is skipped: a distinct answer, not an offer.
        assert_eq!(
            list_with(&[rc3], rc(0, 1, 0, 1), Some(rc(0, 1, 0, 3))).unwrap(),
            CheckOutcome::NoUpdate(NoUpdate::Skipped)
        );
        // No skip (a manual check): the skipped one is shown.
        assert_eq!(pick(&[rc4], None), Some(rc(0, 1, 0, 4)));
    }

    #[test]
    fn with_duplicate_tags_the_entry_with_a_usable_installer_wins() {
        let tag = "v0.1.0-rc.2";
        let bare = doc(tag, "");
        let full = doc(tag, &both(tag, "arm64"));
        for docs in [vec![bare.clone(), full.clone()], vec![full, bare]] {
            let CheckOutcome::Available(o) = list_with(&docs, rc(0, 1, 0, 1), None).unwrap() else {
                panic!("not offered");
            };
            assert!(o.installer.is_some());
        }
    }

    #[test]
    fn an_asset_on_another_host_in_the_list_gives_no_installer() {
        let tag = "v0.1.0-rc.2";
        let name = "NekoTerm-Setup-0.1.0-rc.2-arm64.exe";
        let bad = |n: &str| {
            format!(
                r#"{{"name":"{n}","size":10,"browser_download_url":"https://evil.test/nekoguntai-castle/nekoterm/releases/download/{tag}/{n}"}}"#
            )
        };
        let assets = format!("{},{}", bad(name), bad(&format!("{name}.minisig")));
        assert_eq!(
            list_with(&[doc(tag, &assets)], rc(0, 1, 0, 1), None).unwrap(),
            CheckOutcome::NoUpdate(NoUpdate::NoPackage)
        );
    }

    #[test]
    fn installer_and_tag_names_carry_the_full_version() {
        let x = rc(1, 2, 3, 4);
        assert_eq!(
            win(Arch::Arm64).installer_name(&x).as_deref(),
            Some("NekoTerm-Setup-1.2.3-rc.4-arm64.exe")
        );
        assert_eq!(
            mac(Arch::X64).installer_name(&x).as_deref(),
            Some("NekoTerm-1.2.3-rc.4-macos-x64.dmg")
        );
        assert_eq!(
            linux(Arch::Arm64).installer_name(&x).as_deref(),
            Some("NekoTerm-1.2.3-rc.4-linux-arm64.tar.gz")
        );
        assert_eq!(x.tag(), "v1.2.3-rc.4");
    }

    #[test]
    fn an_asset_for_another_architecture_gives_no_installer() {
        let j = release("v0.2.0", false, false, &both("v0.2.0", "x64"));
        assert_eq!(
            parse(&j, v(0, 1, 0), win(Arch::Arm64)).unwrap(),
            CheckOutcome::NoUpdate(NoUpdate::NoPackage)
        );
    }

    #[test]
    fn the_installer_is_chosen_by_exact_name_address_and_size() {
        let t = win(Arch::X64);
        let n = "NekoTerm-Setup-0.2.0-x64.exe";
        let sig = asset(&format!("{n}.minisig"), 300, "v0.2.0");
        let none = |assets: String| {
            let j = release("v0.2.0", false, false, &assets);
            match parse(&j, v(0, 1, 0), t).unwrap() {
                CheckOutcome::NoUpdate(NoUpdate::NoPackage) => {}
                other => panic!("{assets}: {other:?}"),
            }
        };
        // No signature file; two files of one name; a wrong or lookalike name.
        none(asset(n, 10, "v0.2.0"));
        none(format!(
            "{},{},{}",
            asset(n, 10, "v0.2.0"),
            asset(n, 10, "v0.2.0"),
            sig
        ));
        none(format!("{},{}", asset(&format!("x{n}"), 10, "v0.2.0"), sig));
        none(format!(
            "{},{}",
            asset(&n.replace("0.2.0", "0.1.0"), 10, "v0.2.0"),
            sig
        ));
        // Sizes: zero, over the cap, signature too big.
        none(format!("{},{}", asset(n, 0, "v0.2.0"), sig));
        none(format!(
            "{},{}",
            asset(n, MAX_DOWNLOAD_BYTES + 1, "v0.2.0"),
            sig
        ));
        none(format!(
            "{},{}",
            asset(n, 10, "v0.2.0"),
            asset(&format!("{n}.minisig"), 9000, "v0.2.0")
        ));
        // The address: another host, another path, a query, another tag.
        for url in [
            "https://evil.test/nekoguntai-castle/nekoterm/releases/download/v0.2.0/",
            "https://github.com/evil/repo/releases/download/v0.2.0/",
            "http://github.com/nekoguntai-castle/nekoterm/releases/download/v0.2.0/",
            "https://github.com/nekoguntai-castle/nekoterm/releases/download/v0.1.0/",
        ] {
            let bad = format!(r#"{{"name":"{n}","size":10,"browser_download_url":"{url}{n}"}}"#);
            none(format!("{bad},{sig}"));
        }
        let q = format!(
            r#"{{"name":"{n}","size":10,"browser_download_url":"https://github.com/nekoguntai-castle/nekoterm/releases/download/v0.2.0/{n}?x=1"}}"#
        );
        none(format!("{q},{sig}"));
    }

    #[test]
    fn malformed_documents_are_errors_not_offers() {
        let t = win(Arch::X64);
        for bad in [
            "",
            "null",
            "[]",
            "{}",
            r#"{"tag_name":"v9.9.9"}"#,
            r#"{"tag_name":9,"draft":false,"prerelease":false}"#,
            r#"{"tag_name":"v9.9.9","draft":"no","prerelease":false}"#,
            r#"{"tag_name":"v9.9.9","draft":false,"prerelease":false,"assets":{}}"#,
            r#"{"tag_name":"v9.9.9","draft":false,"prerelease":false,"assets":[{"name":"a"}]}"#,
            r#"{"tag_name":"v9.9.9","draft":false,"prerelease":false} trailing"#,
            "<html>rate limited</html>",
        ] {
            assert!(
                matches!(parse(bad, v(0, 1, 0), t), Err(UpdateError::BadResponse(_))),
                "{bad}"
            );
        }
        // Absurd nesting where a field is read is refused; where it is ignored the parser is
        // iterative (no stack to blow), and the 1 MB bound limits the memory.
        let deep = format!(
            r#"{{"tag_name":"v9.9.9","draft":false,"prerelease":false,"assets":{}{}}}"#,
            "[".repeat(5000),
            "]".repeat(5000)
        );
        assert!(parse(&deep, v(0, 1, 0), t).is_err());
    }

    #[test]
    fn hostile_text_is_bounded_and_written_out() {
        let t = win(Arch::X64);
        let body = format!(
            "{}\u{202e}{}",
            "A".repeat(500_000),
            "\u{1b}[2J".repeat(1000)
        );
        let j = serde_json::json!({
            "tag_name": "v0.2.0", "draft": false, "prerelease": false,
            "name": format!("\u{202e}evil\n{}", "n".repeat(10_000)),
            "body": body,
            "assets": serde_json::from_str::<serde_json::Value>(&format!("[{}]", both("v0.2.0", "x64")))
                .unwrap()
        })
        .to_string();
        let CheckOutcome::Available(o) = parse(&j, v(0, 1, 0), t).unwrap() else {
            panic!("not offered");
        };
        assert!(o.title.chars().count() <= text::TITLE_MAX + 1);
        assert!(!o.title.contains('\u{202e}') && !o.title.contains('\n'));
        assert!(o.notes.chars().count() <= text::NOTES_MAX + 40);
        assert!(!o.notes.contains('\u{1b}') && !o.notes.contains('\u{202e}'));
    }
}
