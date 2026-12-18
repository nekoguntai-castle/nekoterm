//! The background pack: abstract pictures a release publishes next to its installers (one file
//! each, with a signature), downloaded one at a time only when the person clicks, and kept in
//! `<data folder>/backgrounds/<id>.jpg`.
//!
//! The picture setting (`ui.bg_image`) holds `builtin:<id>` for one of them. It resolves to the
//! file in the pack folder and from there goes through the same bounded loading as any picture
//! file (size, format, pixel and memory limits). A missing file is a plain sentence, never a panic.
//! The download itself is `nekoterm_core::update::download_background` (signature checked against
//! the built-in key, size capped); nothing here talks to the network on its own. The small
//! previews of the chips are embedded in the program.
//!
//! To add a picture: put `<id>.jpg` in `assets/backgrounds/` and its 320x180 preview in
//! `assets/backgrounds/thumbs/`, and add one line to [`PICTURES`]. The release scripts take the
//! pictures from that folder; a test checks that the folder and the table agree.

use nekoterm_core::update::{self, Progress, UpdateError, Version};
use nekoterm_store::settings_registry::{BUILTIN_PREFIX, is_builtin_picture};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// One picture: its id (the file name without `.jpg`), the name shown and its embedded preview.
type Picture = (&'static str, &'static str, &'static [u8]);

macro_rules! picture {
    ($id:literal, $name:literal) => {
        (
            $id,
            $name,
            include_bytes!(concat!("../../../assets/backgrounds/thumbs/", $id, ".jpg")) as &[u8],
        )
    };
}

/// The pictures in the order they are offered.
pub const PICTURES: [Picture; 20] = [
    picture!("aurora", "Aurora"),
    picture!("lagoon", "Lagoon"),
    picture!("ember", "Ember"),
    picture!("dawn", "Dawn"),
    picture!("sakura", "Sakura"),
    picture!("sakura-branch", "Sakura branch"),
    picture!("sakura-mist", "Sakura mist"),
    picture!("sakura-hills", "Sakura hills"),
    picture!("sakura-lake", "Sakura lake"),
    picture!("sakura-moon", "Sakura moon"),
    picture!("sakura-waves", "Sakura waves"),
    picture!("dunes", "Dunes"),
    picture!("contours", "Contours"),
    picture!("graphite", "Graphite"),
    picture!("bokeh", "Bokeh"),
    picture!("lowpoly", "Low-poly"),
    picture!("flow", "Flow"),
    picture!("marble", "Marble"),
    picture!("prism", "Prism"),
    picture!("borealis", "Borealis"),
];

/// What the whole pack weighs, and one picture, for the line above the chips (update `SIZE_TEXT`
/// when pictures are added).
pub const SIZE_TEXT: &str = "30 MB";
pub const EACH_TEXT: &str = "1 to 3.6 MB";

/// The words used where a picture of the pack is named.
const SUFFIX: &str = "background pack";

/// The folder inside the data folder.
pub const FOLDER: &str = "backgrounds";

/// The pack folder (`<data folder>/backgrounds`), worked out once.
pub fn pack_dir() -> Option<PathBuf> {
    static DIR: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        nekoterm_store::default_data_dir()
            .ok()
            .map(|d| d.join(FOLDER))
    })
    .clone()
}

/// The id in a stored picture value (`builtin:aurora` gives `aurora`), if it is one.
pub fn id_of(value: &str) -> Option<&str> {
    let v = value.trim();
    if is_builtin_picture(v) {
        v.strip_prefix(BUILTIN_PREFIX)
    } else {
        None
    }
}

/// The stored value for picture `id`.
pub fn value_of(id: &str) -> String {
    format!("{BUILTIN_PREFIX}{id}")
}

/// The name of a known picture.
pub fn name_of(id: &str) -> Option<&'static str> {
    PICTURES.iter().find(|p| p.0 == id).map(|p| p.1)
}

/// What the picture field shows for a stored value: "Aurora (background pack)" for a pack
/// picture, the value itself for a path.
pub fn shown(value: &str) -> String {
    match id_of(value) {
        Some(id) => format!("{} ({SUFFIX})", name_of(id).unwrap_or(id)),
        None => value.to_string(),
    }
}

