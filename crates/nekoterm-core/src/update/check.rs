//! The release lookup: one `GET`, bounded, parsed strictly. The stable channel asks for the latest
//! release; the release-candidate channel asks for the list of recent releases.

use super::config::{Config, Hop};
use super::error::UpdateError;
use super::http::{Client, read_bounded};
use super::release::{Target, parse_release, parse_release_list};
use super::version::Version;
use super::{CHECK_TIMEOUT, MAX_API_BYTES, MAX_API_LIST_BYTES};

pub use super::release::{CheckOutcome, NoUpdate};

/// Which releases a check may offer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Channel {
    /// Final releases only (`releases/latest`): a release candidate is never offered.
    Stable,
    /// The highest newer version, a release candidate or a final release (the release list).
    ReleaseCandidates,
}

impl Channel {
    /// The channel for a build: the person's choice when there is one (`Some`), else the one that
    /// follows the build: release candidates for an rc build, stable for a final one.
    pub fn resolve(choice: Option<Channel>, running: &Version) -> Channel {
        choice.unwrap_or(if running.is_rc() {
            Channel::ReleaseCandidates
        } else {
            Channel::Stable
        })
    }
}

/// Ask the release server whether a version newer than `current` exists for `target` on the stable
/// channel. See [`check_on`].
pub fn check(cfg: &Config, current: &Version, target: Target) -> Result<CheckOutcome, UpdateError> {
    check_on(cfg, current, target, Channel::Stable, None)
}

/// Ask the release server whether a version newer than `current` exists for `target` on `channel`.
/// Sends one request with the header `User-Agent: NekoTerm/<current>` and nothing about the user.
/// Nothing is downloaded but the release document (at most [`MAX_API_BYTES`]) or the release list
/// (at most [`MAX_API_LIST_BYTES`]). The whole
/// lookup, every redirect hop included, takes at most [`CHECK_TIMEOUT`]. `skipped` (an automatic check
/// passes the version the person chose to skip, a manual one `None`) is left out of the choice on the
/// release-candidate channel, so a skipped candidate never hides a newer version that is not
/// skipped; the stable channel has one release and ignores it (the app hides that one itself). Everything after the choice
/// of release (asset names, signature, trusted comment) is the same on both channels.
///
/// GitHub answers `404` to "the latest release" when the repository has no published release (and
/// when it has only prereleases or drafts): that is [`NoUpdate::NoRelease`], not an error. Any other
/// status is an error.
pub fn check_on(
    cfg: &Config,
    current: &Version,
    target: Target,
    channel: Channel,
    skipped: Option<Version>,
) -> Result<CheckOutcome, UpdateError> {
    check_within(cfg, current, target, channel, skipped, CHECK_TIMEOUT)
}

/// [`check_on`] with another total time (the test hook for the one-deadline rule).
#[cfg(feature = "update-test-hooks")]
pub fn check_with_timeout(
    cfg: &Config,
    current: &Version,
    target: Target,
    total: std::time::Duration,
) -> Result<CheckOutcome, UpdateError> {
    check_within(cfg, current, target, Channel::Stable, None, total)
}

fn check_within(
    cfg: &Config,
    current: &Version,
    target: Target,
    channel: Channel,
    skipped: Option<Version>,
    total: std::time::Duration,
) -> Result<CheckOutcome, UpdateError> {
    let client = Client::new(cfg, &current.to_string(), total);
    let url = match channel {
        Channel::Stable => cfg.api_url(),
        Channel::ReleaseCandidates => cfg.api_list_url(),
    };
    let resp = match client.get(&url, Hop::Api, "application/vnd.github+json") {
        Ok(r) => r,
        Err(UpdateError::Status(404)) => return Ok(CheckOutcome::NoUpdate(NoUpdate::NoRelease)),
        Err(e) => return Err(e),
    };
    let limit = match channel {
        Channel::Stable => MAX_API_BYTES,
        Channel::ReleaseCandidates => MAX_API_LIST_BYTES,
    };
    let body = read_bounded(resp, limit)?;
    match channel {
        Channel::Stable => parse_release(&body, current, target, cfg),
        Channel::ReleaseCandidates => parse_release_list(&body, current, skipped, target, cfg),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_channel_follows_the_build_unless_chosen() {
        let fin = Version::new(0, 1, 0);
        let rc = Version { rc: Some(1), ..fin };
        assert_eq!(Channel::resolve(None, &fin), Channel::Stable);
        assert_eq!(Channel::resolve(None, &rc), Channel::ReleaseCandidates);
        assert_eq!(
            Channel::resolve(Some(Channel::ReleaseCandidates), &fin),
            Channel::ReleaseCandidates
        );
        assert_eq!(
            Channel::resolve(Some(Channel::Stable), &rc),
            Channel::Stable
        );
    }
}
