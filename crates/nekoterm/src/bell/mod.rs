//! Platform-specific audible bell backend (`ui.bell = "audible"`).

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as os;

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
use windows as os;

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod other;
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
use other as os;

/// Play the platform's system alert sound for an audible terminal bell where supported.
pub fn ring() {
    os::ring();
}

/// Whether this build can play a sound for the audible bell (`os::ring` does something).
pub const HAS_SOUND: bool = cfg!(any(target_os = "macos", target_os = "windows"));

/// What a bell does on screen or to the ear, from the chosen mode and whether there is a sound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    None,
    Flash,
    Sound,
}

/// The one rule for the bell: Off is silent, Visual flashes, Audible plays the sound where the
/// system has one and flashes where it has not (a bell must never be a no-op by accident).
pub fn effect(mode: crate::view::BellMode, has_sound: bool) -> Effect {
    use crate::view::BellMode;
    match mode {
        BellMode::Off => Effect::None,
        BellMode::Visual => Effect::Flash,
        BellMode::Audible if has_sound => Effect::Sound,
        BellMode::Audible => Effect::Flash,
    }
}

/// A line under the bell setting saying what Audible does here, when it is not the sound.
pub fn audible_note(has_sound: bool) -> Option<&'static str> {
    (!has_sound).then_some("No alert sound on this system: Audible flashes the window instead.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::BellMode;

    #[test]
    fn audible_flashes_where_there_is_no_sound_backend() {
        assert_eq!(effect(BellMode::Off, true), Effect::None);
        assert_eq!(effect(BellMode::Off, false), Effect::None);
        assert_eq!(effect(BellMode::Visual, false), Effect::Flash);
        assert_eq!(effect(BellMode::Audible, true), Effect::Sound);
        assert_eq!(effect(BellMode::Audible, false), Effect::Flash);
    }

    #[test]
    fn audible_says_it_flashes_only_when_there_is_no_sound() {
        assert!(audible_note(true).is_none());
        let n = audible_note(false).expect("a note without sound");
        assert!(n.contains("flash"), "{n}");
    }

    #[test]
    fn ring_is_safe_and_silent_under_test() {
        super::ring();
    }
}