/// What a typed or shown picture text means: the id of a known pack picture, when the text is
/// `builtin:<id>` or the name the field shows ("Aurora (background pack)", also just "Aurora").
pub fn id_of_typed(text: &str) -> Option<&'static str> {
    let t = text.trim();
    let id = id_of(t);
    PICTURES.iter().find_map(|(i, n, _)| {
        let named = t.eq_ignore_ascii_case(n)
            || t.eq_ignore_ascii_case(&format!("{n} ({SUFFIX})"))
            || id == Some(*i);
        named.then_some(*i)
    })
}

/// The known pack picture a stored value names.
pub fn known_id(value: &str) -> Option<&'static str> {
    let id = id_of(value)?;
    PICTURES.iter().find(|p| p.0 == id).map(|p| p.0)
}

/// Bytes as megabytes with one decimal ("3.1 MB").
pub fn mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1_000_000.0)
}

/// The file a stored pack value stands for, in `dir`. The id is only letters, digits, `-` and `_`
/// (`is_builtin_picture`), so it cannot leave the folder.
pub fn resolve_in(dir: &Path, value: &str) -> Option<PathBuf> {
    id_of(value).map(|id| dir.join(format!("{id}.jpg")))
}

/// The file a stored pack value stands for, in the real pack folder. With no data folder the path
/// is a name that does not exist, so the picture fails with the plain sentence.
pub fn resolve(value: &str) -> Option<PathBuf> {
    id_of(value)?;
    match pack_dir() {
        Some(d) => resolve_in(&d, value),
        None => Some(PathBuf::from(format!("{FOLDER}-unavailable.jpg"))),
    }
}

/// The sentence for a pack picture that cannot be read because its file is not there; `None` for
/// a file that is not in the pack folder (the usual sentence applies).
pub fn missing_in(dir: &Path, path: &Path) -> Option<String> {
    if path.parent() != Some(dir) {
        return None;
    }
    let id = path.file_stem()?.to_str()?;
    if path.extension()?.to_str()? != "jpg" {
        return None;
    }
    Some(if name_of(id).is_some() {
        "The background pack is not downloaded. Download it in Settings > Background.".to_string()
    } else {
        "This picture is not in the background pack of this version.".to_string()
    })
}

/// [`missing_in`] for the real pack folder (and the stand-in name used when there is none).
pub fn missing_message(path: &Path) -> Option<String> {
    match pack_dir() {
        Some(d) => missing_in(&d, path),
        None => (path == Path::new(&format!("{FOLDER}-unavailable.jpg")))
            .then(|| "NekoTerm has no folder to keep the background pack in.".to_string()),
    }
}

/// Which pictures of the pack are in `dir`.
pub fn present_in(dir: &Path) -> Vec<&'static str> {
    PICTURES
        .iter()
        .filter(|(id, _, _)| dir.join(format!("{id}.jpg")).is_file())
        .map(|(id, _, _)| *id)
        .collect()
}

/// Is every picture there?
pub fn complete(present: &[&str]) -> bool {
    PICTURES.iter().all(|(id, _, _)| present.contains(id))
}

/// How old a part file must be before it counts as left over from a download that died. A
/// younger one may belong to a download in another NekoTerm process.
const STALE_PART: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Delete the downloaded pictures (best effort). Part files are left alone unless they are old
/// (`STALE_PART`), so a download running in another process is not cut off. The folder goes
/// when nothing is left in it.
pub fn remove_in(dir: &Path) {
    remove_in_at(dir, std::time::SystemTime::now());
}

fn remove_in_at(dir: &Path, now: std::time::SystemTime) {
    for (id, _, _) in PICTURES {
        let _ = std::fs::remove_file(dir.join(format!("{id}.jpg")));
    }
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().is_none_or(|x| x != "part") {
                continue;
            }
            let age = e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|m| now.duration_since(m).ok());
            if age.is_some_and(|a| a >= STALE_PART) {
                let _ = std::fs::remove_file(p);
            }
        }
    }
    // Fails (and so keeps the folder) while a part file is in it.
    let _ = std::fs::remove_dir(dir);
}

