//! Turns a plaintext message into what the reader draws: text lines,
//! collapsible quoted replies, and text with clickable links.
//!
//! This is plain logic with no UI, so it can be tested directly.

/// Quoted runs shorter than this stay visible. Longer runs collapse.
pub const COLLAPSE_QUOTES_AT: usize = 3;

/// Lines the reader draws of one message. The reader lays out every line it shows on every
/// frame, so without a limit a crafted message of a million short lines would stop the window
/// responding while it's open. Real mail is far shorter; the rest is in View original and Save.
pub const MAX_LINES: usize = 3_000;
/// Characters the reader draws of one message, for the same reason. It matches what the
/// original view shows.
pub const MAX_CHARS: usize = 200_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    /// One line of text, as it appears in the message.
    Line(String),
    /// A run of quoted lines, with the `>` markers removed.
    Quote(Vec<String>),
    /// The message goes on past what the reader shows: `shown` of its `total` lines are drawn.
    /// The app says so in its own words, so this isn't message text.
    Cut { shown: usize, total: usize },
}

/// A piece of one line: plain text, or a web link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Segment<'a> {
    Text(&'a str),
    Link(&'a str),
}

/// [`blocks`] for at most [`MAX_LINES`] lines and [`MAX_CHARS`] characters of `text`, with a
/// [`Block::Cut`] at the end if the text goes on.
pub fn blocks_limited(text: &str) -> Vec<Block> {
    limited(text, MAX_LINES, MAX_CHARS)
}

fn limited(text: &str, max_lines: usize, max_chars: usize) -> Vec<Block> {
    let total = text.lines().count();
    // The byte offset where the shown text ends: after `max_lines` lines or `max_chars`
    // characters, whichever comes first.
    let by_lines = text
        .match_indices('\n')
        .nth(max_lines.saturating_sub(1))
        .map_or(text.len(), |(i, _)| i);
    let by_chars = text
        .char_indices()
        .nth(max_chars)
        .map_or(text.len(), |(i, _)| i);
    let end = by_lines.min(by_chars);
    let mut out = blocks(&text[..end]);
    // Only text that's left counts: a final line break, or blank lines, aren't worth a notice.
    if !text[end..].trim().is_empty() {
        let shown = text[..end].lines().count();
        out.push(Block::Cut { shown, total });
    }
    out
}

/// Groups a message's lines into blocks. Consecutive quoted lines form one
/// block. Short quotes are kept as plain lines, so only long ones collapse.
pub fn blocks(text: &str) -> Vec<Block> {
    let mut out = Vec::new();
    let mut quote: Vec<String> = Vec::new();
    for line in text.lines() {
        match strip_quote(line) {
            Some(inner) => quote.push(inner),
            None => {
                flush_quote(&mut out, &mut quote);
                out.push(Block::Line(line.to_string()));
            }
        }
    }
    flush_quote(&mut out, &mut quote);
    out
}

fn flush_quote(out: &mut Vec<Block>, quote: &mut Vec<String>) {
    if quote.is_empty() {
        return;
    }
    let lines = std::mem::take(quote);
    if lines.len() >= COLLAPSE_QUOTES_AT {
        out.push(Block::Quote(lines));
    } else {
        out.extend(lines.into_iter().map(|l| Block::Line(format!("> {l}"))));
    }
}

/// If `line` is quoted (starts with `>`, possibly nested), returns its content.
fn strip_quote(line: &str) -> Option<String> {
    let mut rest = line.trim_start();
    if !rest.starts_with('>') {
        return None;
    }
    while let Some(r) = rest.strip_prefix('>') {
        rest = r.trim_start();
    }
    Some(rest.to_string())
}

const SCHEMES: [&str; 2] = ["https://", "http://"];

/// Splits a line into text and links. Trailing punctuation after a link is text.
pub fn split_links(line: &str) -> Vec<Segment<'_>> {
    let mut out = Vec::new();
    let mut rest = line;
    while let Some(start) = next_link_start(rest) {
        if start > 0 {
            out.push(Segment::Text(&rest[..start]));
        }
        let tail = &rest[start..];
        let word_len = tail.find(char::is_whitespace).unwrap_or(tail.len());
        let word = &tail[..word_len];
        let url = word.trim_end_matches(|c: char| {
            matches!(
                c,
                '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '>' | '"' | '\''
            )
        });
        let scheme_len = SCHEMES
            .iter()
            .find(|s| url.starts_with(*s))
            .map_or(0, |s| s.len());
        // A link consumes only its URL. Trailing punctuation is scanned as text.
        let (segment, used) = if url.len() > scheme_len {
            (Segment::Link(url), url.len())
        } else {
            // A bare scheme isn't a link.
            (Segment::Text(word), word.len())
        };
        out.push(segment);
        rest = &tail[used..];
    }
    if !rest.is_empty() {
        out.push(Segment::Text(rest));
    }
    out
}

