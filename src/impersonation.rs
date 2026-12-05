//! Warnings for senders who may be posing as someone else.
//!
//! Two things are checked: a display name that is an address other than the real sender's, and
//! a sender domain that looks like another one (the homograph checks `linkcheck` runs on links).

use crate::linkcheck;

/// Reasons the sender may be impersonating someone. Empty means nothing looks wrong.
///
/// `name` is the display name, or the address when the message has no name. `address` is the
/// sender's address as the server reported it.
pub fn sender_warnings(name: &str, address: &str) -> Vec<String> {
    let address = address.trim().to_ascii_lowercase();
    let name = name.trim();
    let mut out = Vec::new();
    // An address anywhere in the name counts, not only a name that is nothing but an address:
    // "PayPal (support@paypal.com)" shows an address just as plainly.
    for shown in addresses_in(name) {
        if !shown.eq_ignore_ascii_case(&address) {
            out.push(format!(
                "The name shows {shown}, but the mail is from {address}."
            ));
        }
    }
    if let Some((_, domain)) = address.rsplit_once('@').filter(|(_, d)| !d.is_empty()) {
        for warning in linkcheck::analyze(&format!("https://{domain}")).warnings {
            out.push(format!("The domain {domain}: {warning}"));
        }
    }
    out
}

/// The email addresses written in a display name, each without the quotes, brackets or
/// punctuation around it, once each, in order.
fn addresses_in(name: &str) -> Vec<&str> {
    let mut out: Vec<&str> = Vec::new();
    for word in name.split_whitespace() {
        let word = word.trim_matches(|c: char| {
            matches!(
                c,
                '"' | '\''
                    | '('
                    | ')'
                    | '<'
                    | '>'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | ','
                    | ';'
                    | ':'
                    | '.'
                    | '!'
                    | '?'
            )
        });
        if looks_like_address(word) && !out.iter().any(|w| w.eq_ignore_ascii_case(word)) {
            out.push(word);
        }
    }
    out
}

/// Whether a word is an email address: a user part, `@`, and a dotted domain, with no
/// spaces.
fn looks_like_address(s: &str) -> bool {
    match s.rsplit_once('@') {
        Some((user, domain)) => {
            !user.is_empty() && domain.contains('.') && !s.contains(char::is_whitespace)
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ordinary_sender_is_not_flagged() {
        assert!(sender_warnings("Alice Smith", "alice@example.com").is_empty());
        assert!(sender_warnings("alice@example.com", "Alice@Example.com").is_empty());
        assert!(sender_warnings("alice@example.com", "alice@example.com").is_empty());
    }

    #[test]
    fn a_name_that_is_another_address_is_flagged() {
        let warnings = sender_warnings("support@paypal.com", "x@evil.example");
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("support@paypal.com") && w.contains("x@evil.example")),
            "{warnings:?}"
        );
    }

    #[test]
    fn an_address_among_other_words_in_the_name_is_flagged() {
        for name in [
            "PayPal (support@paypal.com)",
            "support@paypal.com via PayPal",
            "PayPal <support@paypal.com>",
            "\"PayPal Support\" [support@paypal.com]",
            "Contact: support@paypal.com.",
        ] {
            let warnings = sender_warnings(name, "x@evil.example");
            assert_eq!(
                warnings,
                vec!["The name shows support@paypal.com, but the mail is from x@evil.example."],
                "{name}"
            );
        }
    }

    #[test]
    fn the_real_address_in_the_name_is_not_flagged() {
        assert!(sender_warnings("Alice (alice@example.com)", "alice@example.com").is_empty());
        assert!(sender_warnings("Alice <ALICE@example.com>", "alice@example.com").is_empty());
        // Not an address: no dotted domain.
        assert!(sender_warnings("Team @ HQ", "team@example.com").is_empty());
    }

    #[test]
    fn a_lookalike_sender_domain_is_flagged() {
        // The middle letter is Cyrillic а, so the domain mixes two scripts.
        let warnings = sender_warnings("Support", "support@p\u{0430}ypal.com");
        assert!(
            warnings.iter().any(|w| w.contains("The domain")),
            "{warnings:?}"
        );
    }
}

#[cfg(test)]
mod timing {
    use super::*;

    /// Times the per-frame helpers the reader and search call. Run with
    /// `cargo test --release -- --ignored --nocapture frame_helper_timing`.
    #[test]
    #[ignore = "timing check; run in release mode"]
    fn frame_helper_timing() {
        let headers = format!(
            "Received: from mx.example.net (mx.example.net [192.0.2.1])\r\n\
             Authentication-Results: mx.google.com; spf=pass smtp.mailfrom=news@example.com\r\n\
             DKIM-Signature: v=1; a=rsa-sha256; d=example.com; s=k1; h=from:to:subject:date;\r\n\
             {}\r\nFrom: Example News <news@example.com>\r\nTo: me@example.com\r\n\
             Subject: Weekly digest\r\nDate: Tue, 10 Nov 2026 09:30:00 +0000\r\n\
             List-Unsubscribe: <mailto:unsub@example.com>\r\nX-Priority: 3\r\n\r\n",
            "x".repeat(1500)
        );
        let n = 2_000;
        let t = std::time::Instant::now();
        for _ in 0..n {
            std::hint::black_box(sender_warnings("Example News", "news@example.com"));
        }
        println!("sender_warnings: {:?} per call", t.elapsed() / n);
        let t = std::time::Instant::now();
        for _ in 0..n {
            std::hint::black_box(crate::importance::sender_importance(headers.as_bytes()));
        }
        println!(
            "sender_importance (1.7 KB header block): {:?} per call",
            t.elapsed() / n
        );
        let t = std::time::Instant::now();
        for _ in 0..n {
            std::hint::black_box(crate::search::parse(
                "from:alice label:\"Work stuff\" invoice",
            ));
        }
        println!("search::parse: {:?} per call", t.elapsed() / n);
    }
}