/// A download started by a click on a picture, and what the settings looked like then. When it
/// ends the picture is used only if the person has not chosen anything else since.
#[derive(Clone, Debug, PartialEq)]
pub struct UseWhenDone {
    pub id: &'static str,
    /// `ui.bg_image` when the download started.
    pub value: Option<String>,
    /// The picture-check number when it started (Browse, a typed path and the presets move it).
    pub token: u64,
    /// Started by typing the name: the answer line says "Downloading ..." meanwhile.
    pub typed: bool,
}

impl UseWhenDone {
    pub fn still_wanted(&self, value: Option<&str>, token: u64) -> bool {
        self.token == token && self.value.as_deref() == value
    }
}

/// What a look at the pack folder changes when its answer arrives.
#[derive(Debug, PartialEq)]
pub struct ProbeResult {
    /// Take the answer as the list of downloaded pictures. Not for a stale answer: a newer look
    /// at the folder has its own.
    pub write_present: bool,
    /// The picture a finished download was started for, to use now.
    pub use_id: Option<&'static str>,
}

/// Decide what an answer of the folder look does. A stale answer still settles the download it
/// rode on: a file that was downloaded stays there, whichever look found it.
pub fn probe_result(
    stale: bool,
    then: Option<&UseWhenDone>,
    present: &[&str],
    value: Option<&str>,
    token: u64,
) -> ProbeResult {
    ProbeResult {
        write_present: !stale,
        use_id: then
            .filter(|w| present.contains(&w.id) && w.still_wanted(value, token))
            .map(|w| w.id),
    }
}

/// The answer line while a typed picture name is downloading.
pub fn downloading_text(id: &str) -> String {
    format!("Downloading {}...", name_of(id).unwrap_or(id))
}

/// What typing the name of a pack picture does.
#[derive(Debug, PartialEq)]
pub enum TypedPick {
    /// It is downloaded: use it.
    Use(&'static str),
    /// It is not: download it first (the same as clicking its chip).
    Download(&'static str),
    /// It is not, and a download is running.
    Busy,
}

pub fn typed_pick(id: &'static str, present: &[&str], busy: bool) -> TypedPick {
    if present.contains(&id) {
        TypedPick::Use(id)
    } else if busy {
        TypedPick::Busy
    } else {
        TypedPick::Download(id)
    }
}

/// Pack pictures that the stored `values` name and `present` does not have: the ones a tab would
/// fail to show ("not downloaded"). Each id once, in the pack's order.
pub fn missing_pictures<'a>(
    values: impl IntoIterator<Item = &'a str>,
    present: &[&str],
) -> Vec<&'static str> {
    let named: Vec<&str> = values.into_iter().collect();
    PICTURES
        .iter()
        .map(|(id, _, _)| *id)
        .filter(|id| !present.contains(id) && named.iter().any(|v| known_id(v) == Some(*id)))
        .collect()
}

/// The pack picture a stored value names and whether it is downloaded; None for a value that is
/// not a picture of this version's pack.
pub fn pack_state(value: &str, present: &[&str]) -> Option<(&'static str, bool)> {
    let id = known_id(value)?;
    Some((id, present.contains(&id)))
}

/// Whether one stored value names a pack picture that is not downloaded.
#[cfg(test)]
pub fn is_missing(value: &str, present: &[&str]) -> bool {
    !missing_pictures([value], present).is_empty()
}

/// What a click on a picture of the pack does, from the pack folder as it is now (the list the
/// page drew from may be older: a file removed or added since, by another window or process).
pub fn pick_in(dir: &Path, id: &'static str, busy: bool) -> (TypedPick, Vec<&'static str>) {
    let present = present_in(dir);
    (typed_pick(id, &present, busy), present)
}
/// What closing Settings does when a picture download is still running: the download is stopped
/// with the dialog (it is owned by it), so the person is told, and every window reloads the
/// pictures cached for the pack (files that finished are there now, nobody else will announce
/// them). Nothing when no download runs.
#[derive(Debug, PartialEq)]
pub struct ClosingSettings {
    pub notice: Option<&'static str>,
    pub reload_pictures: bool,
}

