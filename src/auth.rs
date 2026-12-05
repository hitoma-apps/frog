//! Sender authentication results from a message's `Authentication-Results` headers.
//! The receiving server records the SPF, DKIM and DMARC verdicts there.

/// One verdict, such as `spf=pass`, from one clause of the header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthCheck {
    /// The method, lowercase: `spf`, `dkim`, `dmarc`, `arc`, and so on.
    pub method: String,
    /// The result, lowercase: `pass`, `fail`, `none`, and so on.
    pub result: String,
    /// The clause without its comments, for a tooltip: e.g. `dmarc=pass header.from=example.com`.
    pub detail: String,
}

/// The server whose verdicts are trusted. Gmail adds its own header when it receives a
/// message, above anything the sender wrote.
const TRUSTED_AUTHSERV: &str = "mx.google.com";

/// The checks Gmail recorded in a header block. A sender can write any number of
/// `Authentication-Results` headers into a message, naming any server, so a verdict counts only
/// if Gmail wrote it. That's the topmost `Authentication-Results`, and only where it sits in
/// the trace Gmail adds as it accepts the message: after Gmail's topmost `Received: ... by
/// mx.google.com` line and before the next `Received` line below it. Everything the sender
/// wrote is further down.
///
/// Mail Gmail delivered without checking it, such as mail fetched from another account, may
/// have no Gmail verdict on top, and a forged one could then be the topmost. Without that
/// trace, nothing is reported: a missing verdict is shown as "not reported", never as a pass.
/// Verdicts nested inside an ARC clause aren't returned either.
pub fn checks(headers: &[u8]) -> Vec<AuthCheck> {
    let text = String::from_utf8_lossy(headers);
    let fields = header_fields(&text);
    let Some(top) = gmail_verdict(&fields) else {
        return Vec::new();
    };
    let clauses = top_level_clauses(top);
    let authserv = clauses
        .first()
        .and_then(|c| c.split_whitespace().next())
        .unwrap_or("");
    if !authserv.eq_ignore_ascii_case(TRUSTED_AUTHSERV) {
        return Vec::new();
    }
    clauses.iter().filter_map(|c| parse_clause(c)).collect()
}

/// The value of the `Authentication-Results` header Gmail wrote, if there is one (see
/// [`checks`]).
fn gmail_verdict(fields: &[(String, String)]) -> Option<&str> {
    let is = |i: &usize, name: &str| fields[*i].0.eq_ignore_ascii_case(name);
    let mut indices = 0..fields.len();
    // Gmail's own receipt: the topmost Received line that Gmail's server wrote.
    let gmail = indices.clone().find(|i| {
        is(i, "received")
            && received_by(&fields[*i].1)
                .is_some_and(|by| by.eq_ignore_ascii_case(TRUSTED_AUTHSERV))
    })?;
    let verdict = indices.find(|i| is(i, "authentication-results"))?;
    // The trace of that receipt ends at the next Received line, which an earlier server wrote.
    let trace_end = (gmail + 1..fields.len())
        .find(|i| is(i, "received"))
        .unwrap_or(fields.len());
    (gmail < verdict && verdict < trace_end).then(|| fields[verdict].1.as_str())
}

/// The server named in a Received line's `by` clause. Comments are left out first, since they
/// carry text the sending server chose, such as its greeting name.
fn received_by(value: &str) -> Option<String> {
    let plain = without_comments(value);
    let mut words = plain.split_whitespace();
    words.find(|w| w.eq_ignore_ascii_case("by"))?;
    let host = words.next()?.trim_end_matches(';');
    Some(host.to_string())
}

/// Every header in the block, in order, as (name, value), with folded lines joined.
fn header_fields(text: &str) -> Vec<(String, String)> {
    let mut fields: Vec<(String, String)> = Vec::new();
    // Whether the last line started a header: a folded line continues only that one.
    let mut open = false;
    for line in text.lines() {
        if line.is_empty() {
            break; // the end of the header block
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            if open && let Some((_, value)) = fields.last_mut() {
                value.push(' ');
                value.push_str(line.trim());
            }
            continue;
        }
        open = match line.split_once(':') {
            Some((name, value)) => {
                fields.push((name.trim().to_string(), value.trim().to_string()));
                true
            }
            None => false,
        };
    }
    fields
}

/// Splits a header value at its `;` separators, ignoring any inside comments or quotes.
fn top_level_clauses(value: &str) -> Vec<String> {
    let mut clauses = Vec::new();
    let mut current = String::new();
    let (mut depth, mut quoted) = (0u32, false);
    for c in value.chars() {
        match c {
            '"' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => depth = depth.saturating_sub(1),
            ';' if depth == 0 && !quoted => {
                clauses.push(std::mem::take(&mut current));
                continue;
            }
            _ => {}
        }
        current.push(c);
    }
    clauses.push(current);
    clauses
}

