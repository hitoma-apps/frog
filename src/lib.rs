//! Prototype Gmail IMAP client pieces: a small IMAP client, `X-GM-*` response
//! parsing, label operations, and plaintext message rendering.

pub mod attachments;
pub mod auth;
pub mod export;
pub mod imap;
pub mod impersonation;
pub mod importance;
pub mod labels;
pub mod linkcheck;
pub mod links;
pub mod log;
pub mod original;
pub mod otp;
pub mod render;
pub mod response;
pub mod search;
pub mod settings;
pub mod status;
pub mod store;
pub mod text;
pub mod uidset;
pub mod utf7;

pub use labels::{Label, LabelAction, LabelRef, SystemLabel, uid_store_labels};
pub use render::render_plaintext;
pub use response::{GmailFetch, ParseError, parse_gmail_fetch};

/// Runs `f` and logs how long it took, under `subsystem`.
pub fn timed_log<T>(subsystem: &str, what: &str, f: impl FnOnce() -> T) -> T {
    log::timed(subsystem, what, f)
}
