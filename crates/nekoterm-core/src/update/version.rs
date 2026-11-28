//! Versions: three numeric parts, and optionally the one pre-release form `-rc.N`.

use std::cmp::Ordering;
use std::fmt;

/// Biggest value of one part (five digits).
pub const MAX_PART: u32 = 99_999;

/// `X.Y.Z` or `X.Y.Z-rc.N` (a release candidate of `X.Y.Z`). Ordered by major, minor, patch; for the
/// same `X.Y.Z` every release candidate is older than the final release, and `rc.N` is older than
/// `rc.N+1`: `0.1.0-rc.1 < 0.1.0-rc.2 < 0.1.0 < 0.1.1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Version {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
    /// `Some(N)` for `-rc.N` (`N` is 1 to [`MAX_PART`]), `None` for a final release.
    pub rc: Option<u32>,
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Version) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Version) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (self.rc, other.rc) {
                (None, None) => Ordering::Equal,
                // A release candidate comes before the final release it leads up to.
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (Some(a), Some(b)) => a.cmp(&b),
            })
    }
}

impl Version {
    /// A final release `X.Y.Z`.
    pub const fn new(major: u32, minor: u32, patch: u32) -> Version {
        Version {
            major,
            minor,
            patch,
            rc: None,
        }
    }

    /// `X.Y.Z` or `X.Y.Z-rc.N`. `X.Y.Z`: exactly three parts of one to five ASCII digits, no sign, no
    /// leading zeros, no whitespace. The only suffix is `-rc.N` with `N` a positive integer of the same
    /// form (`1.2.3-rc.1`; not `-rc.0`, `-rc.01`, `-rc1`, `-beta.1`, `-RC.1`, `-rc.1.2`, `+build`).
    /// Anything else is `None`.
    pub fn parse(s: &str) -> Option<Version> {
        let (core, rc) = match s.split_once('-') {
            None => (s, None),
            Some((core, suffix)) => {
                let n = part(suffix.strip_prefix("rc.")?)?;
                if n == 0 {
                    return None;
                }
                (core, Some(n))
            }
        };
        let mut parts = core.split('.');
        let a = part(parts.next()?)?;
        let b = part(parts.next()?)?;
        let c = part(parts.next()?)?;
        if parts.next().is_some() {
            return None;
        }
        Some(Version {
            major: a,
            minor: b,
            patch: c,
            rc,
        })
    }

    /// A release tag: `v` and then a version, exactly (`v1.2.3`, `v1.2.3-rc.1`; not `V1.2.3`, `1.2.3`,
    /// `v1.2`, `v1.2.3-rc1`, `v01.2.3`).
    pub fn parse_tag(tag: &str) -> Option<Version> {
        Version::parse(tag.strip_prefix('v')?)
    }

    /// The tag a release of this version carries.
    pub fn tag(&self) -> String {
        format!("v{self}")
    }

    /// Is this a release candidate (`-rc.N`)?
    pub fn is_rc(&self) -> bool {
        self.rc.is_some()
    }
}

