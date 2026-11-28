//! The release lookup: one `GET` of the latest release, bounded, parsed strictly.

use super::config::{Config, Hop};
use super::error::UpdateError;
use super::http::{Client, read_bounded};
use super::release::{Target, parse_release};
use super::version::Version;
use super::{CHECK_TIMEOUT, MAX_API_BYTES};

pub use super::release::{CheckOutcome, NoUpdate};

/// Ask the release server whether a version newer than `current` exists for `target`. Sends one
/// request with the header `User-Agent: NekoTerm/<current>` and nothing about the user. Nothing
/// is downloaded but the release document (at most [`MAX_API_BYTES`]). The whole lookup, every
/// redirect hop included, takes at most [`CHECK_TIMEOUT`].
///
/// GitHub answers `404` to "the latest release" when the repository has no published release (and
/// when it has only prereleases or drafts): that is [`NoUpdate::NoRelease`], not an error. Any other
/// status is an error.
pub fn check(cfg: &Config, current: &Version, target: Target) -> Result<CheckOutcome, UpdateError> {
    check_within(cfg, current, target, CHECK_TIMEOUT)
}

/// [`check`] with another total time (the test hook for the one-deadline rule).
#[cfg(feature = "update-test-hooks")]
pub fn check_with_timeout(
    cfg: &Config,
    current: &Version,
    target: Target,
    total: std::time::Duration,
) -> Result<CheckOutcome, UpdateError> {
    check_within(cfg, current, target, total)
}

fn check_within(
    cfg: &Config,
    current: &Version,
    target: Target,
    total: std::time::Duration,
) -> Result<CheckOutcome, UpdateError> {
    let client = Client::new(cfg, &current.to_string(), total);
    let resp = match client.get(&cfg.api_url(), Hop::Api, "application/vnd.github+json") {
        Ok(r) => r,
        Err(UpdateError::Status(404)) => return Ok(CheckOutcome::NoUpdate(NoUpdate::NoRelease)),
        Err(e) => return Err(e),
    };
    let body = read_bounded(resp, MAX_API_BYTES)?;
    parse_release(&body, current, target, cfg)
}
