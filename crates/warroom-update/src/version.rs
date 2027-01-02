//! `X.Y.Z[-pre][+build]` ordering. Small on purpose: no crate for forty lines.

use std::cmp::Ordering;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Vec<String>,
}

impl Version {
    /// Accepts a leading `v`. Rejects anything that is not three numbers.
    pub fn parse(text: &str) -> Option<Version> {
        let t = text.trim();
        let t = t.strip_prefix('v').or_else(|| t.strip_prefix('V')).unwrap_or(t);
        let t = t.split('+').next()?;
        let (core, pre) = match t.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (t, None),
        };
        let mut it = core.split('.');
        let num = |s: Option<&str>| -> Option<u64> {
            let s = s?;
            if s.is_empty() || s.len() > 9 || !s.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            s.parse().ok()
        };
        let major = num(it.next())?;
        let minor = num(it.next())?;
        let patch = num(it.next())?;
        if it.next().is_some() {
            return None;
        }
        let pre = match pre {
            None => Vec::new(),
            Some(p) => {
                if p.is_empty() || !p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-') || p.split('.').any(str::is_empty) {
                    return None;
                }
                p.split('.').map(str::to_string).collect()
            }
        };
        Some(Version { major, minor, patch, pre })
    }

    pub fn is_newer_than(&self, other: &Version) -> bool {
        self.cmp(other) == Ordering::Greater
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if !self.pre.is_empty() {
            write!(f, "-{}", self.pre.join("."))?;
        }
        Ok(())
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch).cmp(&(other.major, other.minor, other.patch)).then_with(|| {
            // A release outranks its own pre-releases.
            match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => {
                    for (a, b) in self.pre.iter().zip(other.pre.iter()) {
                        let o = match (a.parse::<u64>(), b.parse::<u64>()) {
                            (Ok(x), Ok(y)) => x.cmp(&y),
                            (Ok(_), Err(_)) => Ordering::Less,
                            (Err(_), Ok(_)) => Ordering::Greater,
                            (Err(_), Err(_)) => a.cmp(b),
                        };
                        if o != Ordering::Equal {
                            return o;
                        }
                    }
                    self.pre.len().cmp(&other.pre.len())
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    #[test]
    fn parses_plain_prefixed_and_build_metadata() {
        assert_eq!(v("2.4.0").to_string(), "2.4.0");
        assert_eq!(v("v2.5.1").to_string(), "2.5.1");
        assert_eq!(v("1.0.0+abc").to_string(), "1.0.0");
        assert_eq!(v("1.0.0-rc.1").to_string(), "1.0.0-rc.1");
    }

    #[test]
    fn rejects_what_is_not_a_version() {
        for bad in ["", "1", "1.2", "1.2.3.4", "a.b.c", "1.2.x", "1..3", "1.2.3-", "1.2.3-a..b", "-1.2.3", "1.2.3-é", "9999999999.0.0"] {
            assert!(Version::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn orders_by_number_not_by_text() {
        assert!(v("2.10.0").is_newer_than(&v("2.9.9")));
        assert!(v("10.0.0").is_newer_than(&v("9.99.99")));
        assert!(v("2.5.0").is_newer_than(&v("2.4.9")));
        assert!(!v("2.4.0").is_newer_than(&v("2.4.0")));
        assert!(!v("2.3.9").is_newer_than(&v("2.4.0")));
    }

    #[test]
    fn a_release_beats_its_prerelease_and_prereleases_order() {
        assert!(v("1.0.0").is_newer_than(&v("1.0.0-rc.1")));
        assert!(v("1.0.0-rc.2").is_newer_than(&v("1.0.0-rc.1")));
        assert!(v("1.0.0-rc.10").is_newer_than(&v("1.0.0-rc.9")));
        assert!(v("1.0.0-rc.1").is_newer_than(&v("1.0.0-beta.5")));
        assert!(v("1.0.0-rc.1.1").is_newer_than(&v("1.0.0-rc.1")));
        assert!(v("1.0.0-alpha.1").is_newer_than(&v("0.9.9")));
    }

    #[test]
    fn emergency_and_older_builds_see_0_1_1_as_newer_and_0_1_1_does_not_see_itself() {
        assert!(v("0.1.1").is_newer_than(&v("0.1.1-emergency.4")));
        assert!(v("0.1.1").is_newer_than(&v("0.1.1-emergency.1")));
        assert!(v("0.1.1").is_newer_than(&v("0.1.0")));
        assert!(!v("0.1.1").is_newer_than(&v("0.1.1")));
        assert!(!v("0.1.1-emergency.4").is_newer_than(&v("0.1.1")));
        assert!(v("0.1.1-emergency.4").is_newer_than(&v("0.1.1-emergency.3")));
        assert!(v("0.1.1-emergency.10").is_newer_than(&v("0.1.1-emergency.4")));
        assert!(!v("0.1.0").is_newer_than(&v("0.1.1-emergency.4")));
        assert!(v("v0.1.1").is_newer_than(&v("0.1.1-emergency.4")));
    }

    #[test]
    fn build_metadata_does_not_change_the_order() {
        assert_eq!(v("1.0.0+a").cmp(&v("1.0.0+b")), Ordering::Equal);
    }
}
