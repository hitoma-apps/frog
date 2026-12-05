//! Attachments in a message: listing them, and reading one's decoded contents.

use mail_parser::MessageParser;

/// One attachment, as the message lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentInfo {
    /// A file name that's safe to write. Made up from the position if the message gives none.
    pub name: String,
    /// The content type, such as `application/pdf`.
    pub content_type: String,
    /// The decoded size in bytes.
    pub size: usize,
}

/// The attachments of a raw message, in the order they appear.
pub fn list(raw: &[u8]) -> Vec<AttachmentInfo> {
    let Some(m) = MessageParser::default().parse(raw) else {
        return Vec::new();
    };
    m.attachments()
        .enumerate()
        .map(|(i, part)| AttachmentInfo {
            name: part
                .attachment_name()
                .map(safe_name)
                .unwrap_or_else(|| format!("attachment-{}", i + 1)),
            content_type: part
                .content_type()
                .map(|ct| match ct.subtype() {
                    Some(sub) => format!("{}/{sub}", ct.ctype()),
                    None => ct.ctype().to_string(),
                })
                .unwrap_or_else(|| "application/octet-stream".into()),
            size: part.decoded().len(),
        })
        .collect()
}

/// The decoded bytes of attachment `index`, counted as `list` counts them.
pub fn contents(raw: &[u8], index: usize) -> Option<Vec<u8>> {
    let m = MessageParser::default().parse(raw)?;
    m.attachments()
        .nth(index)
        .map(|part| part.decoded().into_owned())
}

/// A file name safe to write: no folders, no control characters, no leading dots.
pub fn safe_name(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = crate::text::strip_hidden(last)
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let cleaned = cleaned.trim().trim_start_matches('.').trim();
    let portable = crate::text::portable_name(cleaned, 200);
    if portable.is_empty() {
        "attachment".into()
    } else {
        portable
    }
}

/// Whether a file can run code when opened: a program, a script, a macro document, or a web page
/// or image that opens in the browser, where it can run script and ask for a password.
pub fn is_program(name: &str) -> bool {
    // Checked on the cleaned name, so a hidden override can't hide the real extension.
    const PROGRAMS: &[&str] = &[
        // Windows programs, scripts, shortcuts and settings that run code when opened.
        "exe",
        "com",
        "scr",
        "pif",
        "bat",
        "cmd",
        "msi",
        "msp",
        "msc",
        "cpl",
        "dll",
        "ocx",
        "sys",
        "drv",
        "vbs",
        "vbe",
        "js",
        "jse",
        "wsf",
        "wsh",
        "wsc",
        "sct",
        "ps1",
        "psm1",
        "psc1",
        "lnk",
        "url",
        "scf",
        "reg",
        "inf",
        "hta",
        "chm",
        "application",
        "appref-ms",
        "gadget",
        "jar",
        "xll",
        "iso",
        "img",
        "vhd",
        "vhdx",
        "msix",
        "msixbundle",
        "appx",
        "appxbundle",
        "cab",
        "vb",
        "ws",
        "ps2",
        "ps1xml",
        "ps2xml",
        "psc2",
        "mshxml",
        "msh",
        "msh1",
        "msh2",
        "jnlp",
        "pyw",
        "pyz",
        "settingcontent-ms",
        "library-ms",
        "search-ms",
        "searchconnector-ms",
        "website",
        "diagcab",
        "theme",
        "themepack",
        "xbap",
        // Files Windows hands to an Office app that can run code or fetch remote data.
        "one",
        "onepkg",
        "iqy",
        "slk",
        "xlm",
        "wbk",
        // Web pages and images that open in the browser, where they can run script and ask for
        // a password: the usual form of a phishing attachment.
        "html",
        "htm",
        "xhtml",
        "shtml",
        "mht",
        "mhtml",
        "svg",
        "svgz",
        // Office files that can carry macros.
        "docm",
        "dotm",
        "xlsm",
        "xltm",
        "xlam",
        "pptm",
        "potm",
        "ppam",
        "ppsm",
        // Linux and macOS programs and packages.
        "sh",
        "run",
        "bin",
        "elf",
        "appimage",
        "desktop",
        "py",
        "pl",
        "rb",
        "command",
        "app",
        "pkg",
        "dmg",
        "deb",
        "rpm",
        "flatpakref",
        "snap",
        "scpt",
        "scptd",
        "applescript",
        "terminal",
        "workflow",
        "webloc",
        "inetloc",
        "fileloc",
    ];
    crate::text::strip_hidden(name)
        .rsplit_once('.')
        .is_some_and(|(_, ext)| PROGRAMS.iter().any(|p| ext.eq_ignore_ascii_case(p)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MESSAGE: &str = "From: a@example.com\r\nSubject: x\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nSee attached.\r\n--b\r\nContent-Type: text/plain; name=\"notes.txt\"\r\nContent-Disposition: attachment; filename=\"notes.txt\"\r\nContent-Transfer-Encoding: base64\r\n\r\naGVsbG8=\r\n--b--\r\n";

    #[test]
    fn lists_and_decodes_an_attachment() {
        let raw = MESSAGE.as_bytes();
        let listed = list(raw);
        assert_eq!(
            listed,
            vec![AttachmentInfo {
                name: "notes.txt".into(),
                content_type: "text/plain".into(),
                size: 5,
            }]
        );
        assert_eq!(contents(raw, 0).as_deref(), Some(&b"hello"[..]));
        assert_eq!(contents(raw, 1), None);
    }

    #[test]
    fn a_message_without_attachments_lists_none() {
        assert!(list(b"From: a@example.com\r\n\r\nJust text.\r\n").is_empty());
    }

    #[test]
    fn a_hidden_override_does_not_hide_a_program() {
        // "invoice" + RLO + "fdp.exe" would display as "invoiceexe.pdf".
        assert!(is_program("invoice\u{202E}fdp.exe"));
        assert!(is_program("installer.PIF"));
        assert!(is_program("update.sh"));
        assert!(is_program("macro.docm"));
        assert!(!is_program("report.pdf"));
        assert!(!is_program("photo.jpeg"));
    }

    #[test]
    fn web_pages_and_newer_installers_are_flagged() {
        for name in [
            "invoice.html",
            "Statement.HTM",
            "scan.svg",
            "archive.mht",
            "notes.one",
            "query.iqy",
            "Setup.msix",
            "shortcut.search-ms",
            "app.deb",
            "run.terminal",
            "link.webloc",
        ] {
            assert!(is_program(name), "{name}");
        }
        for name in [
            "photo.png",
            "notes.txt",
            "data.csv",
            "slides.pptx",
            "archive.zip",
        ] {
            assert!(!is_program(name), "{name}");
        }
    }

    #[test]
    fn names_lose_their_folders_and_unsafe_characters() {
        assert_eq!(safe_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_name("C:\\temp\\a:b?.txt"), "a_b_.txt");
        assert_eq!(safe_name("  .hidden  "), "hidden");
        assert_eq!(safe_name(""), "attachment");
    }

    #[test]
    fn program_files_are_flagged() {
        assert!(is_program("setup.EXE"));
        assert!(is_program("invoice.js"));
        assert!(!is_program("report.pdf"));
        assert!(!is_program("exe"));
    }
}