fn part(s: &str) -> Option<u32> {
    if s.is_empty() || s.len() > 5 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if s.len() > 1 && s.starts_with('0') {
        return None;
    }
    let n: u32 = s.parse().ok()?;
    (n <= MAX_PART).then_some(n)
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if let Some(n) = self.rc {
            write!(f, "-rc.{n}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(a: u32, b: u32, c: u32) -> Version {
        Version::new(a, b, c)
    }

    fn rc(a: u32, b: u32, c: u32, n: u32) -> Version {
        Version {
            rc: Some(n),
            ..Version::new(a, b, c)
        }
    }

    #[test]
    fn parses_three_numeric_parts() {
        assert_eq!(Version::parse("1.2.3"), Some(v(1, 2, 3)));
        assert_eq!(Version::parse("0.0.0"), Some(v(0, 0, 0)));
        assert_eq!(
            Version::parse("99999.99999.99999"),
            Some(v(99999, 99999, 99999))
        );
        assert_eq!(Version::parse_tag("v10.20.30"), Some(v(10, 20, 30)));
    }

    #[test]
    fn parses_release_candidates() {
        assert_eq!(Version::parse("0.1.0-rc.1"), Some(rc(0, 1, 0, 1)));
        assert_eq!(Version::parse("1.2.3-rc.12"), Some(rc(1, 2, 3, 12)));
        assert_eq!(Version::parse("1.2.3-rc.99999"), Some(rc(1, 2, 3, 99999)));
        assert_eq!(Version::parse_tag("v0.1.0-rc.2"), Some(rc(0, 1, 0, 2)));
        assert!(rc(0, 1, 0, 1).is_rc() && !v(0, 1, 0).is_rc());
        // Display, tag and parse agree.
        for s in ["0.1.0", "0.1.0-rc.1", "10.20.30-rc.40"] {
            let p = Version::parse(s).unwrap();
            assert_eq!(p.to_string(), s);
            assert_eq!(Version::parse_tag(&p.tag()), Some(p));
        }
        assert_eq!(rc(0, 1, 0, 1).tag(), "v0.1.0-rc.1");
    }

    #[test]
    fn refuses_anything_else() {
        for bad in [
            "",
            "1",
            "1.2",
            "1.2.3.4",
            "1.2.",
            ".1.2",
            "1..2",
            "01.2.3",
            "1.02.3",
            "1.2.03",
            "+1.2.3",
            "-1.2.3",
            "1.2.3-rc1",
            "1.2.3-rc",
            "1.2.3-rc.",
            "1.2.3-rc.0",
            "1.2.3-rc.01",
            "1.2.3-rc.-1",
            "1.2.3-rc.+1",
            "1.2.3-rc.1.2",
            "1.2.3-rc.100000",
            "1.2.3-RC.1",
            "1.2.3-beta.1",
            "1.2.3-alpha",
            "1.2.3-rc.1-rc.2",
            "1.2.3-rc.1+b",
            "1.2.3+b",
            "1.2-rc.1",
            "1.2.3.4-rc.1",
            " 1.2.3",
            "1.2.3 ",
            "1.2.3-rc.1 ",
            "1.2.3\n",
            "100000.0.0",
            "1.2.99999999999",
            "a.b.c",
            "1.2.\u{663}",
            "1.2.3-rc.\u{663}",
        ] {
            assert_eq!(Version::parse(bad), None, "{bad:?}");
        }
        for bad in [
            "V1.2.3",
            "1.2.3",
            "v1.2",
            "v",
            "vv1.2.3",
            "v1.2.3-rc1",
            "v1.2.3-beta.1",
            "v01.2.3",
            " v1.2.3",
            "v1.2.3 ",
            "1.2.3-rc.1",
        ] {
            assert_eq!(Version::parse_tag(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn orders_numerically_not_as_text() {
        assert!(v(1, 10, 0) > v(1, 9, 0));
        assert!(v(2, 0, 0) > v(1, 99, 99));
        assert!(v(0, 1, 1) > v(0, 1, 0));
        assert_eq!(v(1, 2, 3).to_string(), "1.2.3");
        assert_eq!(v(1, 2, 3).tag(), "v1.2.3");
    }

    #[test]
    fn release_candidates_come_before_their_final_release() {
        assert!(rc(0, 1, 0, 1) < rc(0, 1, 0, 2));
        assert!(rc(0, 1, 0, 2) < v(0, 1, 0));
        assert!(v(0, 1, 0) < v(0, 1, 1));
        assert!(rc(0, 1, 0, 9) < v(0, 1, 0));
        assert!(rc(0, 1, 0, 10) > rc(0, 1, 0, 9), "numeric, not text");
        // An rc of the next version is newer than the current final release.
        assert!(rc(0, 1, 1, 1) > v(0, 1, 0));
        assert!(rc(0, 2, 0, 1) > v(0, 1, 99));
        assert!(v(0, 1, 0) > rc(0, 0, 99, 5));
        assert_eq!(rc(1, 0, 0, 1), rc(1, 0, 0, 1));
        assert_ne!(rc(1, 0, 0, 1), v(1, 0, 0));
        let mut all = [
            v(0, 1, 1),
            v(0, 1, 0),
            rc(0, 1, 0, 2),
            rc(0, 1, 0, 1),
            rc(0, 1, 1, 1),
        ];
        all.sort();
        assert_eq!(
            all,
            [
                rc(0, 1, 0, 1),
                rc(0, 1, 0, 2),
                v(0, 1, 0),
                rc(0, 1, 1, 1),
                v(0, 1, 1)
            ]
        );
    }
}
