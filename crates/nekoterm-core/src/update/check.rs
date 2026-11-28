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
/// is downloaded but the release document (at most [`MAX_API_BYTES`]).
pub fn check(cfg: &Config, current: &Version, target: Target) -> Result<CheckOutcome, UpdateError> {
    let client = Client::new(cfg, &current.to_string(), CHECK_TIMEOUT);
    let resp = client.get(&cfg.api_url(), Hop::Api, "application/vnd.github+json")?;
    let body = read_bounded(resp, MAX_API_BYTES)?;
    parse_release(&body, current, target, cfg)
}