pub fn closing_settings_effect(running: bool) -> ClosingSettings {
    ClosingSettings {
        notice: running.then_some(
            "Background picture download stopped. Pictures already downloaded are kept.",
        ),
        reload_pictures: running,
    }
}

/// A download of some pictures, one after the other, on its own thread. Dropping it cancels it.
pub struct Job {
    ids: Vec<&'static str>,
    progress: Arc<Progress>,
    cancel: Arc<AtomicBool>,
    /// Index in `ids` of the picture being fetched.
    index: Arc<AtomicUsize>,
    rx: Option<futures::channel::oneshot::Receiver<Result<(), String>>>,
}

impl Job {
    /// Start downloading `ids` (the ones whose file is not there yet) into `dir`, from the
    /// release of the running version. `Err` is a sentence for the settings page (nothing was
    /// started).
    pub fn start(cfg: update::Config, dir: PathBuf, ids: Vec<&'static str>) -> Result<Job, String> {
        let app_version = env!("CARGO_PKG_VERSION");
        let version = Version::parse(app_version).ok_or_else(|| {
            "This build has no release to download the pictures from.".to_string()
        })?;
        let progress = Arc::new(Progress::new());
        let cancel = Arc::new(AtomicBool::new(false));
        let index = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = futures::channel::oneshot::channel();
        let (p, c, i, list) = (progress.clone(), cancel.clone(), index.clone(), ids.clone());
        std::thread::Builder::new()
            .name("nekoterm-background-pack".into())
            .spawn(move || {
                let _ = tx.send(run(&cfg, app_version, &version, &dir, &list, &p, &c, &i));
            })
            .map_err(|_| "NekoTerm could not start the download.".to_string())?;
        Ok(Job {
            ids,
            progress,
            cancel,
            index,
            rx: Some(rx),
        })
    }

