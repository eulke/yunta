//! Semantic spans, lines, tones, and fills, delegated to [`surco_core::line`]
//! and [`surco_tokens`].

pub use surco_core::line::{tone_of, Hidden, Line, Span};
pub use surco_tokens::{Fill, Syntax, Tone};

/// The link to the file at `target`: a `file://` address with every byte of
/// the path but a letter, a digit, `-._~` and `/` written as `%` and its two
/// hex digits.
pub(crate) fn file_url(target: &std::path::Path) -> String {
    let mut uri = String::from("file://");
    for &byte in target.as_os_str().as_encoded_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                uri.push(char::from(byte));
            }
            _ => uri.push_str(&format!("%{byte:02X}")),
        }
    }
    uri
}

#[cfg(test)]
mod tests;
