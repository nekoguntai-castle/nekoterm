//! Why a check, a download or a verification failed, in words a person can read.

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateError {
    /// Could not reach the server, or the connection broke (the text is a short, plain reason).
    Network(String),
    /// The server answered with an error status.
    Status(u16),
    /// The answer was bigger than allowed.
    TooLarge,
    /// The answer was not what a release looks like.
    BadResponse(String),
    /// A redirect (or a link) led somewhere that is not accepted.
    BadRedirect(String),
    TooManyRedirects,
    /// The file is not the size the release declared (shorter, longer, or over the cap).
    SizeMismatch(String),
    /// The signature, or what it says, did not match. The file is deleted.
    Refused(String),
    /// This release has no installer for this system.
    NoInstaller,
    /// The user cancelled.
    Cancelled,
    /// A local file problem.
    Io(String),
}

impl fmt::Display for UpdateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UpdateError::Network(why) => write!(f, "Could not reach the update server ({why})."),
            UpdateError::Status(code) => {
                write!(f, "The update server answered with an error ({code}).")
            }
            UpdateError::TooLarge => {
                f.write_str("The update server's answer was too large and was ignored.")
            }
            UpdateError::BadResponse(why) => {
                write!(f, "The update server's answer was not understood ({why}).")
            }
            UpdateError::BadRedirect(why) => write!(
                f,
                "The update server sent NekoTerm somewhere it does not accept ({why})."
            ),
            UpdateError::TooManyRedirects => {
                f.write_str("The update server redirected too many times.")
            }
            UpdateError::SizeMismatch(why) => write!(
                f,
                "The downloaded file is not the size the release declared ({why}). It was deleted."
            ),
            UpdateError::Refused(why) => {
                write!(f, "The downloaded file was refused and deleted: {why}")
            }
            UpdateError::NoInstaller => {
                f.write_str("This release has no installer for this computer.")
            }
            UpdateError::Cancelled => f.write_str("The download was cancelled."),
            UpdateError::Io(why) => write!(f, "A file problem stopped the update ({why})."),
        }
    }
}

impl std::error::Error for UpdateError {}

impl From<std::io::Error> for UpdateError {
    fn from(e: std::io::Error) -> Self {
        UpdateError::Io(short(&e.to_string()))
    }
}

/// A reason from a library, cut to a short single line.
pub(crate) fn short(s: &str) -> String {
    let one: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(120)
        .collect();
    one.trim().to_string()
}
