//! Where a session's environment label comes from.
//!
//! A tab's label has two sources and the strictest wins:
//!
//! 1. the tab's own levels: the bookmark it was opened from (its own label, then its folders'),
//!    then the profile (`tab_mark::labelled_for`);
//! 2. the places the user has labelled: a saved bookmark, or one inside a labelled folder, that
//!    goes to the same user, resolved host and port. This holds whatever door the tab came in by
//!    (quick connect, an `ssh_config` row, Recent, a typed `user@host:port`), so marking a host
//!    Production protects the host, not one bookmark.
//!
//! "Strictest" is the order of the label list: Production first (the built-in order), then the
//! other labels as listed. The list of labelled places is read from the store off the UI thread
//! (`Root::reload_places`) and replaced as a whole; this module is the pure part.

use crate::tab_mark::{Labelled, label_for};
use nekoterm_store::Destination;
use nekoterm_store::env_label::EnvLabel;

/// One saved bookmark that carries a label (its own, or one of its folders'), and where it goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    pub dest: Destination,
    pub own: Option<String>,
    /// The labels of the bookmark's folder and its ancestors, nearest first.
    pub folders: Vec<Option<String>>,
}

impl Place {
    fn has_label_id(&self) -> bool {
        std::iter::once(&self.own)
            .chain(self.folders.iter())
            .flatten()
            .any(|id| !id.trim().is_empty())
    }
}

/// Every saved place that carries a label. Places with no label at any level are not kept.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Places(Vec<Place>);