/// Reads `method=result ...` from one clause. Clauses that don't start that way, such as
/// the authserv-id at the front of the header, give `None`.
fn parse_clause(clause: &str) -> Option<AuthCheck> {
    let clause = clause.trim();
    let end = clause
        .find(|c: char| c.is_whitespace() || c == '(')
        .unwrap_or(clause.len());
    let (method, result) = clause[..end].split_once('=')?;
    if method.is_empty() || result.is_empty() {
        return None;
    }
    Some(AuthCheck {
        method: method.to_ascii_lowercase(),
        result: result.to_ascii_lowercase(),
        detail: without_comments(clause),
    })
}

/// The text with parenthesized comments removed and whitespace tidied.
fn without_comments(clause: &str) -> String {
    let mut out = String::new();
    let mut depth = 0u32;
    for c in clause.chars() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Gmail's trace for one received message, in the order Gmail writes it: its internal hops,
    /// then the Received line for accepting the message, then the verdicts. The sender's own
    /// headers follow.
    const GMAIL_TRACE: &str = "Delivered-To: me@gmail.com\r\nReceived: by 2002:a05:7300:5c06:b0:1a2:3b4c:5d6e with SMTP id x6csp123456;\r\n        Tue, 10 Nov 2026 01:30:00 -0800 (PST)\r\nX-Received: by 2002:a17:90b:1e4c:b0:2a1:2b3c:4d5e with SMTP id abc123.0.1794303000000;\r\n        Tue, 10 Nov 2026 01:30:00 -0800 (PST)\r\nARC-Authentication-Results: i=1; mx.google.com;\r\n       spf=pass smtp.mailfrom=sender@example.com\r\nReturn-Path: <sender@example.com>\r\nReceived: from mail-out.example.com (mail-out.example.com. [192.0.2.10])\r\n        by mx.google.com with ESMTPS id 5a1b2c3d4e5f.6.2026.11.10.01.30.00\r\n        for <me@gmail.com>\r\n        (version=TLS1_3 cipher=TLS_AES_256_GCM_SHA384 bits=256/256);\r\n        Tue, 10 Nov 2026 01:30:00 -0800 (PST)\r\nReceived-SPF: pass (google.com: domain of sender@example.com designates 192.0.2.10 as permitted sender) client-ip=192.0.2.10;\r\n";

    const GOOGLE: &str = "Authentication-Results: mx.google.com; dkim=pass header.i=@nextpointgroup.com header.s=selector1 header.b=Npnb1Dz5; arc=pass (i=1 spf=pass spfdomain=nextpointgroup.com dkim=pass dkdomain=nextpointgroup.com dmarc=pass fromdomain=nextpointgroup.com); spf=pass (google.com: domain of smcnaughton@nextpointgroup.com designates 2a01:111:f403:c111::7 as permitted sender) smtp.mailfrom=smcnaughton@nextpointgroup.com; dmarc=pass (p=QUARANTINE sp=QUARANTINE dis=NONE) header.from=nextpointgroup.com\r\nARC-Seal: i=1; a=rsa-sha256; s=arcselector10001; d=microsoft.com; cv=none;\r\n\r\n";

    fn find<'a>(checks: &'a [AuthCheck], method: &str) -> Vec<&'a AuthCheck> {
        checks.iter().filter(|c| c.method == method).collect()
    }

    #[test]
    fn reads_the_message_verdicts_and_not_the_arc_ones() {
        let all = checks(format!("{GMAIL_TRACE}{GOOGLE}").as_bytes());
        let methods: Vec<&str> = all.iter().map(|c| c.method.as_str()).collect();
        assert_eq!(methods, vec!["dkim", "arc", "spf", "dmarc"]);
        let spf = find(&all, "spf");
        assert_eq!(
            spf.len(),
            1,
            "the spf inside the arc clause is not reported"
        );
        assert_eq!(spf[0].result, "pass");
        assert_eq!(
            spf[0].detail,
            "spf=pass smtp.mailfrom=smcnaughton@nextpointgroup.com"
        );
        let dmarc = find(&all, "dmarc");
        assert_eq!(dmarc[0].result, "pass");
        assert_eq!(dmarc[0].detail, "dmarc=pass header.from=nextpointgroup.com");
        assert_eq!(find(&all, "dkim")[0].result, "pass");
    }

    #[test]
    fn folded_headers_are_joined() {
        let headers = format!(
            "{GMAIL_TRACE}Authentication-Results: mx.google.com;\r\n\tspf=fail smtp.mailfrom=x@example.com;\r\n dmarc=none\r\nFrom: a@example.com\r\n\r\nBody: spf=pass\r\n"
        );
        let all = checks(headers.as_bytes());
        assert_eq!(find(&all, "spf")[0].result, "fail");
        assert_eq!(find(&all, "dmarc")[0].result, "none");
        assert!(find(&all, "body").is_empty(), "the body is not a header");
    }

    #[test]
    fn a_forged_header_below_gmails_is_ignored() {
        // Gmail's real verdict is a fail. The sender added a header claiming a pass.
        let headers = format!(
            "{GMAIL_TRACE}Authentication-Results: mx.google.com; dmarc=fail header.from=bank.example\r\nFrom: Bank <alerts@bank.example>\r\nAuthentication-Results: mx.google.com; dmarc=pass header.from=bank.example\r\n\r\n"
        );
        let all = checks(headers.as_bytes());
        assert_eq!(all.len(), 1, "{all:?}");
        assert_eq!(all[0].result, "fail");
    }

    #[test]
    fn a_header_from_another_server_is_not_trusted() {
        let headers = b"Authentication-Results: mail.attacker.example; spf=pass; dkim=pass; dmarc=pass\r\n\r\n";
        assert!(checks(headers).is_empty());
    }

    /// A forged verdict where Gmail added none of its own, as for mail fetched from another
    /// account: nothing is reported, rather than the forged pass.
    #[test]
    fn a_forged_verdict_without_gmails_receipt_is_ignored() {
        let forged = "Authentication-Results: mx.google.com; spf=pass smtp.mailfrom=bank.example; dkim=pass header.d=bank.example; dmarc=pass header.from=bank.example\r\nFrom: Bank <alerts@bank.example>\r\n\r\n";
        // No trace from Gmail at all.
        assert!(checks(forged.as_bytes()).is_empty());
        // Fetched from another account: Gmail's Received line for the fetch, then the other
        // provider's, then the sender's forged verdict.
        let fetched = format!(
            "Received: from pop.other.example [198.51.100.7]\r\n        by mx.google.com with POP3 id 1a2b3c4d5e6f\r\n        for <me@gmail.com>; Tue, 10 Nov 2026 01:31:00 -0800 (PST)\r\nX-Gmail-Fetch-Info: me@other.example 1 pop.other.example 995 me\r\nReturn-Path: <alerts@bank.example>\r\nReceived: from evil.example ([203.0.113.5]) by mx.other.example; Tue, 10 Nov 2026 09:29:00 +0000\r\n{forged}"
        );
        assert!(checks(fetched.as_bytes()).is_empty());
        // Gmail's verdict missing, and the sender's forged one written above Gmail's receipt
        // isn't possible, but is refused all the same.
        let above =
            format!("Authentication-Results: mx.google.com; dmarc=pass\r\n{GMAIL_TRACE}\r\n");
        assert!(checks(above.as_bytes()).is_empty());
    }

    #[test]
    fn a_forged_gmail_receipt_lower_down_is_ignored() {
        // The real topmost Gmail receipt is followed by the provider's Received line. A sender's
        // forged "by mx.google.com" line and verdict below that don't count.
        let headers = "Received: from pop.other.example by mx.google.com with POP3 id 1a2b;\r\n Tue, 10 Nov 2026 01:31:00 -0800\r\nReceived: from evil.example by mx.other.example; Tue, 10 Nov 2026 09:29:00 +0000\r\nReceived: from x by mx.google.com with ESMTPS id 9z;\r\n Tue, 10 Nov 2026 09:28:00 +0000\r\nAuthentication-Results: mx.google.com; dmarc=pass header.from=bank.example\r\n\r\n";
        assert!(checks(headers.as_bytes()).is_empty());
    }

    #[test]
    fn by_in_a_comment_does_not_make_a_gmail_receipt() {
        // The greeting name in a comment is chosen by the sending server.
        assert_eq!(
            received_by("from helo (by mx.google.com) by mail.evil.example; date").as_deref(),
            Some("mail.evil.example")
        );
        let headers = "Received: from x (by mx.google.com) by mail.evil.example; Tue, 10 Nov 2026\r\nAuthentication-Results: mx.google.com; dmarc=pass\r\n\r\n";
        assert!(checks(headers.as_bytes()).is_empty());
    }

    #[test]
    fn a_message_without_the_header_has_no_checks() {
        assert!(checks(b"From: a@example.com\r\nSubject: hi\r\n\r\n").is_empty());
        assert!(checks(b"").is_empty());
    }

    #[test]
    fn semicolons_inside_comments_do_not_split_clauses() {
        let headers = format!(
            "{GMAIL_TRACE}Authentication-Results: mx.google.com; spf=softfail (no record; see notes) smtp.mailfrom=x\r\n\r\n"
        );
        let all = checks(headers.as_bytes());
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].result, "softfail");
    }
}