    /// The picture being fetched now.
    pub fn current_id(&self) -> Option<&'static str> {
        self.ids.get(self.index.load(Ordering::Relaxed)).copied()
    }

    /// Bytes received so far of the picture being fetched.
    pub fn done(&self) -> u64 {
        self.progress.done()
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// The receiver of the end result (taken once).
    pub fn take_result(
        &mut self,
    ) -> Option<futures::channel::oneshot::Receiver<Result<(), String>>> {
        self.rx.take()
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    cfg: &update::Config,
    app_version: &str,
    version: &Version,
    dir: &Path,
    ids: &[&'static str],
    progress: &Progress,
    cancel: &AtomicBool,
    index: &AtomicUsize,
) -> Result<(), String> {
    run_with(dir, ids, index, |id, dest| {
        update::download_background(cfg, app_version, version, id, dest, progress, cancel)
    })
}

/// The loop of [`run`], with the fetch of one picture given: pictures already in `dir` are
/// skipped, the first failure ends it, and failures become sentences (`Err("")` is a cancel).
fn run_with(
    dir: &Path,
    ids: &[&'static str],
    index: &AtomicUsize,
    mut fetch: impl FnMut(&str, &Path) -> Result<(), UpdateError>,
) -> Result<(), String> {
    for (n, id) in ids.iter().enumerate() {
        index.store(n, Ordering::Relaxed);
        let dest = dir.join(format!("{id}.jpg"));
        if dest.is_file() {
            continue;
        }
        match fetch(id, &dest) {
            Ok(()) => {}
            Err(UpdateError::Cancelled) => return Err(String::new()),
            Err(UpdateError::Status(404)) => {
                return Err("The release of this version has no background pictures.".into());
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stale_probe_still_settles_the_download_it_rode_on() {
        let id = PICTURES[0].0;
        let w = UseWhenDone {
            id,
            value: Some("old".into()),
            token: 4,
            typed: false,
        };
        let there = [id];
        // Fresh answer: the list is taken and the picture is used.
        let r = probe_result(false, Some(&w), &there, Some("old"), 4);
        assert_eq!((r.write_present, r.use_id), (true, Some(id)));
        // Stale answer (a newer look started meanwhile): its list is not taken, the picture is
        // still used, because the file is there.
        let r = probe_result(true, Some(&w), &there, Some("old"), 4);
        assert_eq!((r.write_present, r.use_id), (false, Some(id)));
        // Not there, or something else was chosen since: not used, stale or not.
        assert_eq!(
            probe_result(true, Some(&w), &[], Some("old"), 4).use_id,
            None
        );
        assert_eq!(
            probe_result(true, Some(&w), &there, Some("new"), 4).use_id,
            None
        );
        assert_eq!(
            probe_result(true, Some(&w), &there, Some("old"), 5).use_id,
            None
        );
        assert_eq!(probe_result(true, None, &there, None, 0).use_id, None);
    }

    #[test]
    fn a_builtin_profile_value_with_no_file_reports_not_downloaded() {
        let present = ["aurora"];
        assert!(is_missing("builtin:lagoon", &present));
        assert!(!is_missing("builtin:aurora", &present));
        // Not a pack value: a path is not this row's business.
        assert!(!is_missing("/home/a/pic.jpg", &present));
        assert!(!is_missing("", &present));
        // An id the pack of this version does not have is not a download away either.
        assert!(!is_missing("builtin:no-such-picture", &present));
        let (a, b) = (PICTURES[0].0, PICTURES[1].0);
        let (va, vb) = (value_of(a), value_of(b));
        let missing = missing_pictures([vb.as_str(), "/x.jpg", va.as_str(), vb.as_str()], &[]);
        assert_eq!(missing, vec![a, b], "each once, in the pack's order");
        assert!(missing_pictures([va.as_str()], &[a]).is_empty());
    }

    #[test]
    fn a_chip_click_with_a_stale_present_list_downloads_instead_of_use() {
        // Its own temporary folder (removed on drop): a fixed name left from an earlier run, or
        // still delete-pending on Windows, made this test flaky.
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().to_path_buf();
        let id = PICTURES[0].0;
        // The page's list still says the picture is there; the folder says it is not.
        assert_eq!(pick_in(&dir, id, false).0, TypedPick::Download(id));
        assert_eq!(pick_in(&dir, id, true).0, TypedPick::Busy);
        // It arrives meanwhile: use it, even though a list from before would say download.
        std::fs::write(dir.join(format!("{id}.jpg")), b"x").unwrap();
        let (action, present) = pick_in(&dir, id, false);
        assert_eq!(action, TypedPick::Use(id));
        assert_eq!(present, vec![id], "the page's list is brought up to date");
    }
    fn assets() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("assets")
            .join("backgrounds")
    }

    #[test]
    fn the_table_matches_the_pictures_in_the_assets_folder() {
        let mut files: Vec<String> = std::fs::read_dir(assets())
            .unwrap()
            .flatten()
            .filter(|e| e.path().is_file())
            .filter_map(|e| {
                let p = e.path();
                (p.extension()? == "jpg").then(|| p.file_stem()?.to_str().map(str::to_string))?
            })
            .collect();
        files.sort();
        let mut ids: Vec<String> = PICTURES.iter().map(|p| p.0.to_string()).collect();
        ids.sort();
        assert_eq!(ids, files, "assets/backgrounds and PICTURES differ");
        for (id, name, bytes) in PICTURES {
            assert!(is_builtin_picture(&value_of(id)), "{id} is not a valid id");
            assert!(!name.is_empty());
            // The embedded preview decodes, within bounds, and is small.
            let d = crate::bg_image::decode_bytes(bytes, 320, 16 * 1024 * 1024)
                .unwrap_or_else(|e| panic!("{id} preview: {e}"));
            assert!(d.size.0 <= 320 && d.size.1 <= 320, "{id} preview size");
            assert!(bytes.len() < 32 * 1024, "{id} preview is not small");
        }
    }

    #[test]
    fn values_parse_and_show_a_name() {
        assert_eq!(id_of("builtin:aurora"), Some("aurora"));
        assert_eq!(id_of("/home/a/builtin:aurora"), None);
        assert_eq!(id_of("builtin:../x"), None);
        assert_eq!(value_of("dawn"), "builtin:dawn");
        assert_eq!(shown("builtin:aurora"), "Aurora (background pack)");
        assert_eq!(shown("builtin:nope"), "nope (background pack)");
        assert_eq!(shown("/pics/a.png"), "/pics/a.png");
        assert_eq!(id_of_typed("Aurora (background pack)"), Some("aurora"));
        assert_eq!(id_of_typed("  ember "), Some("ember"));
        assert_eq!(id_of_typed("builtin:dawn"), Some("dawn"));
        assert_eq!(id_of_typed("builtin:nope"), None);
        assert_eq!(id_of_typed("/pics/a.png"), None);
        assert_eq!(known_id("builtin:lagoon"), Some("lagoon"));
        assert_eq!(known_id("builtin:nope"), None);
        assert_eq!(mb(3_160_000), "3.2 MB");
    }

    #[test]
    fn a_value_resolves_to_a_file_inside_the_pack_folder() {
        let dir = Path::new("data").join(FOLDER);
        assert_eq!(
            resolve_in(&dir, "builtin:lagoon"),
            Some(dir.join("lagoon.jpg"))
        );
        assert_eq!(resolve_in(&dir, "/pics/a.png"), None);
        assert_eq!(resolve_in(&dir, "builtin:../../etc/x"), None);
    }

    #[test]
    fn a_missing_pack_file_says_the_pack_is_not_downloaded() {
        let dir = Path::new("data").join(FOLDER);
        let m = missing_in(&dir, &dir.join("aurora.jpg")).unwrap();
        assert!(m.contains("not downloaded"), "{m}");
        let m = missing_in(&dir, &dir.join("zzz.jpg")).unwrap();
        assert!(m.contains("not in the background pack"), "{m}");
        assert!(missing_in(&dir, Path::new("elsewhere").join("aurora.jpg").as_path()).is_none());
        assert!(missing_in(&dir, &dir.join("aurora.png")).is_none());
    }

    #[test]
    fn presence_and_removal_follow_the_files() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join(FOLDER);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(present_in(&dir).is_empty());
        for (id, _, _) in &PICTURES[..3] {
            std::fs::write(dir.join(format!("{id}.jpg")), b"x").unwrap();
        }
        let p = present_in(&dir);
        assert_eq!(p, [PICTURES[0].0, PICTURES[1].0, PICTURES[2].0]);
        assert!(!complete(&p));
        for (id, _, _) in PICTURES {
            std::fs::write(dir.join(format!("{id}.jpg")), b"x").unwrap();
        }
        assert!(complete(&present_in(&dir)));
        remove_in(&dir);
        // On Windows a removed folder can stay "delete pending" for a moment (a scanner holds
        // it open): it is gone when it no longer exists, cannot be listed, or holds nothing.
        let gone = || match std::fs::read_dir(&dir) {
            Ok(mut d) => d.next().is_none(),
            Err(_) => true,
        };
        for _ in 0..40 {
            if gone() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(gone());
    }

    #[test]
    fn removal_leaves_other_files_and_fresh_part_files_alone() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join(FOLDER);
        std::fs::create_dir_all(&dir).unwrap();
        let id = PICTURES[0].0;
        std::fs::write(dir.join(format!("{id}.jpg")), b"x").unwrap();
        std::fs::write(dir.join(format!("{id}.1-2.part")), b"x").unwrap();
        std::fs::write(dir.join("notes.txt"), b"x").unwrap();
        // A download in another process is still running: its part file stays, the folder too.
        remove_in(&dir);
        assert!(!dir.join(format!("{id}.jpg")).exists());
        assert!(dir.join(format!("{id}.1-2.part")).exists());
        assert!(dir.join("notes.txt").exists());
        // Long after, the part file is left over from a download that died.
        let later = std::time::SystemTime::now() + STALE_PART + std::time::Duration::from_secs(5);
        remove_in_at(&dir, later);
        assert!(!dir.join(format!("{id}.1-2.part")).exists());
        assert!(
            dir.join("notes.txt").exists(),
            "only pack files are removed"
        );
        assert!(dir.exists());
    }

    #[test]
    fn a_finished_download_is_used_only_when_nothing_else_was_chosen() {
        let w = UseWhenDone {
            id: "aurora",
            value: Some("/pics/a.png".into()),
            token: 4,
            typed: false,
        };
        assert!(w.still_wanted(Some("/pics/a.png"), 4));
        // Browse, a typed path or a preset moved the check number.
        assert!(!w.still_wanted(Some("/pics/a.png"), 5));
        // The picture setting itself changed (or was cleared).
        assert!(!w.still_wanted(Some("/pics/b.png"), 4));
        assert!(!w.still_wanted(None, 4));
        let none = UseWhenDone {
            value: None,
            ..w.clone()
        };
        assert!(none.still_wanted(None, 4));
        assert!(!none.still_wanted(Some("builtin:aurora"), 4));
    }

    #[test]
    fn typing_a_picture_that_is_not_downloaded_downloads_it_instead_of_claiming_it() {
        let present = ["aurora"];
        assert_eq!(
            typed_pick("aurora", &present, false),
            TypedPick::Use("aurora")
        );
        assert_eq!(
            typed_pick("aurora", &present, true),
            TypedPick::Use("aurora")
        );
        assert_eq!(
            typed_pick("ember", &present, false),
            TypedPick::Download("ember")
        );
        assert_eq!(typed_pick("ember", &present, true), TypedPick::Busy);
        assert_eq!(downloading_text("aurora"), "Downloading Aurora...");
    }

    fn counted(
        dir: &Path,
        ids: &[&'static str],
        mut f: impl FnMut(&str, &Path) -> Result<(), UpdateError>,
    ) -> (Result<(), String>, usize) {
        let index = AtomicUsize::new(0);
        let r = run_with(dir, ids, &index, &mut f);
        (r, index.load(Ordering::Relaxed))
    }

    #[test]
    fn closing_settings_during_a_download_says_so_and_reloads_pictures() {
        assert_eq!(
            closing_settings_effect(true),
            ClosingSettings {
                notice: Some(
                    "Background picture download stopped. Pictures already downloaded are kept."
                ),
                reload_pictures: true,
            }
        );
        assert_eq!(
            closing_settings_effect(false),
            ClosingSettings {
                notice: None,
                reload_pictures: false,
            }
        );
    }

    #[test]
    fn a_404_says_the_release_has_no_pictures() {
        let t = tempfile::tempdir().unwrap();
        let (r, _) = counted(t.path(), &["aurora"], |_, _| Err(UpdateError::Status(404)));
        assert_eq!(
            r.unwrap_err(),
            "The release of this version has no background pictures."
        );
        // Another status is not mistaken for it.
        let (r, _) = counted(t.path(), &["aurora"], |_, _| Err(UpdateError::Status(500)));
        assert_ne!(
            r.unwrap_err(),
            "The release of this version has no background pictures."
        );
    }

    #[test]
    fn a_picture_that_is_already_there_is_not_fetched_again() {
        let t = tempfile::tempdir().unwrap();
        std::fs::write(t.path().join("aurora.jpg"), b"x").unwrap();
        let mut asked = Vec::new();
        let (r, _) = counted(t.path(), &["aurora", "ember"], |id, _| {
            asked.push(id.to_string());
            Ok(())
        });
        assert!(r.is_ok());
        assert_eq!(asked, ["ember"]);
    }

    #[test]
    fn download_all_stops_at_the_first_error_and_a_cancel_is_silent() {
        let t = tempfile::tempdir().unwrap();
        let mut asked = Vec::new();
        let (r, at) = counted(t.path(), &["aurora", "ember", "dawn"], |id, _| {
            asked.push(id.to_string());
            if id == "ember" {
                Err(UpdateError::Network("offline".into()))
            } else {
                Ok(())
            }
        });
        assert!(!r.unwrap_err().is_empty());
        assert_eq!(asked, ["aurora", "ember"], "dawn was not tried");
        assert_eq!(at, 1, "the index stays on the picture that failed");
        let (r, _) = counted(t.path(), &["aurora"], |_, _| Err(UpdateError::Cancelled));
        assert_eq!(r, Err(String::new()));
    }
}
