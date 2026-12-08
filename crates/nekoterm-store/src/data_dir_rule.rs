//! The data folder rule, in one place for the app's store (`nekoterm_store::store::default_data_dir`)
//! and the Windows setup's `/purge` (`nekoterm-setup`, which includes this file by path so it stays a
//! small exe with no database code). Standard library only: keep it so.

use std::ffi::OsString;
use std::path::PathBuf;

/// The variable that names the data folder instead of the platform's.
pub const DATA_DIR_ENV: &str = "NEKOTERM_DATA_DIR";

/// The folder made inside the platform's data folder.
pub const DATA_DIR_NAME: &str = "nekoterm";

/// The data folder: `override_dir` (the value of [`DATA_DIR_ENV`]) when it is set and not empty,
/// else [`DATA_DIR_NAME`] inside `platform_data_dir` (`dirs::data_dir()`: `$XDG_DATA_HOME`,
/// `~/Library/Application Support`, the roaming AppData folder). None when neither is known.
pub fn data_dir_from(
    override_dir: Option<OsString>,
    platform_data_dir: Option<PathBuf>,
) -> Option<PathBuf> {
    match override_dir {
        Some(p) if !p.is_empty() => Some(PathBuf::from(p)),
        _ => platform_data_dir.map(|d| d.join(DATA_DIR_NAME)),
    }
}

/// [`data_dir_from`] with the override read from the environment: what both the store and the
/// setup call, with `dirs::data_dir()` as `platform_data_dir`.
pub fn data_dir_from_env(platform_data_dir: Option<PathBuf>) -> Option<PathBuf> {
    data_dir_from(std::env::var_os(DATA_DIR_ENV), platform_data_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_override_wins_unless_empty() {
        let base = Some(PathBuf::from("/data"));
        assert_eq!(
            data_dir_from(Some("/elsewhere".into()), base.clone()),
            Some(PathBuf::from("/elsewhere"))
        );
        assert_eq!(
            data_dir_from(Some(OsString::new()), base.clone()),
            Some(PathBuf::from("/data").join("nekoterm"))
        );
        assert_eq!(
            data_dir_from(None, base),
            Some(PathBuf::from("/data").join("nekoterm"))
        );
        assert_eq!(data_dir_from(None, None), None);
    }
}