impl Places {
    pub fn new(places: impl IntoIterator<Item = Place>) -> Places {
        Places(places.into_iter().filter(Place::has_label_id).collect())
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    fn at<'a>(&'a self, dest: &'a Destination) -> impl Iterator<Item = &'a Place> {
        self.0.iter().filter(move |p| p.dest == *dest)
    }
}

/// How strict a label is: its place in the list (Production is first). A label that is not in
/// the list ranks last.
fn rank(all: &[EnvLabel], l: &EnvLabel) -> usize {
    all.iter().position(|x| x.id == l.id).unwrap_or(usize::MAX)
}

/// The label state of a session that connects to `dest`: `base` (what the tab's own levels say),
/// or the strictest label of a saved place with the same destination when that is stricter.
/// A known label from a place also replaces an unknown one (`Labelled::Unknown`: the tab's own
/// level names a label that no longer exists).
pub fn labelled<'a>(
    all: &'a [EnvLabel],
    base: Labelled<'a>,
    places: &Places,
    dest: Option<&Destination>,
) -> Labelled<'a> {
    let Some(dest) = dest else { return base };
    let mut best = match base {
        Labelled::Known(l) => Some(l),
        _ => None,
    };
    for place in places.at(dest) {
        let Some(l) = label_for(all, place.own.as_deref(), &place.folders, None) else {
            continue;
        };
        best = match best {
            Some(b) if rank(all, b) <= rank(all, l) => Some(b),
            _ => Some(l),
        };
    }
    best.map_or(base, Labelled::Known)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_store::env_label::{DEVELOPMENT, PRODUCTION, STAGING, labels};

    fn dest(host: &str, port: u16, user: &str) -> Destination {
        Destination::new(host, port, user)
    }

    fn place(d: Destination, own: Option<&str>, folders: &[Option<&str>]) -> Place {
        Place {
            dest: d,
            own: own.map(str::to_string),
            folders: folders.iter().map(|f| f.map(str::to_string)).collect(),
        }
    }

    fn id_of<'a>(l: Labelled<'a>) -> Option<&'a str> {
        match l {
            Labelled::Known(l) => Some(l.id.as_str()),
            _ => None,
        }
    }

    #[test]
    fn a_tab_to_a_labelled_places_destination_gets_its_label() {
        let all = labels(None);
        let places = Places::new([place(
            dest("db.example.org", 22, "ops"),
            Some(PRODUCTION),
            &[],
        )]);
        // Quick connect to the same user, host and port: no bookmark of its own, same label.
        let got = labelled(
            &all,
            Labelled::None,
            &places,
            Some(&dest("db.example.org", 22, "ops")),
        );
        assert_eq!(id_of(got), Some(PRODUCTION));
        // The host is compared without regard to capitals.
        let got = labelled(
            &all,
            Labelled::None,
            &places,
            Some(&dest("DB.Example.org", 22, "ops")),
        );
        assert_eq!(id_of(got), Some(PRODUCTION));
    }

    #[test]
    fn another_user_host_or_port_is_another_place() {
        let all = labels(None);
        let places = Places::new([place(
            dest("db.example.org", 22, "ops"),
            Some(PRODUCTION),
            &[],
        )]);
        for other in [
            dest("db.example.org", 22, "alice"),
            dest("db2.example.org", 22, "ops"),
            dest("db.example.org", 2222, "ops"),
        ] {
            assert_eq!(
                labelled(&all, Labelled::None, &places, Some(&other)),
                Labelled::None,
                "{other:?}"
            );
        }
        assert_eq!(
            labelled(&all, Labelled::None, &places, None),
            Labelled::None,
            "a session with no destination (a local shell)"
        );
    }

    #[test]
    fn a_label_on_a_folder_reaches_the_bookmarks_in_it() {
        let all = labels(None);
        // The bookmark has no label; its folder is Production; the grandparent is Staging.
        let places = Places::new([place(
            dest("web", 22, "deploy"),
            None,
            &[Some(PRODUCTION), Some(STAGING)],
        )]);
        let got = labelled(
            &all,
            Labelled::None,
            &places,
            Some(&dest("web", 22, "deploy")),
        );
        assert_eq!(id_of(got), Some(PRODUCTION));
    }

    #[test]
    fn the_strictest_label_wins_whichever_way_round() {
        let all = labels(None);
        let d = dest("web", 22, "deploy");
        // Two bookmarks to the same place, labelled Staging and Production.
        let places = Places::new([
            place(d.clone(), Some(STAGING), &[]),
            place(d.clone(), Some(PRODUCTION), &[]),
        ]);
        assert_eq!(
            id_of(labelled(&all, Labelled::None, &places, Some(&d))),
            Some(PRODUCTION)
        );
        let reversed = Places::new([
            place(d.clone(), Some(PRODUCTION), &[]),
            place(d.clone(), Some(STAGING), &[]),
        ]);
        assert_eq!(
            id_of(labelled(&all, Labelled::None, &reversed, Some(&d))),
            Some(PRODUCTION)
        );
        // The tab's own level says Development: the place's Production is stricter.
        let dev = Labelled::Known(all.iter().find(|l| l.id == DEVELOPMENT).unwrap());
        assert_eq!(
            id_of(labelled(&all, dev, &places, Some(&d))),
            Some(PRODUCTION)
        );
        // The tab's own level says Production: a Staging place does not loosen it.
        let prod = Labelled::Known(all.iter().find(|l| l.id == PRODUCTION).unwrap());
        let staging_only = Places::new([place(d.clone(), Some(STAGING), &[])]);
        assert_eq!(
            id_of(labelled(&all, prod, &staging_only, Some(&d))),
            Some(PRODUCTION)
        );
    }

    #[test]
    fn a_label_that_does_not_exist_marks_nothing_and_an_unknown_base_is_replaced() {
        let all = labels(None);
        let d = dest("web", 22, "deploy");
        let gone = Places::new([place(d.clone(), Some("deleted-label"), &[])]);
        assert_eq!(
            labelled(&all, Labelled::None, &gone, Some(&d)),
            Labelled::None
        );
        assert_eq!(
            labelled(&all, Labelled::Unknown, &gone, Some(&d)),
            Labelled::Unknown,
            "nothing known from the place: the base stays"
        );
        let prod = Places::new([place(d.clone(), Some(PRODUCTION), &[])]);
        assert_eq!(
            id_of(labelled(&all, Labelled::Unknown, &prod, Some(&d))),
            Some(PRODUCTION)
        );
    }

    #[test]
    fn places_without_any_label_are_not_kept() {
        let d = dest("web", 22, "deploy");
        let places = Places::new([
            place(d.clone(), None, &[]),
            place(d.clone(), Some(" "), &[None]),
            place(d, None, &[None, Some(STAGING)]),
        ]);
        assert_eq!(places.len(), 1);
    }
}