fn next_link_start(s: &str) -> Option<usize> {
    SCHEMES.iter().filter_map(|scheme| s.find(scheme)).min()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_quote_runs_collapse_and_short_ones_stay() {
        let text = "Hi,\n> one\n> two\n> three\nReply\n> just one\nBye";
        let b = blocks(text);
        assert_eq!(
            b,
            vec![
                Block::Line("Hi,".into()),
                Block::Quote(vec!["one".into(), "two".into(), "three".into()]),
                Block::Line("Reply".into()),
                Block::Line("> just one".into()),
                Block::Line("Bye".into()),
            ]
        );
    }

    #[test]
    fn nested_quote_markers_are_removed() {
        let b = blocks(">> a\n> > b\n>  c\n");
        assert_eq!(
            b,
            vec![Block::Quote(vec!["a".into(), "b".into(), "c".into()])]
        );
    }

    #[test]
    fn long_text_is_cut_by_lines_or_characters() {
        let text = "line\n".repeat(10);
        let b = limited(&text, 4, 1_000);
        assert_eq!(b.len(), 5);
        assert_eq!(
            b[4],
            Block::Cut {
                shown: 4,
                total: 10
            }
        );
        // Characters run out first: 12 characters is two lines and the start of a third.
        let b = limited(&text, 100, 12);
        assert_eq!(
            b.last(),
            Some(&Block::Cut {
                shown: 3,
                total: 10
            })
        );
        assert_eq!(b[2], Block::Line("li".into()));
        // Short text is drawn whole, with no notice.
        assert_eq!(limited("a\nb", 4, 100), blocks("a\nb"));
        assert_eq!(limited(&text, 10, 1_000), blocks(&text));
        // A cut never splits a character.
        let b = limited("ééé", 100, 2);
        assert_eq!(b[0], Block::Line("éé".into()));
    }

    #[test]
    fn plain_text_is_unchanged() {
        assert_eq!(
            blocks("a\n\nb"),
            vec![
                Block::Line("a".into()),
                Block::Line(String::new()),
                Block::Line("b".into()),
            ]
        );
    }

    #[test]
    fn links_are_split_out_of_text() {
        assert_eq!(
            split_links("see https://example.com/a?b=1 now"),
            vec![
                Segment::Text("see "),
                Segment::Link("https://example.com/a?b=1"),
                Segment::Text(" now"),
            ]
        );
    }

    #[test]
    fn trailing_punctuation_is_not_part_of_the_link() {
        assert_eq!(
            split_links("Go to http://example.org."),
            vec![
                Segment::Text("Go to "),
                Segment::Link("http://example.org"),
                Segment::Text(".")
            ]
        );
    }

    #[test]
    fn angle_bracketed_and_multiple_links() {
        assert_eq!(
            split_links("<https://a.example> and https://b.example/x"),
            vec![
                Segment::Text("<"),
                Segment::Link("https://a.example"),
                Segment::Text("> and "),
                Segment::Link("https://b.example/x"),
            ]
        );
    }

    #[test]
    fn bare_scheme_is_text() {
        let segs = split_links("https:// nothing");
        assert!(
            segs.iter().all(|s| matches!(s, Segment::Text(_))),
            "{segs:?}"
        );
    }

    #[test]
    fn line_without_links_is_one_text_segment() {
        assert_eq!(split_links("plain line"), vec![Segment::Text("plain line")]);
        assert!(split_links("").is_empty());
    }
}
