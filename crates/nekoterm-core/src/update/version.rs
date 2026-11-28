//! Versions: three numeric parts, nothing else.

use std::fmt;

/// Biggest value of one part (five digits).
pub const MAX_PART: u32 = 99_999;

/// `X.Y.Z`. Ordered by major, minor, patch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl Version {
    /// `X.Y.Z`: exactly three parts of one to five ASCII digits, no sign, no leading zeros, no
    /// whitespace, no suffix. Anything else is `None`.
    pub fn parse(s: &str) -> Option<Version> {
        let mut parts = s.split('.');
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
        })
    }

    /// A release tag: `v` and then a version, exactly (`v1.2.3`; not `V1.2.3`, `1.2.3`, `v1.2`,
    /// `v1.2.3-rc1`, `v01.2.3`).
    pub fn parse_tag(tag: &str) -> Option<Version> {
        Version::parse(tag.strip_prefix('v')?)
    }

    /// The tag a release of this version carries.
    pub fn tag(&self) -> String {
        format!("v{self}")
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
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(a: u32, b: u32, c: u32) -> Version {
        Version {
            major: a,
            minor: b,
            patch: c,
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
            "1.2.3+b",
            " 1.2.3",
            "1.2.3 ",
            "1.2.3\n",
            "100000.0.0",
            "1.2.99999999999",
            "a.b.c",
            "1.2.\u{663}",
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
            "v01.2.3",
            " v1.2.3",
            "v1.2.3 ",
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
}
