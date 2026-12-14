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

/// Delete the pack folder (its pictures; nothing else lives there). Best effort.
pub fn remove_in(dir: &Path) {
    for (id, _, _) in PICTURES {
        let _ = std::fs::remove_file(dir.join(format!("{id}.jpg")));
    }
    // Part files of an interrupted download.
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            if e.path().extension().is_some_and(|x| x == "part") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    let _ = std::fs::remove_dir(dir);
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
    for (n, id) in ids.iter().enumerate() {
        index.store(n, Ordering::Relaxed);
        let dest = dir.join(format!("{id}.jpg"));
        if dest.is_file() {
            continue;
        }
        match update::download_background(cfg, app_version, version, id, &dest, progress, cancel) {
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
        assert_eq!(p, ["aurora", "lagoon", "ember"]);
        assert!(!complete(&p));
        std::fs::write(dir.join("dawn.jpg"), b"x").unwrap();
        std::fs::write(dir.join("dawn.1-2.part"), b"x").unwrap();
        assert!(complete(&present_in(&dir)));
        remove_in(&dir);
        assert!(!dir.exists());
    }
}
