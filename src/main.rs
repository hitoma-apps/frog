//! Prototype Gmail label manager.
//!
//! With `GMAIL_USER` and `GMAIL_APP_PASSWORD` set, it signs in at startup.
//! Otherwise it shows a sign-in dialog.
//! Mail access runs on a worker thread (see `worker.rs`).

// A GUI app on Windows: release builds don't open a console window. Debug builds keep it, so
// their println! output and panics still show in a terminal.
#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]
//!
//! The thread list is read from the cache a window at a time, so only the rows
//! near the screen are held in memory. Labels and search are answered by the
//! cache's indexes, and only the open conversation's messages are kept whole.
//! Only the rows on screen are drawn.

mod backend;
mod credentials;
mod live;
mod notify;
mod reader;
mod updates;
mod worker;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;
use frog::attachments::{self, AttachmentInfo};
use frog::auth::AuthCheck;
use frog::export;
use frog::impersonation;
use frog::importance;
use frog::labels::{LabelAction, SystemLabel};
use frog::linkcheck::{self, LinkInfo};
use frog::links::gmail_thread_url;
use frog::render_plaintext;
use frog::search;
use frog::settings::{
    self, CHECK_INTERVAL_RANGE, NotificationDetail, PAGE_SIZE_RANGE, ReadOnOpen, Settings,
    StartupView, Theme,
};
use frog::status::{Level, Status};

use backend::Message;
use frog::store::{ListOrder, SortKey, StorageView, ThreadFilter};
use reader::{Block, Segment};
use worker::{Command, Event, Link, ServerCheck, ThreadEntry};

/// The help window's text. Plain text: `== Heading ==` lines, `- ` bullets and paragraphs.
const HELP_TEXT: &str = include_str!("help.txt");

/// How many of the largest messages the storage view lists.
const STORAGE_ROWS: usize = 500;
/// How long the search box must be still before a search is sent.
const SEARCH_PAUSE: Duration = Duration::from_millis(250);

/// How long to wait before sending a search. A search typed at `typed` waits for the pause to pass
/// since then. `now_requested` skips the wait. Returns zero when the search can go now.
fn search_wait(typed: Option<Instant>, now_requested: bool, now: Instant) -> Duration {
    if now_requested {
        return Duration::ZERO;
    }
    match typed {
        Some(at) => SEARCH_PAUSE.saturating_sub(now.saturating_duration_since(at)),
        None => Duration::ZERO,
    }
}

/// How many messages a search lists.
const SEARCH_ROWS: usize = 500;
/// How many senders the sender statistics list.
const SENDER_ROWS: usize = 500;
/// How many threads the waiting-for-reply view lists.
const WAITING_ROWS: usize = 500;

/// The app ID that Wayland desktops match to packaging/linux/frog.desktop, which names the icon.
const APP_ID: &str = "frog";

/// The window icon, from assets/frog-64.rgba (64 by 64 RGBA pixels, made from assets/frog.svg).
fn app_icon() -> egui::IconData {
    egui::IconData {
        rgba: include_bytes!("../assets/frog-64.rgba").to_vec(),
        width: 64,
        height: 64,
    }
}

fn main() -> eframe::Result {
    // Velopack handles its install and update hooks here. In an installed build it can exit the
    // process, so this runs before anything else.
    velopack::VelopackApp::build().run();

    if let Some(path) = frog::store::log_file_path() {
        frog::log::write_to(&path);
    }
    frog::log::log(
        "APP",
        format!("FROG {} starting", env!("CARGO_PKG_VERSION")),
    );
    let creds = match (
        std::env::var("GMAIL_USER"),
        std::env::var("GMAIL_APP_PASSWORD"),
    ) {
        (Ok(user), Ok(password)) => Some((user, password)),
        _ => None,
    };

    // The window opens where it was last time. Settings are read here, before the app exists.
    let settings = settings::default_path()
        .as_deref()
        .map(settings::Settings::load_from)
        .unwrap_or_default()
        .clamped();
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("FROG")
        .with_app_id(APP_ID)
        .with_icon(app_icon())
        .with_inner_size(settings.window.size);
    if let Some(position) = settings.window.position {
        viewport = viewport.with_position(position);
    }
    let options = eframe::NativeOptions {
        viewport,
        // The demo build draws with OpenGL, which works on a virtual display without a GPU.
        #[cfg(feature = "demo")]
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };
    eframe::run_native(
        "FROG",
        options,
        Box::new(move |cc| Ok(Box::new(App::new(cc.egui_ctx.clone(), creds)))),
    )
}

/// Human-readable name for a raw `X-GM-LABELS` entry.
fn display_label(raw: &str) -> String {
    match SystemLabel::from_wire(raw) {
        Some(_) => raw.trim_start_matches('\\').to_string(),
        None => raw.to_string(),
    }
}

/// One level of the label tree: sub-labels by name, and the label that is exactly this path.
#[derive(Default)]
struct LabelNode {
    label: Option<String>,
    children: BTreeMap<String, LabelNode>,
}

/// The sidebar's label tree and the counts it shows, kept until the labels or counts change.
/// Which pane of the settings window is shown.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsPane {
    General,
    Notifications,
    Cache,
}

/// The state of the cache check: not run, running (with the channel its result comes on), or done.
enum CacheCheck {
    Idle,
    Running(std::sync::mpsc::Receiver<Result<frog::store::CheckReport, String>>),
    Done(Result<frog::store::CheckReport, String>),
}

/// What the worker's writing check found, and whether it rebuilt anything.
struct WriterCheck {
    problems: Vec<String>,
    repaired: bool,
    remaining: Vec<String>,
}

/// The buttons clicked in the Cache pane this frame.
#[derive(Default)]
struct CacheActions {
    verify: bool,
    repair: bool,
    server: bool,
    clear: bool,
}

struct LabelCache {
    tree: LabelNode,
    counts: BTreeMap<String, (usize, usize)>,
}

/// The labels as a tree, split at "/". Gmail's IMAP server uses "/" to nest labels.
fn label_tree<'a>(labels: impl Iterator<Item = &'a String>) -> LabelNode {
    let mut root = LabelNode::default();
    for raw in labels {
        let mut node = &mut root;
        for segment in raw.split('/') {
            node = node.children.entry(segment.to_string()).or_default();
        }
        node.label = Some(raw.clone());
    }
    root
}

/// A time for people: the local time, without the time zone. Empty if unknown.
fn format_time(ts: i64) -> String {
    if ts <= 0 {
        return String::new();
    }
    chrono::DateTime::from_timestamp(ts, 0)
        .map(|utc| {
            utc.with_timezone(&chrono::Local)
                .format("%a, %d %b %Y %H:%M:%S")
                .to_string()
        })
        .unwrap_or_default()
}

/// A date for the lists, as Gmail shows one: the time for today or for the last 12 hours,
/// the month and day this year, and an ISO date for an earlier year.
fn list_time(ts: i64, now: chrono::DateTime<chrono::Local>) -> String {
    use chrono::Datelike;
    if ts <= 0 {
        return String::new();
    }
    let Some(when) =
        chrono::DateTime::from_timestamp(ts, 0).map(|d| d.with_timezone(&chrono::Local))
    else {
        return String::new();
    };
    let recent = now.signed_duration_since(when) < chrono::TimeDelta::hours(12);
    if when.date_naive() == now.date_naive() || recent {
        when.format("%-I:%M %p").to_string()
    } else if when.year() == now.year() {
        when.format("%b %-d").to_string()
    } else {
        when.format("%Y-%m-%d").to_string()
    }
}

/// `list_time` for now.
fn list_date(ts: i64) -> String {
    list_time(ts, chrono::Local::now())
}

/// The full date for a tooltip: ISO 8601 with the offset, then the day of the week in brackets.
fn full_date(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0)
        .map(|utc| {
            utc.with_timezone(&chrono::Local)
                .format("%Y-%m-%dT%H:%M:%S%:z (%A)")
                .to_string()
        })
        .unwrap_or_default()
}

/// A subject without its reply and forward prefixes, lowercased, so that a thread's
/// messages compare as one subject.
fn base_subject(subject: &str) -> String {
    let mut s = subject.trim().to_lowercase();
    loop {
        let before = s.len();
        for prefix in ["re:", "fwd:", "fw:"] {
            if let Some(rest) = s.strip_prefix(prefix) {
                s = rest.trim_start().to_string();
            }
        }
        if s.len() == before {
            return s;
        }
    }
}

/// A size for people: KB or MB above a kilobyte, else bytes.
fn human_size(bytes: usize) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * KB;
    let b = bytes as f64;
    if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// The paths of a label's parents, outermost first, as the label tree names them: `Work/Projects/Q1`
/// has `Work` and `Work/Projects`. A label with no parent has none.
fn ancestor_paths(label: &str) -> Vec<String> {
    let segments: Vec<&str> = label.split('/').collect();
    let mut out = Vec::new();
    let mut path = String::new();
    for segment in &segments[..segments.len().saturating_sub(1)] {
        if !path.is_empty() {
            path.push('/');
        }
        path.push_str(segment);
        out.push(path.clone());
    }
    out
}

/// Mailboxes always shown in the sidebar, even when the cache has none of their
/// messages. `None` is All Mail, which is every message.
const MAILBOXES: [(&str, Option<&str>); 8] = [
    ("Inbox", Some("\\Inbox")),
    ("All Mail", None),
    ("Starred", Some("\\Starred")),
    ("Important", Some("\\Important")),
    ("Sent", Some("\\Sent")),
    ("Drafts", Some("\\Draft")),
    ("Spam", Some("\\Spam")),
    ("Trash", Some("\\Trash")),
];

/// Most label chips shown on a row. Any more become a "+N" chip.
const MAX_CHIPS: usize = 3;
/// Widest the text of a label chip may be. Longer names are cut off, with the full name on hover.
const CHIP_TEXT_MAX: f32 = 80.0;
/// Width of the date column, on the right of every row.
const DATE_WIDTH: f32 = 210.0;
/// Width of the attachment column, between the subject and the labels.
const ATTACH_WIDTH: f32 = 16.0;

/// The chips for a message row, in display order. Leaves out the label the view is
/// filtered by. In a mailbox view (All Mail or a system folder) it also leaves out
/// Inbox. System labels come first.
fn row_chips(m: &Message, filter: Option<&str>) -> Vec<String> {
    let mailbox_view = filter.is_none_or(|f| f.starts_with('\\'));
    let inbox = SystemLabel::Inbox.as_wire();
    // The star column shows \Starred, so it isn't also a chip.
    let starred = SystemLabel::Starred.as_wire();
    let mut labels: Vec<&String> = m
        .labels
        .iter()
        .filter(|l| Some(l.as_str()) != filter)
        .filter(|l| l.as_str() != starred)
        .filter(|l| !(mailbox_view && l.as_str() == inbox))
        .collect();
    // Sorted with each key made once, rather than lower-cased again at every comparison.
    labels.sort_by_cached_key(|l| (!l.starts_with('\\'), l.to_lowercase()));
    labels.into_iter().cloned().collect()
}

/// Thread rows read per request. Rows near the screen are read in chunks this size.
const WINDOW_CHUNK: usize = 200;
/// Rows read on each side of the visible rows, so a little scrolling needs no wait.
const WINDOW_PAD: usize = 100;

/// Width of the accent bar beside each message in the reader.
const ACCENT_WIDTH: f32 = 3.0;
/// Space between the accent bar and the message.
const ACCENT_GAP: f32 = 12.0;

/// Colours for senders. A sender's colour is picked from these by a hash of the name,
/// so each sender keeps the same colour from run to run. They're mid-tone, so they show
/// on both light and dark backgrounds.
const SENDER_COLORS: [egui::Color32; 8] = [
    egui::Color32::from_rgb(231, 111, 81),
    egui::Color32::from_rgb(42, 157, 143),
    egui::Color32::from_rgb(233, 196, 106),
    egui::Color32::from_rgb(138, 177, 125),
    egui::Color32::from_rgb(106, 137, 204),
    egui::Color32::from_rgb(199, 125, 187),
    egui::Color32::from_rgb(244, 162, 97),
    egui::Color32::from_rgb(120, 144, 156),
];

/// Index into `SENDER_COLORS` for a sender. Case and surrounding space don't count.
fn sender_slot(from: &str) -> usize {
    // FNV-1a: the same hash on every run and every platform, unlike the std hasher.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in from.trim().to_lowercase().bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    (hash % SENDER_COLORS.len() as u64) as usize
}

/// The colour for a sender's stripe in the reader.
fn sender_color(from: &str) -> egui::Color32 {
    SENDER_COLORS[sender_slot(from)]
}

/// What a sender's colour is keyed on: the address when there is one. A display name
/// can be anything, so a name that copies a known sender's doesn't get that sender's colour.
fn sender_key(m: &Message) -> &str {
    if m.from_email.is_empty() {
        &m.from
    } else {
        &m.from_email
    }
}

/// The sender as "Name <address>", so the address is in view next to the name. Only the
/// name is shown when there's no address, or when the name is the address.
fn sender_line(m: &Message) -> String {
    if m.from_email.is_empty() || m.from.eq_ignore_ascii_case(&m.from_email) {
        m.from.clone()
    } else {
        format!("{} <{}>", m.from, m.from_email)
    }
}

/// Width of the expand/collapse arrow's gutter in the label tree. Every label row has one.
const ARROW_GUTTER: f32 = 14.0;
/// The space at the left of a sidebar row, for the accent bar, so it doesn't cover the text.
const BAR_CLEAR: f32 = 4.0;
/// The space before a sidebar row that has no arrow, so its text clears the accent bar.
const LABEL_INSET: f32 = 8.0;
/// How long the cache may take to open before the user is told why it's slow.
const CACHE_SLOW_AFTER: Duration = Duration::from_secs(5);
/// The size of a tree arrow, which is larger than body text so it's easy to hit.
const ARROW_TEXT: f32 = 18.0;

/// What a sidebar row has at its left: nothing, an empty gutter for a leaf, or an arrow for a
/// parent.
#[derive(Clone, Copy)]
enum Gutter {
    None,
    Leaf,
    Parent { open: bool },
}

/// Gap between the items of a row.
const ROW_GAP: f32 = 4.0;
/// Width of the checkbox column, on the far left of every row.
const CHECK_WIDTH: f32 = 24.0;
/// Width of the star column, between the checkbox and the title.
const STAR_WIDTH: f32 = 16.0;
/// Width of the importance column, after the star.
const IMPORTANCE_WIDTH: f32 = 16.0;

/// The width a chip needs: its text, cut to `CHIP_TEXT_MAX`, plus padding.
fn chip_width(ui: &egui::Ui, text: &str, font: &egui::FontId) -> f32 {
    let w = ui.ctx().fonts_mut(|f| {
        f.layout_no_wrap(text.to_owned(), font.clone(), egui::Color32::WHITE)
            .size()
            .x
    });
    w.min(CHIP_TEXT_MAX) + 12.0
}

/// `text`, cut short with an ellipsis so it fits in `max_w`.
fn fit_text(ui: &egui::Ui, text: &str, font: &egui::FontId, max_w: f32) -> String {
    let width = |s: &str| {
        ui.ctx().fonts_mut(|f| {
            f.layout_no_wrap(s.to_owned(), font.clone(), egui::Color32::WHITE)
                .size()
                .x
        })
    };
    if width(text) <= max_w {
        return text.to_owned();
    }
    let mut chars: Vec<char> = text.chars().collect();
    while chars.pop().is_some() {
        let candidate: String = chars.iter().collect::<String>() + "…";
        if width(&candidate) <= max_w {
            return candidate;
        }
    }
    "…".to_owned()
}

/// Paints a paperclip-like mark into `rect`: a tall rounded loop.
/// Gmail's importance marker: a gold tag pointing right, in the middle of `rect`.
fn paint_importance_marker(ui: &egui::Ui, rect: egui::Rect) {
    let tag = egui::Rect::from_center_size(rect.center(), egui::vec2(11.0, 9.0));
    let point = 4.0;
    let points = vec![
        tag.left_top(),
        egui::pos2(tag.right() - point, tag.top()),
        egui::pos2(tag.right(), tag.center().y),
        egui::pos2(tag.right() - point, tag.bottom()),
        tag.left_bottom(),
    ];
    ui.painter().add(egui::Shape::convex_polygon(
        points,
        egui::Color32::from_rgb(245, 180, 0),
        egui::Stroke::NONE,
    ));
}

/// Adds or removes the starred label.
fn mark_starred(labels: &mut BTreeSet<String>, starred: bool) {
    let label = SystemLabel::Starred.as_wire();
    if starred {
        labels.insert(label.to_string());
    } else {
        labels.remove(label);
    }
}

/// A star in the middle of `rect`: filled gold when starred, otherwise a grey outline.
fn paint_star(ui: &egui::Ui, rect: egui::Rect, starred: bool) {
    let center = rect.center();
    let outer = rect.height() * 0.42;
    let inner = outer * 0.45;
    let points: Vec<egui::Pos2> = (0..10)
        .map(|i| {
            let radius = if i % 2 == 0 { outer } else { inner };
            let angle = std::f32::consts::PI / 5.0 * i as f32 - std::f32::consts::FRAC_PI_2;
            center + egui::vec2(angle.cos(), angle.sin()) * radius
        })
        .collect();
    if starred {
        // Fan triangles from the centre cover the star, which is star-shaped about it.
        let gold = egui::Color32::from_rgb(244, 180, 0);
        for i in 0..points.len() {
            let next = points[(i + 1) % points.len()];
            ui.painter().add(egui::Shape::convex_polygon(
                vec![center, points[i], next],
                gold,
                egui::Stroke::NONE,
            ));
        }
    } else {
        ui.painter().add(egui::Shape::closed_line(
            points,
            egui::Stroke::new(1.2, ui.visuals().weak_text_color()),
        ));
    }
}

fn paint_paperclip(ui: &egui::Ui, rect: egui::Rect) {
    let color = ui.visuals().text_color();
    let clip = egui::Rect::from_center_size(rect.center(), egui::vec2(7.0, 12.0));
    ui.painter().rect_stroke(
        clip,
        3.5,
        egui::Stroke::new(1.3, color),
        egui::StrokeKind::Middle,
    );
}

/// Paints one label chip into `rect`.
fn paint_chip(ui: &mut egui::Ui, rect: egui::Rect, text: &str, font: &egui::FontId) {
    let fill = ui.visuals().widgets.inactive.weak_bg_fill;
    let color = ui.visuals().text_color();
    ui.painter()
        .rect_filled(rect.shrink2(egui::vec2(0.0, 2.0)), 8.0, fill);
    let shown = fit_text(ui, text, font, rect.width() - 12.0);
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        shown,
        font.clone(),
        color,
    );
}

/// The title of a conversation row: the newest message's sender and subject, with
/// the message count when there's more than one. Unread conversations are emphasized.
fn row_title(m: &Message, count: usize, unread: bool) -> egui::RichText {
    let text = if count > 1 {
        format!("({count}) {} — {}", m.from, m.subject)
    } else {
        format!("{} — {}", m.from, m.subject)
    };
    let title = egui::RichText::new(text);
    if unread { title.strong() } else { title }
}

/// Draws one line of a message. Long lines wrap, and links are clickable.
/// A link that looks disguised isn't opened here. Its check result goes to
/// `pending` so the confirmation window can show it.
/// The SPF, DKIM and DMARC verdicts for a message, each with its details on hover. A
/// method with a pass counts as a pass. Otherwise the first verdict is shown.
fn auth_line(ui: &mut egui::Ui, checks: &[AuthCheck]) {
    ui.horizontal(|ui| {
        for method in ["spf", "dkim", "dmarc"] {
            let of_method = || checks.iter().filter(move |c| c.method == method);
            let chosen = of_method()
                .find(|c| c.result == "pass")
                .or_else(|| of_method().next());
            let label = method.to_uppercase();
            match chosen {
                Some(check) => {
                    let text = egui::RichText::new(format!("{label}: {}", check.result));
                    let text = match check.result.as_str() {
                        "pass" => text.color(egui::Color32::from_rgb(80, 170, 90)),
                        "none" | "neutral" => text.weak(),
                        _ => text.color(egui::Color32::LIGHT_RED),
                    };
                    ui.label(text).on_hover_text(check.detail.clone());
                }
                None => {
                    ui.weak(format!("{label}: not reported"));
                }
            }
        }
    });
}

fn render_line(
    ui: &mut egui::Ui,
    line: &str,
    pending: &mut Option<LinkInfo>,
    font: egui::FontFamily,
) {
    if line.is_empty() {
        ui.add_space(ui.text_style_height(&egui::TextStyle::Monospace) * 0.6);
        return;
    }
    let segments = reader::split_links(line);
    if segments.iter().all(|s| matches!(s, Segment::Text(_))) {
        ui.label(egui::RichText::new(line).family(font));
        return;
    }
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        for segment in segments {
            match segment {
                Segment::Text(text) => {
                    ui.label(egui::RichText::new(text).family(font.clone()));
                }
                Segment::Link(url) if linkcheck::is_suspicious(url) => {
                    let info = linkcheck::analyze(url);
                    let hover = format!(
                        "Goes to {}\n{}\nClick to check before opening.",
                        info.target,
                        info.warnings.join("\n")
                    );
                    let text = egui::RichText::new(format!("⚠ {url}"))
                        .family(font.clone())
                        .color(egui::Color32::LIGHT_RED);
                    if ui.link(text).on_hover_text(hover).clicked() {
                        *pending = Some(info);
                    }
                }
                // Only web addresses are clickable. Anything else is shown as text.
                Segment::Link(url) if linkcheck::is_web_address(url) => {
                    ui.hyperlink_to(egui::RichText::new(url).family(font.clone()), url);
                }
                Segment::Link(url) => {
                    ui.monospace(url);
                }
            }
        }
    });
}

#[derive(Default)]
struct LoginForm {
    email: String,
    password: String,
    /// Keep the password in the OS credential store after signing in.
    remember: bool,
    error: Option<String>,
}

/// What the app last heard about updates.
#[derive(Clone)]
enum UpdateState {
    /// Nothing has happened yet.
    Unknown,
    /// This build wasn't installed by Velopack, so updates don't apply.
    NotInstalled,
    Checking,
    UpToDate,
    /// The named version is downloaded, and can be applied.
    Ready(String),
    Failed(String),
}

struct App {
    ctx: egui::Context,
    settings: Settings,
    settings_path: Option<PathBuf>,
    settings_open: bool,
    /// The IMAP command log is open in its own window.
    log_open: bool,
    /// The help window is open.
    help_open: bool,
    /// The largest cached messages, once the storage view has asked for them.
    storage: Option<Arc<StorageView>>,
    /// Whether the list shows the storage view instead of threads.
    storage_open: bool,
    /// When the storage view last asked the cache, so it refreshes while sizes arrive.
    storage_asked: Instant,
    /// Whether the sender statistics view is shown.
    senders_open: bool,
    /// Whether the waiting-for-reply view is shown.
    waiting_open: bool,
    /// The threads waiting for a reply, once the view has asked for them.
    waiting: Option<Arc<Vec<SearchRow>>>,
    /// The verification-code view, and its rows.
    codes_open: bool,
    codes: Option<Arc<Vec<SearchRow>>>,
    /// The senders with the most cached messages, once the view has asked for them.
    senders: Option<Arc<Vec<frog::store::SenderStat>>>,
    /// Threads whose notifications were clicked, sent from the notification threads.
    click_tx: std::sync::mpsc::Sender<u64>,
    click_rx: std::sync::mpsc::Receiver<u64>,
    /// Codes to copy, sent from a notification's Copy action.
    copy_tx: std::sync::mpsc::Sender<String>,
    copy_rx: std::sync::mpsc::Receiver<String>,
    /// The one-time codes found in each message's text, from when it was rendered.
    found_codes: HashMap<u32, Vec<String>>,
    /// Which settings pane is shown.
    settings_pane: SettingsPane,
    /// What has been typed into the notification sender lists, before it's added.
    notify_draft_always: String,
    notify_draft_never: String,
    /// The result of clearing the cached bodies, once it's on its way.
    body_clear: Option<std::sync::mpsc::Receiver<Result<usize, String>>>,
    /// The cache check, from the Cache pane.
    cache_check: CacheCheck,
    /// The last "Verify and repair" result, and whether one is running.
    writer_check: Option<WriterCheck>,
    writer_checking: bool,
    /// The last server comparison, and whether one is running.
    server_check: Option<ServerCheck>,
    server_checking: bool,
    /// The sidebar's labels, built from the counts. `None` until they're needed again.
    label_cache: Option<LabelCache>,
    /// The last search the cache answered, and the messages it found.
    search_results: Option<(search::Query, Arc<Vec<SearchRow>>)>,
    /// The update thread, and what the app last heard from it.
    updates: updates::Updates,
    update_state: UpdateState,
    /// How many matching messages the search has asked for, and how many match in all.
    search_limit: usize,
    search_total: usize,
    /// The search last sent to the cache, so each one is sent once.
    search_asked: Option<search::Query>,
    /// When the search box last changed, so a search waits until typing pauses.
    search_typed: Option<Instant>,
    /// Set when Enter is pressed or focus leaves the box: the search is sent at once.
    search_now: bool,
    /// Whether the sign-in is the automatic one at startup, so the window can say so.
    auto_signin: bool,
    /// Whether the window layout has changed since it was last saved.
    layout_dirty: bool,
    /// When the layout was last saved.
    layout_saved: Instant,
    /// The sign-in, kept in memory for the session so a crashed worker can be restarted.
    credentials: Option<(String, String)>,
    /// Why the background work stopped, if a thread crashed. The status bar offers a restart.
    crashed: Option<String>,
    /// The signed-in account, shown in the window title.
    account: Option<String>,
    /// The account the window title was last set for.
    title_for: Option<String>,
    /// Size of the cache file on disk, refreshed every few seconds.
    cache_bytes: u64,
    cache_checked: Option<Instant>,
    /// The worker, once a connection attempt has started.
    link: Option<Link>,
    connecting: bool,
    connected: bool,
    /// Messages in the mailbox, from the last SELECT.
    mailbox_total: usize,
    /// Headers held locally, out of `mailbox_total`.
    cached_count: usize,
    login: LoginForm,

    /// Cached messages per label, from the cache. Shared, so the sidebar can hold it each frame.
    counts: Arc<BTreeMap<String, (usize, usize)>>,
    /// Cached messages overall, for All Mail.
    /// Threads in all, and how many of them are unread.
    totals: (usize, usize),
    /// Every label on the account, from the server. Includes labels with no cached messages.
    known_labels: Arc<BTreeSet<String>>,

    /// Rows of the thread list, from `window_start` on, read from the cache.
    window_rows: Vec<ThreadEntry>,
    /// Label changes sent to the server and not yet confirmed, the threads they touch, and
    /// what the toolbar says while they're pending.
    pending_changes: usize,
    pending_threads: HashSet<u64>,
    pending_note: String,
    /// When the cache started opening, until it's open. Set while it may be slow to open.
    cache_opening: Option<Instant>,
    /// Whether the note about a slow cache open has been shown for this start.
    cache_slow_noted: bool,
    window_start: usize,
    /// Threads in the list the window belongs to.
    window_total: usize,
    /// The list the window rows belong to. `None` until the first answer for a list.
    window_filter: Option<ThreadFilter>,
    /// Parent labels in the sidebar whose children are showing.
    label_open: HashSet<String>,
    /// The row of the last checkbox click, for a shift-click to extend from.
    check_anchor: Option<usize>,
    /// The last window asked for, so the same one isn't asked for twice.
    sent_window: Option<(ThreadFilter, ListOrder, usize, usize)>,
    /// How the thread list is sorted.
    sort: ListOrder,
    /// Something on screen has changed. Refreshes are throttled.
    view_stale: bool,
    /// When the list and conversation were last refreshed.
    view_asked: Instant,

    /// `(loaded, total)` while the initial list is loading.
    loading: Option<(usize, usize)>,
    /// The server pushes changes (IDLE), so periodic checks are off.
    idle_on: bool,
    checking: bool,
    auto_check: bool,
    last_check: Instant,
    /// UIDs whose body has been asked for and not yet delivered.
    requested_bodies: HashSet<u32>,
    /// Rendered blocks of messages in the reader, by UID.
    rendered: HashMap<u32, Vec<Block>>,
    /// A suspicious link waiting for the user to confirm it.
    pending_link: Option<LinkInfo>,

    /// Search text. A non-empty search replaces the label list.
    search: String,
    /// `None` shows All Mail, `Some(label)` filters by one raw label.
    filter: Option<String>,
    /// Checked conversations, by thread ID. An action on one applies to all its messages.
    checked: BTreeSet<u64>,
    /// The open conversation, by thread ID.
    open_thread: Option<u64>,
    /// Attachments of each message in the reader, by UID. Read once the body is here.
    attachments: HashMap<u32, Vec<AttachmentInfo>>,
    /// The message whose original is open in the dialog, by UID.
    original: Option<u32>,
    /// The messages of the open conversation, by UID. Bodies arrive separately.
    thread_msgs: BTreeMap<u32, Message>,
    /// The conversation was just opened, so its first load marks it read. Later loads don't,
    /// so a manual "Mark unread" sticks.
    mark_read_on_open: bool,
    /// A conversation waiting to be marked read after a delay: its thread, and when it opened.
    read_timer: Option<(u64, Instant)>,
    label_input: String,
    /// Whether the list of labels under the label box is showing.
    label_list_open: bool,
    /// IMAP commands issued this session, newest last.
    status: Status,
}

impl App {
    /// Takes what the update thread has reported since the last frame.
    fn poll_updates(&mut self) {
        while let Ok(event) = self.updates.events.try_recv() {
            self.update_state = match event {
                updates::Event::NotInstalled => UpdateState::NotInstalled,
                updates::Event::Checked { available: None } => UpdateState::UpToDate,
                updates::Event::Checked {
                    available: Some(version),
                } => UpdateState::Ready(version),
                updates::Event::Ready(version) => UpdateState::Ready(version),
                updates::Event::Failed(why) => UpdateState::Failed(why),
            };
            match &self.update_state {
                UpdateState::Ready(version) => {
                    let text = format!("FROG {version} is ready.");
                    self.status.set_condition("update", Level::Info, text);
                }
                _ => self.status.clear_condition("update"),
            }
        }
    }

    fn new(ctx: egui::Context, creds: Option<(String, String)>) -> Self {
        let settings_path = settings::default_path();
        let settings = settings_path
            .as_deref()
            .map(Settings::load_from)
            .unwrap_or_default();
        // The view shown at startup: the Inbox, All Mail, or the view last shown.
        let startup_filter = match settings.startup_view {
            StartupView::Inbox => Some(SystemLabel::Inbox.as_wire().to_string()),
            StartupView::AllMail => None,
            StartupView::Last => {
                (!settings.last_view.is_empty()).then(|| settings.last_view.clone())
            }
        };
        let default_sort = settings.default_sort;
        let updates = {
            let ctx = ctx.clone();
            updates::start(settings.auto_update, move || ctx.request_repaint())
        };
        ctx.set_theme(theme_preference(settings.theme));
        apply_accent(&ctx);
        apply_type(&ctx);
        apply_fonts(&ctx);
        let mut login = LoginForm {
            remember: settings.remember_password,
            ..Default::default()
        };
        let mut auto_login = None;
        if let Some(email) = &settings.email {
            login.email = email.clone();
            if settings.remember_password
                && let Some(password) = credentials::load_password(email)
            {
                if settings.auto_login {
                    auto_login = Some((email.clone(), password.clone()));
                }
                login.password = password;
            }
        }
        let (click_tx, click_rx) = std::sync::mpsc::channel();
        let (copy_tx, copy_rx) = std::sync::mpsc::channel();
        let mut app = Self {
            ctx,
            settings,
            settings_path,
            settings_open: false,
            log_open: false,
            help_open: false,
            account: None,
            credentials: None,
            storage: None,
            storage_open: false,
            storage_asked: Instant::now(),
            senders_open: false,
            senders: None,
            waiting_open: false,
            codes_open: false,
            codes: None,
            waiting: None,
            click_tx,
            click_rx,
            copy_tx,
            copy_rx,
            found_codes: HashMap::new(),
            label_cache: None,
            settings_pane: SettingsPane::General,
            notify_draft_always: String::new(),
            notify_draft_never: String::new(),
            body_clear: None,
            cache_check: CacheCheck::Idle,
            updates,
            update_state: UpdateState::Unknown,
            writer_check: None,
            writer_checking: false,
            server_check: None,
            server_checking: false,
            search_results: None,
            search_limit: SEARCH_ROWS,
            search_total: 0,
            search_asked: None,
            search_typed: None,
            search_now: false,
            auto_signin: false,
            layout_dirty: false,
            layout_saved: Instant::now(),
            crashed: None,
            title_for: None,
            cache_bytes: 0,
            cache_checked: None,
            link: None,
            connecting: false,
            connected: false,
            mailbox_total: 0,
            cached_count: 0,
            login,
            counts: Arc::default(),
            totals: (0, 0),
            known_labels: Arc::default(),
            window_rows: Vec::new(),
            pending_changes: 0,
            pending_threads: HashSet::new(),
            pending_note: String::new(),
            cache_opening: None,
            cache_slow_noted: false,
            window_start: 0,
            window_total: 0,
            window_filter: None,
            sent_window: None,
            sort: default_sort,
            check_anchor: None,
            label_open: HashSet::new(),
            view_stale: false,
            view_asked: Instant::now(),
            loading: None,
            idle_on: false,
            checking: false,
            auto_check: false,
            last_check: Instant::now(),
            requested_bodies: HashSet::new(),
            rendered: HashMap::new(),
            pending_link: None,
            search: String::new(),
            filter: startup_filter,
            checked: BTreeSet::new(),
            open_thread: None,
            thread_msgs: BTreeMap::new(),
            original: None,
            attachments: HashMap::new(),
            mark_read_on_open: false,
            read_timer: None,
            label_input: String::new(),
            label_list_open: false,
            status: Status::new(),
        };
        // Environment variables take precedence over a remembered password.
        let auto_signin = creds.is_none() && auto_login.is_some();
        if let Some((user, password)) = creds.or(auto_login) {
            app.auto_signin = auto_signin;
            app.start_gmail(user, password);
        }
        app
    }

    fn start_gmail(&mut self, user: String, password: String) {
        self.login.error = None;
        // Kept in memory only, for the session, so a crashed worker can be restarted.
        self.credentials = Some((user.clone(), password.clone()));
        self.account = Some(user.clone());
        if self.settings.email.as_deref() != Some(user.as_str()) {
            self.settings.email = Some(user.clone());
            self.save_settings();
        }
        self.connecting = true;
        self.cache_opening = Some(Instant::now());
        self.cache_slow_noted = false;
        self.status
            .set_condition("connection", Level::Info, "Connecting to Gmail…");
        self.status
            .set_condition("cache", Level::Info, "Opening the mail cache…");
        let body_cap = self.settings.body_cache_mib * 1024 * 1024;
        self.link = Some(worker::spawn_gmail(
            user,
            password,
            self.ctx.clone(),
            body_cap,
        ));
    }

    fn send(&self, cmd: Command) {
        if let Some(link) = &self.link {
            // Cache reads go to the reader thread when there is one, so they don't wait
            // behind the worker's network calls.
            let to = match &link.reads {
                Some(reads) if worker::is_cache_read(&cmd) => reads,
                _ => &link.commands,
            };
            let _ = to.send(cmd);
        }
    }

    /// Applies everything the worker has reported since the last frame.
    fn drain_events(&mut self) {
        let events: Vec<Event> = match &self.link {
            Some(link) => link.events.try_iter().collect(),
            None => return,
        };
        for ev in events {
            self.handle_event(ev);
        }
    }

    fn handle_event(&mut self, ev: Event) {
        match ev {
            Event::CacheReady => {
                self.cache_opening = None;
                self.status.clear_condition("cache");
            }
            Event::Connected => {
                self.connecting = false;
                self.connected = true;
                self.status.clear_condition("connection");
                self.loading = Some((0, 0));
                self.send(Command::Load {
                    limit: self.settings.page_size,
                });
            }
            Event::ConnectFailed(e) => {
                self.connecting = false;
                self.link = None;
                self.status.set_condition(
                    "connection",
                    Level::Error,
                    format!("Not connected: {e}"),
                );
                self.login.error = Some(e);
            }
            Event::Reset => {
                self.counts = Arc::default();
                self.label_cache = None;
                self.totals = (0, 0);
                self.cached_count = 0;
                self.change_list();
                self.thread_msgs.clear();
                self.requested_bodies.clear();
                self.rendered.clear();
                self.open_thread = None;
                self.checked.clear();
                self.view_stale = true;
            }
            Event::Progress { cached, total } => {
                self.cached_count = cached;
                self.mailbox_total = total;
                if self.loading.is_some() {
                    self.loading = Some((cached, total));
                }
                self.view_stale = true;
            }
            Event::Reconnecting => self.status.set_condition(
                "connection",
                Level::Warning,
                "Connection lost. Reconnecting…",
            ),
            Event::Reconnected => self.status.clear_condition("connection"),
            Event::LoadStarted { total } => self.loading = Some((self.cached_count, total)),
            Event::LoadFinished => {
                self.loading = None;
                self.last_check = Instant::now();
                self.view_stale = true;
            }
            Event::CheckFinished => {
                self.checking = false;
                self.last_check = Instant::now();
                self.view_stale = true;
            }
            Event::NewArrivals(msgs) => {
                if self.settings.notifications {
                    // The rules (never, do not disturb, quiet hours) decide per sender, at this hour.
                    let hour = chrono::Timelike::hour(&chrono::Local::now()) as u8;
                    let new: Vec<&Message> = msgs
                        .iter()
                        .filter(|m| !m.seen && m.labels.contains(SystemLabel::Inbox.as_wire()))
                        .filter(|m| self.settings.notifies_for(&m.from_email, hour))
                        .collect();
                    let items: Vec<notify::NewMail> = new
                        .iter()
                        .map(|m| notify::NewMail {
                            from: m.from.clone(),
                            subject: m.subject.clone(),
                        })
                        .collect();
                    // Clicking the notification opens the newest message in the batch.
                    let newest = new.iter().max_by_key(|m| m.when()).map(|m| m.thrid);
                    let tx = self.click_tx.clone();
                    let ctx = self.ctx.clone();
                    let on_click = move || {
                        if let Some(thrid) = newest {
                            let _ = tx.send(thrid);
                        }
                        ctx.request_repaint();
                    };
                    // A one-time code in the subject of a single new message can be copied from the
                    // notification.
                    let code = match new.as_slice() {
                        [only] => frog::otp::find(&only.subject).into_iter().next(),
                        _ => None,
                    };
                    let copy_tx = self.copy_tx.clone();
                    let copy_ctx = self.ctx.clone();
                    let on_copy = move || {
                        if let Some(code) = code.clone() {
                            let _ = copy_tx.send(code);
                        }
                        copy_ctx.request_repaint();
                    };
                    if let Err(e) = notify::new_mail(
                        &items,
                        self.settings.notification_detail,
                        new.len() == 1 && frog::otp::find(&new[0].subject).len() == 1,
                        on_click,
                        on_copy,
                    ) {
                        eprintln!("Could not show a notification: {e}");
                    }
                }
            }
            Event::Body { uid, raw } => {
                self.requested_bodies.remove(&uid);
                if let Some(m) = self.thread_msgs.get_mut(&uid) {
                    m.body = Some(raw);
                }
            }
            Event::Labels { updates, command } => {
                // Only the answer to a change we sent counts. Sync also reports label updates.
                // An empty command is a change the worker didn't send, for nothing cached.
                if command.starts_with("UID STORE") || command.is_empty() {
                    self.pending_changes = self.pending_changes.saturating_sub(1);
                    if self.pending_changes == 0 {
                        self.pending_threads.clear();
                    }
                }
                for u in updates {
                    if let Some(m) = self.thread_msgs.get_mut(&u.uid) {
                        m.labels = u.labels;
                        m.seen = u.seen;
                    }
                }
                if !command.is_empty() {
                    frog::log::log("IMAP", &command);
                }
                self.view_stale = true;
            }
            Event::CacheVerified {
                problems,
                repaired,
                remaining,
            } => {
                self.writer_checking = false;
                self.writer_check = Some(WriterCheck {
                    problems,
                    repaired,
                    remaining,
                });
            }
            Event::ServerChecked(check) => {
                self.server_checking = false;
                self.server_check = Some(check);
            }
            Event::Removed(uids) => {
                for uid in uids {
                    self.thread_msgs.remove(&uid);
                    self.requested_bodies.remove(&uid);
                    self.rendered.remove(&uid);
                }
                self.view_stale = true;
            }
            Event::IdleState(on) => self.idle_on = on,
            Event::LabelList(labels) => {
                self.known_labels = Arc::new(labels.into_iter().collect());
                self.label_cache = None;
            }
            Event::LabelCounts {
                labels,
                threads,
                unread,
            } => {
                self.counts = Arc::new(
                    labels
                        .into_iter()
                        .map(|(label, t, u)| (label, (t, u)))
                        .collect(),
                );
                self.label_cache = None;
                self.totals = (threads, unread);
            }
            Event::ThreadRange {
                filter,
                thrids,
                checked,
                ..
            } => {
                // A range for a list that has since changed is dropped.
                if filter == self.thread_filter() {
                    for thrid in thrids {
                        if checked {
                            self.checked.insert(thrid);
                        } else {
                            self.checked.remove(&thrid);
                        }
                    }
                }
            }
            Event::Largest(view) => self.storage = Some(Arc::new(view)),
            Event::Senders(list) => self.senders = Some(Arc::new(list)),
            Event::CodeMail(messages) => {
                let rows: Vec<SearchRow> = messages
                    .into_iter()
                    .filter_map(|c| {
                        let thrid = c.thrid;
                        let unread = !c.seen;
                        let attachments = c.attachment.unwrap_or(false);
                        Message::from_cached(c).map(|head| SearchRow {
                            head,
                            thrid,
                            count: 1,
                            unread,
                            attachments,
                        })
                    })
                    .collect();
                self.codes = Some(Arc::new(rows));
            }
            Event::Waiting(threads) => {
                let rows: Vec<SearchRow> = threads
                    .into_iter()
                    .filter_map(|(c, count)| {
                        let thrid = c.thrid;
                        let unread = !c.seen;
                        let attachments = c.attachment.unwrap_or(false);
                        Message::from_cached(c).map(|head| SearchRow {
                            head,
                            thrid,
                            count,
                            unread,
                            attachments,
                        })
                    })
                    .collect();
                self.waiting = Some(Arc::new(rows));
            }
            Event::Search { query, hits, total } => {
                self.search_total = total;
                let rows: Vec<SearchRow> = hits
                    .into_iter()
                    .filter_map(|c| {
                        let thrid = c.thrid;
                        let unread = !c.seen;
                        let attachments = c.attachment.unwrap_or(false);
                        Message::from_cached(c).map(|head| SearchRow {
                            head,
                            thrid,
                            count: 1,
                            unread,
                            attachments,
                        })
                    })
                    .collect();
                self.search_results = Some((query, Arc::new(rows)));
            }
            Event::Window {
                filter,
                order,
                start,
                threads,
                total,
            } => {
                // An answer for a list that has since changed is out of date, so it's dropped.
                if filter == self.thread_filter() && order == self.sort {
                    let threads: Vec<ThreadEntry> = threads
                        .into_iter()
                        .filter(|t| !self.pending_threads.contains(&t.thrid))
                        .collect();
                    self.window_filter = Some(filter);
                    self.window_start = start;
                    self.window_rows = threads;
                    self.window_total = total.saturating_sub(self.pending_threads.len());
                }
            }
            Event::Thread { thrid, messages } => {
                if self.open_thread == Some(thrid) {
                    // Bodies already fetched are kept: they aren't in the cache's headers.
                    let mut old = std::mem::take(&mut self.thread_msgs);
                    for mut m in messages {
                        if let Some(prev) = old.remove(&m.uid) {
                            m.body = prev.body;
                        }
                        self.thread_msgs.insert(m.uid, m);
                    }
                    let present = &self.thread_msgs;
                    self.rendered.retain(|uid, _| present.contains_key(uid));
                    if std::mem::take(&mut self.mark_read_on_open)
                        && self.thread_msgs.values().any(|m| !m.seen)
                    {
                        match self.settings.read_on_open {
                            ReadOnOpen::Immediately => self.set_read_state(vec![thrid], true),
                            ReadOnOpen::AfterDelay => {
                                self.read_timer = Some((thrid, Instant::now()));
                            }
                            ReadOnOpen::Never => {}
                        }
                    }
                }
            }
            Event::Error(e) => {
                self.checking = false;
                self.loading = None;
                self.pending_changes = 0;
                self.pending_threads.clear();
                self.view_stale = true;
                self.notice(Level::Error, e);
            }
            Event::Crashed(why) => {
                self.checking = false;
                self.loading = None;
                self.status
                    .set_condition("crash", Level::Error, why.clone());
                self.crashed = Some(why);
            }
        }
    }

    /// The threads the list shows: the search, if there is one, else the label.
    fn thread_filter(&self) -> ThreadFilter {
        let text = self.search.trim();
        if !text.is_empty() {
            return ThreadFilter::Search(text.to_string());
        }
        match &self.filter {
            None => ThreadFilter::All,
            Some(label) => ThreadFilter::Label(label.clone()),
        }
    }

    /// Drops the list rows, so the next list is read from the cache. The row numbers
    /// mean something else in the next list, so the shift-click anchor goes too.
    fn change_list(&mut self) {
        self.storage_open = false;
        self.senders_open = false;
        self.waiting_open = false;
        self.codes_open = false;
        self.search_asked = None;
        self.window_filter = None;
        self.window_rows.clear();
        self.window_total = 0;
        self.sent_window = None;
        self.check_anchor = None;
    }

    /// Checks or unchecks the threads in a range of the list, once the worker has them.
    fn request_thread_range(&mut self, start: usize, count: usize, checked: bool) {
        let filter = self.thread_filter();
        self.send(Command::ThreadRange {
            filter,
            order: self.sort,
            start,
            count,
            checked,
        });
    }

    /// Shows the threads with one label, or All Mail for `None`. Clears the search.
    fn set_label_filter(&mut self, key: Option<String>) {
        // Open the label's parents, so its row is visible in the sidebar.
        if let Some(label) = &key {
            self.label_open.extend(ancestor_paths(label));
        }
        // Remembered for the Last view at startup.
        let last = key.clone().unwrap_or_default();
        if self.settings.last_view != last {
            self.settings.last_view = last;
            self.save_settings();
        }
        self.filter = key;
        self.search.clear();
        self.change_list();
    }

    /// Marks conversations read or unread. The open conversation shows the change at once.
    /// The worker writes the cache before it talks to the server, and it handles requests
    /// in order, so the list refreshed after this reads the new state.
    fn set_read_state(&mut self, thrids: Vec<u64>, seen: bool) {
        if self.open_thread.is_some_and(|t| thrids.contains(&t)) {
            for m in self.thread_msgs.values_mut() {
                m.seen = seen;
            }
        }
        self.view_stale = true;
        self.send(Command::SetSeen { thrids, seen });
    }

    /// Marks the checked conversations, or else the open one, read or unread.
    fn apply_read_state(&mut self, seen: bool) {
        let thrids = self.target_thrids();
        if thrids.is_empty() {
            self.notice(
                Level::Warning,
                "Select a message or check some boxes first.",
            );
            return;
        }
        self.set_read_state(thrids, seen);
    }

    /// Sorts the thread list by `key`. Choosing the key already in use reverses the order.
    fn set_sort(&mut self, key: SortKey) {
        self.sort = if self.sort.key == key {
            ListOrder {
                key,
                descending: !self.sort.descending,
            }
        } else {
            // Dates start newest first; names start A to Z.
            ListOrder {
                key,
                descending: key == SortKey::Date,
            }
        };
        self.change_list();
    }

    /// The sort buttons above the thread list. The key in use shows its direction.
    fn sort_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.weak("Sort:");
            for (key, name) in [
                (SortKey::Date, "Date"),
                (SortKey::Sender, "Sender"),
                (SortKey::Subject, "Subject"),
            ] {
                let active = self.sort.key == key;
                let text = match (active, self.sort.descending) {
                    (true, true) => format!("{name} ▼"),
                    (true, false) => format!("{name} ▲"),
                    (false, _) => name.to_string(),
                };
                if ui
                    .selectable_label(active, text)
                    .on_hover_text("Click again to reverse the order")
                    .clicked()
                {
                    self.set_sort(key);
                }
            }
        });
    }

    /// Asks the worker for rows of the thread list, unless that exact range was just asked for.
    fn request_window(&mut self, start: usize, count: usize) {
        let filter = self.thread_filter();
        let key = (filter.clone(), self.sort, start, count);
        if self.sent_window.as_ref() == Some(&key) {
            return;
        }
        self.sent_window = Some(key);
        self.send(Command::Window {
            filter,
            order: self.sort,
            start,
            count,
        });
    }

    /// Opens a conversation. Its messages are read from the cache, and their bodies follow.
    /// Sends the search box's query to the cache, once for each change to it.
    fn refresh_search(&mut self, ctx: &egui::Context) {
        let query = search::parse(&self.search).query;
        if query.is_empty() || self.search_asked.as_ref() == Some(&query) {
            return;
        }
        let wait = search_wait(self.search_typed, self.search_now, Instant::now());
        if !wait.is_zero() {
            // Still typing: look again once the pause has passed.
            ctx.request_repaint_after(wait);
            return;
        }
        self.search_typed = None;
        self.search_now = false;
        if self.search_asked.as_ref() != Some(&query) {
            self.search_limit = SEARCH_ROWS;
        }
        self.search_asked = Some(query.clone());
        self.send(Command::Search {
            query,
            limit: self.search_limit,
        });
    }

    /// The search results: one row per matching message, newest first, drawn like the thread
    /// list. Clicking a title opens its conversation.
    fn search_list(&mut self, ui: &mut egui::Ui) {
        let parsed = search::parse(&self.search);
        let mut copy = false;
        ui.horizontal(|ui| {
            ui.heading(format!("Search: {}", self.search.trim()));
            copy = ui
                .button("Copy")
                .on_hover_text("Copy this search, to paste into Gmail's web search")
                .clicked();
        });
        if copy {
            ui.ctx().copy_text(self.search.trim().to_string());
            self.notice(Level::Success, "Copied the search to the clipboard.");
        }
        for warning in &parsed.warnings {
            ui.weak(format!("Ignored: {warning}"));
        }
        if parsed.query.is_empty() {
            ui.weak("Type words or operators, such as from:alice or has:attachment.");
            return;
        }
        let results = match &self.search_results {
            Some((query, rows)) if *query == parsed.query => Arc::clone(rows),
            _ => {
                ui.weak("Searching…");
                return;
            }
        };
        let mut load_more = false;
        ui.horizontal(|ui| {
            ui.weak(format!(
                "{} of {} messages, newest first. Only cached messages are searched.",
                results.len(),
                self.search_total.max(results.len())
            ));
            if self.search_total > results.len()
                && ui
                    .button(format!(
                        "Show {} more",
                        SEARCH_ROWS.min(self.search_total - results.len())
                    ))
                    .clicked()
            {
                load_more = true;
            }
        });
        if load_more {
            self.search_limit += SEARCH_ROWS;
            self.send(Command::Search {
                query: parsed.query.clone(),
                limit: self.search_limit,
            });
        }
        ui.separator();
        let row_height = ui.spacing().interact_size.y;
        let mut opened: Option<u64> = None;
        let mut clicked_label: Option<String> = None;
        let mut sender_search: Option<String> = None;
        let mut star_clicks: Vec<(u64, bool)> = Vec::new();
        egui::ScrollArea::vertical()
            .id_salt("search")
            .auto_shrink([false, false])
            .show_rows(ui, row_height, results.len(), |ui, range| {
                for row in &results[range] {
                    let selected = self.open_thread == Some(row.thrid);
                    let highlight = ui.painter().add(egui::Shape::Noop);
                    let view = RowView {
                        head: &row.head,
                        thrid: row.thrid,
                        count: row.count,
                        unread: row.unread,
                        attachments: row.attachments,
                        filter_label: None,
                        row_height,
                    };
                    let action = draw_thread_row(ui, &view, self.checked.contains(&row.thrid));
                    if let Some(state) = action.checked {
                        if state {
                            self.checked.insert(row.thrid);
                        } else {
                            self.checked.remove(&row.thrid);
                        }
                    }
                    if let Some(starred) = action.star {
                        star_clicks.push((row.thrid, starred));
                    }
                    if action.opened {
                        opened = Some(row.thrid);
                    }
                    if let Some(label) = action.label {
                        clicked_label = Some(label);
                    }
                    if action.search_sender.is_some() {
                        sender_search = action.search_sender;
                    }
                    paint_row_highlight(ui, highlight, action.rect, selected);
                }
            });
        for (thrid, starred) in star_clicks {
            self.set_star(thrid, starred);
        }
        if let Some(thrid) = opened {
            self.open_conversation(thrid);
        }
        if let Some(label) = clicked_label {
            self.set_label_filter(Some(label));
        }
        if let Some(address) = sender_search {
            self.search_from(&address);
        }
    }

    /// Marks the open conversation read once its delay has passed. Opening another one cancels it.
    fn run_read_timer(&mut self, ctx: &egui::Context) {
        let Some((thrid, since)) = self.read_timer else {
            return;
        };
        if self.open_thread != Some(thrid) {
            self.read_timer = None;
            return;
        }
        let delay = Duration::from_secs(self.settings.read_delay_secs);
        if since.elapsed() >= delay {
            self.read_timer = None;
            self.set_read_state(vec![thrid], true);
        } else {
            ctx.request_repaint_after(delay - since.elapsed());
        }
    }

    /// Opens the thread of each notification the user clicked, and brings the window forward.
    fn open_clicked_notifications(&mut self, ctx: &egui::Context) {
        while let Ok(thrid) = self.click_rx.try_recv() {
            self.open_conversation(thrid);
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        while let Ok(code) = self.copy_rx.try_recv() {
            ctx.copy_text(code);
            self.notice(Level::Success, "Copied the code to the clipboard.");
        }
    }

    /// Opens the storage view: the largest cached messages, biggest first.
    /// Opens the threads waiting for a reply: those whose newest message is yours.
    fn open_waiting(&mut self) {
        self.search.clear();
        self.change_list();
        self.waiting_open = true;
        if let Some(account) = self.account.clone() {
            self.send(Command::Waiting {
                account,
                limit: WAITING_ROWS,
            });
        }
    }

    /// The threads waiting for a reply, drawn like the thread list. Clicking a title opens it.
    fn waiting_list(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("Waiting for Reply");
            if ui.button("Refresh").clicked() {
                self.open_waiting();
            }
        });
        ui.weak("Threads whose newest cached message is yours, so no one has answered yet.");
        let Some(rows) = self.waiting.clone() else {
            ui.weak("Looking…");
            return;
        };
        self.thread_rows(ui, "waiting", rows);
    }

    /// Draws thread rows as the thread list does, with the same checkboxes, stars and clicks.
    fn thread_rows(&mut self, ui: &mut egui::Ui, id: &str, rows: Arc<Vec<SearchRow>>) {
        ui.separator();
        let row_height = ui.spacing().interact_size.y;
        let mut opened: Option<u64> = None;
        let mut clicked_label: Option<String> = None;
        let mut sender_search: Option<String> = None;
        let mut star_clicks: Vec<(u64, bool)> = Vec::new();
        egui::ScrollArea::vertical()
            .id_salt(id)
            .auto_shrink([false, false])
            .show_rows(ui, row_height, rows.len(), |ui, range| {
                for row in &rows[range] {
                    let selected = self.open_thread == Some(row.thrid);
                    let highlight = ui.painter().add(egui::Shape::Noop);
                    let view = RowView {
                        head: &row.head,
                        thrid: row.thrid,
                        count: row.count,
                        unread: row.unread,
                        attachments: row.attachments,
                        filter_label: None,
                        row_height,
                    };
                    let action = draw_thread_row(ui, &view, self.checked.contains(&row.thrid));
                    if let Some(state) = action.checked {
                        if state {
                            self.checked.insert(row.thrid);
                        } else {
                            self.checked.remove(&row.thrid);
                        }
                    }
                    if let Some(starred) = action.star {
                        star_clicks.push((row.thrid, starred));
                    }
                    if action.opened {
                        opened = Some(row.thrid);
                    }
                    if let Some(label) = action.label {
                        clicked_label = Some(label);
                    }
                    if action.search_sender.is_some() {
                        sender_search = action.search_sender;
                    }
                    paint_row_highlight(ui, highlight, action.rect, selected);
                }
            });
        for (thrid, starred) in star_clicks {
            self.set_star(thrid, starred);
        }
        if let Some(thrid) = opened {
            self.open_conversation(thrid);
        }
        if let Some(label) = clicked_label {
            self.set_label_filter(Some(label));
        }
        if let Some(address) = sender_search {
            self.search_from(&address);
        }
    }

    /// Opens the verification-code emails: messages whose subjects read like one-time codes.
    fn open_codes(&mut self) {
        self.search.clear();
        self.change_list();
        self.codes_open = true;
        self.send(Command::CodeMail { limit: SEARCH_ROWS });
    }

    /// The one-time code emails, to clear out. Check the ones to remove, then use Trash. Trash
    /// moves each whole thread, which is usually a single message for these.
    fn codes_list(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("Verification codes");
            if ui.button("Refresh").clicked() {
                self.open_codes();
            }
        });
        ui.weak("Messages whose subjects read like one-time code emails. Check the ones to clear, then use Trash.");
        let Some(rows) = self.codes.clone() else {
            ui.weak("Looking…");
            return;
        };
        self.thread_rows(ui, "codes", rows);
    }

    /// Opens the sender statistics: the senders with the most cached messages.
    fn open_senders(&mut self) {
        self.search.clear();
        self.change_list();
        self.senders_open = true;
        self.send(Command::Senders { limit: SENDER_ROWS });
    }

    /// The sender statistics: one row per sender, most messages first. A row searches for that
    /// sender's mail.
    /// Searches for every cached message from `address`, as the sender statistics do.
    fn search_from(&mut self, address: &str) {
        self.search = format!("from:{address}");
        self.settings.note_search(&self.search);
        self.save_settings();
        self.change_list();
    }

    fn senders_list(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("Sender Statistics");
            if ui.button("Refresh").clicked() {
                self.send(Command::Senders { limit: SENDER_ROWS });
            }
        });
        let Some(senders) = self.senders.clone() else {
            ui.weak("Counting…");
            return;
        };
        ui.weak("Cached messages per sender. Click a sender to search their mail.");
        ui.separator();
        let row_height = ui.spacing().interact_size.y;
        let mut search_for: Option<String> = None;
        egui::ScrollArea::vertical()
            .id_salt("senders")
            .auto_shrink([false, false])
            .show_rows(ui, row_height, senders.len(), |ui, range| {
                for sender in &senders[range] {
                    // The row's background goes first, so it can be filled in once the row's size
                    // is known. The whole row is the click target.
                    let background = ui.painter().add(egui::Shape::Noop);
                    let row = ui.horizontal(|ui| {
                        ui.set_min_width(ui.available_width());
                        ui.add_sized(
                            [64.0, row_height],
                            egui::Label::new(format!("{}", sender.messages)),
                        );
                        ui.weak(format!("{} unread", sender.unread));
                        ui.weak(list_date(sender.latest))
                            .on_hover_text(full_date(sender.latest));
                        let name = if sender.display.is_empty() || sender.display == sender.address
                        {
                            sender.address.clone()
                        } else {
                            format!("{} <{}>", sender.display, sender.address)
                        };
                        ui.label(name);
                    });
                    let response = ui.interact(
                        row.response.rect,
                        ui.scope_id().with(("sender", &sender.address)),
                        egui::Sense::click(),
                    );
                    let selected = self.search == format!("from:{}", sender.address);
                    let fill = if selected {
                        ui.visuals().selection.bg_fill
                    } else if response.hovered() {
                        ui.visuals().widgets.hovered.weak_bg_fill
                    } else {
                        egui::Color32::TRANSPARENT
                    };
                    ui.painter().set(
                        background,
                        egui::Shape::rect_filled(row.response.rect, 4.0, fill),
                    );
                    if response.clicked() {
                        search_for = Some(sender.address.clone());
                    }
                }
            });
        if let Some(address) = search_for {
            self.search = format!("from:{address}");
            self.settings.note_search(&self.search);
            self.save_settings();
            self.change_list();
        }
    }

    fn open_storage(&mut self) {
        self.search.clear();
        self.change_list();
        self.storage_open = true;
        self.storage_asked = Instant::now();
        self.send(Command::Largest {
            limit: STORAGE_ROWS,
        });
    }

    /// While sizes are still being backfilled, asks the cache again every few seconds.
    fn refresh_storage(&mut self, ctx: &egui::Context) {
        let complete = self.storage.as_ref().is_some_and(|v| v.sized >= v.total);
        if !self.storage_open || complete {
            return;
        }
        if self.storage_asked.elapsed() >= Duration::from_secs(3) {
            self.storage_asked = Instant::now();
            self.send(Command::Largest {
                limit: STORAGE_ROWS,
            });
        }
        ctx.request_repaint_after(Duration::from_secs(3));
    }

    /// The storage view. Each row shows a message's size and opens its thread.
    fn storage_list(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("Storage Helper");
            if ui.button("Refresh").clicked() {
                self.storage_asked = Instant::now();
                self.send(Command::Largest {
                    limit: STORAGE_ROWS,
                });
            }
        });
        let Some(view) = self.storage.clone() else {
            ui.weak("Loading…");
            return;
        };
        ui.weak(format!(
            "Sizes are known for {} of {} messages. The list fills in as the cache is checked.",
            view.sized, view.total
        ));
        ui.separator();
        let row_height = ui.text_style_height(&egui::TextStyle::Body) + 6.0;
        egui::ScrollArea::vertical()
            .id_salt("storage")
            .auto_shrink([false, false])
            .show_rows(ui, row_height, view.rows.len(), |ui, range| {
                for row in &view.rows[range] {
                    ui.horizontal(|ui| {
                        ui.add_sized([80.0, row_height], egui::Label::new(fmt_bytes(row.size)));
                        let subject = if row.subject.is_empty() {
                            "(no subject)"
                        } else {
                            row.subject.as_str()
                        };
                        if ui
                            .selectable_label(false, format!("{} — {}", row.from, subject))
                            .clicked()
                        {
                            self.open_conversation(row.thrid);
                        }
                        if row.attachment {
                            ui.weak("attachment");
                        }
                        if let Some(t) = row.received {
                            ui.weak(list_date(t)).on_hover_text(full_date(t));
                        }
                    });
                }
            });
    }

    fn open_conversation(&mut self, thrid: u64) {
        self.open_thread = Some(thrid);
        self.mark_read_on_open = true;
        self.read_timer = None;
        self.thread_msgs.clear();
        self.rendered.clear();
        self.requested_bodies.clear();
        self.attachments.clear();
        self.send(Command::Thread { thrid });
    }

    /// Re-reads the rows on screen and the open conversation after a change. Repeats are
    /// throttled, so a long load doesn't ask for a refresh on every batch.
    /// While the cache opens, a modal panel covers the window and says what's happening. Once the
    /// wait is long, the panel names the likely cause, so it isn't mistaken for a freeze.
    fn cache_overlay(&self, ctx: &egui::Context) {
        let Some(since) = self.cache_opening else {
            return;
        };
        let waited = since.elapsed();
        egui::Modal::new(egui::Id::unique("cache_loading"))
            .backdrop_color(egui::Color32::from_black_alpha(160))
            .show(ctx, |ui| {
                ui.set_width(380.0);
                ui.vertical_centered(|ui| {
                    ui.add_space(8.0);
                    ui.spinner();
                    ui.add_space(8.0);
                    ui.heading("Opening your mail cache");
                    ui.label(format!("Waiting {} s", waited.as_secs()));
                    if waited >= CACHE_SLOW_AFTER {
                        ui.add_space(8.0);
                        ui.label(
                            "Windows Defender may be scanning the cache file, which can take a \
                             minute or more. The list fills in when it's done.",
                        );
                    }
                    ui.add_space(8.0);
                });
            });
    }

    /// Tells the user when the cache is slow to open. On Windows that's often Defender scanning
    /// the file, which can take a minute or more, so the wait is explained rather than left.
    /// The bottom bar: the message that's showing, and the actions that go with it. An error
    /// has a × to dismiss it. Hovering the message lists every message that's showing.
    fn message_line(&mut self, ui: &mut egui::Ui) {
        let now = Instant::now();
        self.status.expire(now);
        // Draw again when the next notice runs out, so it clears on time.
        if let Some(at) = self.status.next_expiry() {
            ui.ctx()
                .request_repaint_after(at.saturating_duration_since(now));
        }
        let mut dismiss = None;
        let mut restart = false;
        let mut apply_update = false;
        ui.horizontal(|ui| {
            if let Some(shown) = self.status.current() {
                let label = ui.colored_label(
                    level_colour(ui, shown.level),
                    format!("{}{}", shown.level.prefix(), shown.text),
                );
                label.on_hover_ui(|ui| {
                    for message in self.status.all() {
                        ui.colored_label(
                            level_colour(ui, message.level),
                            format!("{}{}", message.level.prefix(), message.text),
                        );
                    }
                });
                if let Some(id) = shown.dismiss
                    && ui.small_button("×").on_hover_text("Dismiss").clicked()
                {
                    dismiss = Some(id);
                }
            }
            if self.crashed.is_some()
                && ui
                    .button("Restart")
                    .on_hover_text("Start the background work again. The cache is checked first.")
                    .clicked()
            {
                restart = true;
            }
            if matches!(self.update_state, UpdateState::Ready(_))
                && ui
                    .button("Restart to update")
                    .on_hover_text("Closes FROG, installs the update, and starts it again.")
                    .clicked()
            {
                apply_update = true;
            }
        });
        if let Some(id) = dismiss {
            self.status.dismiss(id);
        }
        if restart {
            self.restart_worker();
        }
        if apply_update {
            let _ = self.updates.commands.send(updates::Command::ApplyNow);
        }
    }

    /// Shows a message in the status bar, and writes it to the log.
    fn notice(&mut self, level: Level, text: impl Into<String>) {
        self.status.notify(Instant::now(), level, text);
    }

    fn watch_cache_open(&mut self) {
        let Some(since) = self.cache_opening else {
            return;
        };
        if since.elapsed() >= CACHE_SLOW_AFTER && !self.cache_slow_noted {
            self.cache_slow_noted = true;
            self.status.set_condition(
                "cache",
                Level::Warning,
                "Still opening the mail cache. An antivirus scan, such as Windows Defender, can \
                 slow this down. The list fills in when it's done.",
            );
        }
        // Keep the window looking while the cache is open, so the note appears on time.
        self.ctx.request_repaint_after(Duration::from_secs(1));
    }

    fn refresh_views(&mut self) {
        if !self.view_stale {
            return;
        }
        if self.view_asked.elapsed() < Duration::from_millis(250) {
            self.ctx.request_repaint_after(Duration::from_millis(250));
            return;
        }
        self.view_stale = false;
        self.view_asked = Instant::now();
        if let Some((_, _, start, count)) = self.sent_window.take() {
            self.request_window(start, count);
        }
        if let Some(thrid) = self.open_thread {
            self.send(Command::Thread { thrid });
        }
    }

    /// Asks the worker for a message's body unless it is already here or on its way.
    fn request_body(&mut self, uid: u32) {
        let has_body = self.thread_msgs.get(&uid).is_some_and(|m| m.body.is_some());
        if has_body || self.requested_bodies.contains(&uid) {
            return;
        }
        self.requested_bodies.insert(uid);
        self.send(Command::FetchBody { uid });
    }

    /// The conversations an action applies to: the checked ones, or else the open one.
    /// The labels the user can add: every label on the account except the system ones.
    fn user_label_names(&self) -> Vec<String> {
        self.label_cache
            .as_ref()
            .map(|c| c.counts.keys().cloned().collect())
            .unwrap_or_default()
    }

    fn target_thrids(&self) -> Vec<u64> {
        if !self.checked.is_empty() {
            self.checked.iter().copied().collect()
        } else {
            self.open_thread.into_iter().collect()
        }
    }

    /// Stars or unstars a thread. The rows that show it change at once, and the server is told
    /// next. Stars are thread-wide, like the other labels in the list.
    fn set_star(&mut self, thrid: u64, starred: bool) {
        for entry in &mut self.window_rows {
            if entry.thrid == thrid {
                mark_starred(&mut entry.head.labels, starred);
            }
        }
        if let Some((_, rows)) = &mut self.search_results
            && rows.iter().any(|r| r.thrid == thrid)
        {
            for row in Arc::make_mut(rows).iter_mut().filter(|r| r.thrid == thrid) {
                mark_starred(&mut row.head.labels, starred);
            }
        }
        if let Some(rows) = &mut self.waiting
            && rows.iter().any(|r| r.thrid == thrid)
        {
            for row in Arc::make_mut(rows).iter_mut().filter(|r| r.thrid == thrid) {
                mark_starred(&mut row.head.labels, starred);
            }
        }
        for message in self.thread_msgs.values_mut() {
            if message.thrid == thrid {
                mark_starred(&mut message.labels, starred);
            }
        }
        self.send(Command::Modify {
            thrids: vec![thrid],
            action: if starred {
                LabelAction::Add
            } else {
                LabelAction::Remove
            },
            labels: vec![SystemLabel::Starred.as_wire().to_string()],
        });
    }

    /// Applies a label change to the checked threads, or the open one if none are checked.
    fn apply(&mut self, action: LabelAction, labels: Vec<String>) {
        let thrids = self.target_thrids();
        if thrids.is_empty() {
            self.notice(
                Level::Warning,
                "Select a message or check some boxes first.",
            );
            return;
        }
        self.apply_to(thrids, action, labels);
    }

    /// Applies a label change to the given threads.
    fn apply_to(&mut self, thrids: Vec<u64>, action: LabelAction, labels: Vec<String>) {
        // Rows that leave this list are removed now, rather than when the server confirms.
        let leaves_list = action == LabelAction::Remove
            && matches!(&self.thread_filter(), ThreadFilter::Label(l) if labels.contains(l));
        if leaves_list {
            let before = self.window_rows.len();
            self.window_rows.retain(|r| !thrids.contains(&r.thrid));
            let removed = before - self.window_rows.len();
            self.window_total = self.window_total.saturating_sub(removed);
        }
        // A Trash click sends two requests (add \Trash, then remove \Inbox). The note names the
        // Trash request, and the second one doesn't replace it.
        let is_trash = labels.iter().any(|l| l == SystemLabel::Trash.as_wire());
        if is_trash || self.pending_changes == 0 {
            self.pending_note = if is_trash {
                "Moving to Trash…".into()
            } else if action == LabelAction::Remove {
                "Archiving…".into()
            } else {
                "Updating…".into()
            };
        }
        self.pending_changes += 1;
        self.pending_threads.extend(thrids.iter().copied());
        self.send(Command::Modify {
            thrids,
            action,
            labels,
        });
    }

    fn check_now(&mut self) {
        if !self.connected || self.checking || self.loading.is_some() {
            return;
        }
        self.checking = true;
        self.last_check = Instant::now();
        self.send(Command::CheckNew);
    }

    fn check_interval(&self) -> Duration {
        Duration::from_secs(self.settings.check_interval_secs)
    }

    fn save_settings(&mut self) {
        let Some(path) = self.settings_path.clone() else {
            return;
        };
        if let Err(e) = self.settings.save_to(&path) {
            self.notice(Level::Error, format!("Could not save settings: {e}"));
        }
    }

    /// Saves or forgets the password after a sign-in, according to the checkbox.
    fn remember_password(&mut self, user: &str, pass: &str) {
        self.settings.remember_password = self.login.remember;
        let result = if self.login.remember {
            credentials::save_password(user, pass)
        } else {
            credentials::forget_password(user)
        };
        if let Err(e) = result {
            self.notice(Level::Error, e);
        }
        self.save_settings();
    }

    /// Settings, in two panes: the controls, and the cache with its check.
    fn settings_window(&mut self, ctx: &egui::Context) {
        if !self.settings_open {
            return;
        }
        // A check that has finished is taken here, so its result shows as soon as it's ready.
        let finished = match &self.cache_check {
            CacheCheck::Running(rx) => rx.try_recv().ok(),
            _ => None,
        };
        if let Some(result) = finished {
            self.cache_check = CacheCheck::Done(result);
        }
        let cleared = self.body_clear.as_ref().and_then(|rx| rx.try_recv().ok());
        if let Some(result) = cleared {
            self.body_clear = None;
            let (level, text) = match result {
                Ok(removed) => (
                    Level::Success,
                    format!("Cleared {removed} cached message bodies."),
                ),
                Err(e) => (
                    Level::Error,
                    format!("Could not clear the cached bodies: {e}"),
                ),
            };
            self.notice(level, text);
        }
        if matches!(self.cache_check, CacheCheck::Running(_)) {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
        let mut open = true;
        let mut forget = false;
        let mut actions = CacheActions::default();
        egui::Window::new("Settings")
            .collapsible(false)
            .resizable(true)
            .default_size([620.0, 420.0])
            .open(&mut open)
            .show(ctx, |ui| {
                egui::Panel::left("settings_panes")
                    .resizable(false)
                    .default_size(150.0)
                    .show(ui, |ui| {
                        ui.selectable_value(
                            &mut self.settings_pane,
                            SettingsPane::General,
                            "General",
                        );
                        ui.selectable_value(
                            &mut self.settings_pane,
                            SettingsPane::Notifications,
                            "Notifications",
                        );
                        ui.selectable_value(&mut self.settings_pane, SettingsPane::Cache, "Cache");
                    });
                egui::CentralPanel::default().show(ui, |ui| match self.settings_pane {
                    SettingsPane::General => {
                        forget = self.general_settings(ui);
                    }
                    SettingsPane::Notifications => self.notification_settings(ui),
                    SettingsPane::Cache => {
                        actions = self.cache_settings(ui);
                    }
                });
            });
        if actions.verify {
            self.start_cache_check();
        }
        if actions.repair {
            self.writer_checking = true;
            self.writer_check = None;
            self.send(Command::VerifyCache);
        }
        if actions.server {
            self.server_checking = true;
            self.server_check = None;
            self.send(Command::VerifyServer);
        }
        if actions.clear {
            self.start_clear_bodies();
        }
        self.settings = std::mem::take(&mut self.settings).clamped();
        if !open {
            self.settings_open = false;
            self.login.remember = self.settings.remember_password;
            self.save_settings();
        }
    }

    /// The General pane. Returns whether "Forget saved password" was clicked.
    fn general_settings(&mut self, ui: &mut egui::Ui) -> bool {
        let mut forget = false;
        egui::Grid::new("settings_grid")
            .num_columns(2)
            .show(ui, |ui| {
                ui.label("Check for new mail every (seconds)");
                ui.add(
                    egui::DragValue::new(&mut self.settings.check_interval_secs)
                        .range(*CHECK_INTERVAL_RANGE.start()..=*CHECK_INTERVAL_RANGE.end()),
                );
                ui.end_row();

                ui.label("Messages per page");
                ui.add(
                    egui::DragValue::new(&mut self.settings.page_size)
                        .range(*PAGE_SIZE_RANGE.start()..=*PAGE_SIZE_RANGE.end()),
                );
                ui.end_row();
            });
        ui.add_space(8.0);
        ui.checkbox(
            &mut self.settings.remember_password,
            "Remember password on this computer",
        );
        ui.add_enabled(
            self.settings.remember_password,
            egui::Checkbox::new(
                &mut self.settings.auto_login,
                "Sign in automatically when the app starts",
            ),
        );
        ui.weak("The page size applies the next time the mailbox loads.");
        ui.add_space(8.0);
        ui.add_space(8.0);
        ui.label("Theme");
        let before_theme = self.settings.theme;
        ui.horizontal(|ui| {
            ui.radio_value(&mut self.settings.theme, Theme::System, "Follow the system");
            ui.radio_value(&mut self.settings.theme, Theme::Light, "Light");
            ui.radio_value(&mut self.settings.theme, Theme::Dark, "Dark");
        });
        if self.settings.theme != before_theme {
            self.ctx.set_theme(theme_preference(self.settings.theme));
        }
        ui.add_space(8.0);
        ui.label("Default sort for the thread list (changing it re-sorts the list now)");
        let before = self.settings.default_sort;
        ui.horizontal(|ui| {
            ui.radio_value(&mut self.settings.default_sort.key, SortKey::Date, "Date");
            ui.radio_value(
                &mut self.settings.default_sort.key,
                SortKey::Sender,
                "Sender",
            );
            ui.radio_value(
                &mut self.settings.default_sort.key,
                SortKey::Subject,
                "Subject",
            );
            ui.checkbox(&mut self.settings.default_sort.descending, "Descending");
        });
        if self.settings.default_sort != before {
            self.sort = self.settings.default_sort;
            self.change_list();
        }
        ui.add_space(8.0);
        ui.label("Start with");
        ui.horizontal(|ui| {
            ui.radio_value(&mut self.settings.startup_view, StartupView::Inbox, "Inbox");
            ui.radio_value(
                &mut self.settings.startup_view,
                StartupView::AllMail,
                "All Mail",
            );
            ui.radio_value(
                &mut self.settings.startup_view,
                StartupView::Last,
                "Last view",
            );
        });
        ui.add_space(8.0);
        ui.label("Reading font");
        let before = self.settings.reading_font;
        egui::ComboBox::from_id_salt("reading_font")
            .selected_text(reading_font_name(self.settings.reading_font))
            .show_ui(ui, |ui| {
                for font in [
                    settings::ReadingFont::Monospace,
                    settings::ReadingFont::Sans,
                    settings::ReadingFont::Serif,
                ] {
                    ui.selectable_value(
                        &mut self.settings.reading_font,
                        font,
                        reading_font_name(font),
                    );
                }
            });
        if self.settings.reading_font != before {
            self.save_settings();
        }
        ui.add_space(8.0);
        ui.label("Mark a conversation as read when it's opened");
        ui.horizontal(|ui| {
            ui.radio_value(
                &mut self.settings.read_on_open,
                ReadOnOpen::Immediately,
                "Immediately",
            );
            ui.radio_value(
                &mut self.settings.read_on_open,
                ReadOnOpen::AfterDelay,
                "After",
            );
            ui.add_enabled(
                self.settings.read_on_open == ReadOnOpen::AfterDelay,
                egui::DragValue::new(&mut self.settings.read_delay_secs)
                    .range(1..=60)
                    .suffix(" s"),
            );
            ui.radio_value(&mut self.settings.read_on_open, ReadOnOpen::Never, "Never");
        });
        ui.add_space(8.0);
        if let Some(email) = self.settings.email.clone()
            && ui.button("Forget saved password").clicked()
        {
            forget = true;
            if let Err(e) = credentials::forget_password(&email) {
                self.notice(Level::Error, e);
            }
        }
        ui.add_space(8.0);
        ui.label("Updates");
        let before_auto = self.settings.auto_update;
        ui.checkbox(
            &mut self.settings.auto_update,
            "Check for updates automatically (every six hours)",
        );
        if self.settings.auto_update != before_auto {
            let _ = self
                .updates
                .commands
                .send(updates::Command::SetAutomatic(self.settings.auto_update));
        }
        ui.horizontal(|ui| {
            let busy = matches!(self.update_state, UpdateState::Checking);
            if ui
                .add_enabled(!busy, egui::Button::new("Check now"))
                .clicked()
            {
                self.update_state = UpdateState::Checking;
                let _ = self.updates.commands.send(updates::Command::CheckNow);
            }
            match &self.update_state {
                UpdateState::Unknown => {}
                UpdateState::NotInstalled => {
                    ui.weak("Updates come with the installed app, not with this build.");
                }
                UpdateState::Checking => {
                    ui.spinner();
                    ui.label("Checking…");
                }
                UpdateState::UpToDate => {
                    ui.weak("FROG is up to date.");
                }
                UpdateState::Ready(version) => {
                    ui.weak(format!("Version {version} is downloaded."));
                }
                UpdateState::Failed(why) => {
                    ui.colored_label(egui::Color32::LIGHT_RED, why);
                }
            }
        });
        forget
    }

    /// The Notifications pane: whether to notify, do not disturb, quiet hours, and the sender lists.
    fn notification_settings(&mut self, ui: &mut egui::Ui) {
        ui.heading("Notifications");
        ui.checkbox(
            &mut self.settings.notifications,
            "Show desktop notifications for new mail",
        );
        ui.add_space(6.0);
        ui.checkbox(
            &mut self.settings.do_not_disturb,
            "Do not disturb (until turned off)",
        );
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.settings.quiet_hours, "Quiet hours, from");
            ui.add_enabled(
                self.settings.quiet_hours,
                egui::DragValue::new(&mut self.settings.quiet_start)
                    .range(0..=23)
                    .suffix(":00"),
            );
            ui.label("to");
            ui.add_enabled(
                self.settings.quiet_hours,
                egui::DragValue::new(&mut self.settings.quiet_end)
                    .range(0..=23)
                    .suffix(":00"),
            );
        });
        ui.weak("Local time. Quiet hours can cross midnight.");
        ui.add_space(8.0);
        ui.label("What a notification shows");
        ui.horizontal(|ui| {
            ui.radio_value(
                &mut self.settings.notification_detail,
                NotificationDetail::Full,
                "Sender and subject",
            );
            ui.radio_value(
                &mut self.settings.notification_detail,
                NotificationDetail::SenderOnly,
                "Sender only",
            );
            ui.radio_value(
                &mut self.settings.notification_detail,
                NotificationDetail::Hidden,
                "Only that mail arrived",
            );
        });
        ui.weak(
            "Notifications can show on a locked screen. Choose a level that suits where you are.",
        );
        ui.add_space(8.0);
        sender_list(
            ui,
            "Always notify from",
            "Mail from these senders notifies even when do not disturb or quiet hours are on.",
            "always_from",
            &mut self.settings.notify_always_from,
            &mut self.notify_draft_always,
        );
        ui.add_space(8.0);
        sender_list(
            ui,
            "Never notify from",
            "Mail from these senders never notifies.",
            "never_from",
            &mut self.settings.notify_never_from,
            &mut self.notify_draft_never,
        );
    }

    /// The Cache pane: where the cache is, how big, its size limit, and the verify and clear
    /// buttons. Returns whether verify and clear were clicked.
    fn cache_settings(&mut self, ui: &mut egui::Ui) -> CacheActions {
        ui.heading("Cache");
        match self
            .account
            .as_deref()
            .and_then(frog::store::account_cache_path)
        {
            Some(path) => {
                ui.label(format!("File: {}", path.display()));
                ui.label(format!("Size: {}", fmt_bytes(cache_file_bytes(&path))));
            }
            None => {
                ui.weak("Sign in to see the cache.");
            }
        }
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.label("Keep message bodies up to (MB)");
            ui.add(
                egui::DragValue::new(&mut self.settings.body_cache_mib)
                    .range(64..=65_536)
                    .speed(16.0),
            );
        });
        ui.weak(
            "The limit applies the next time you sign in. Least recently read bodies go first.",
        );
        let clear_clicked = ui
            .add_enabled(
                self.account.is_some() && self.body_clear.is_none(),
                egui::Button::new("Clear cache bodies"),
            )
            .on_hover_text(
                "Removes the stored message bodies. Headers and the list stay, and bodies are fetched again when opened. The file may not shrink until SQLite reuses the space.",
            )
            .clicked();
        ui.add_space(8.0);
        ui.label(
            "Verify checks the cache's structure, and that each thread summary agrees with the \
             messages it's built from. It only reads the cache.",
        );
        let running = matches!(self.cache_check, CacheCheck::Running(_));
        let verify = ui
            .add_enabled(
                !running && self.account.is_some(),
                egui::Button::new("Verify cache"),
            )
            .clicked();
        ui.add_space(6.0);
        match &self.cache_check {
            CacheCheck::Idle => {}
            CacheCheck::Running(_) => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Checking…");
                });
            }
            CacheCheck::Done(Ok(report)) => {
                if report.physical.is_empty() && report.logical.is_empty() {
                    ui.label("The cache is consistent.");
                } else {
                    ui.colored_label(egui::Color32::LIGHT_RED, "Problems found:");
                    for problem in report.physical.iter().chain(&report.logical) {
                        ui.label(format!("• {problem}"));
                    }
                }
            }
            CacheCheck::Done(Err(e)) => {
                ui.colored_label(
                    egui::Color32::LIGHT_RED,
                    format!("Could not check the cache: {e}"),
                );
            }
        }
        let mut actions = CacheActions {
            verify,
            clear: clear_clicked,
            ..CacheActions::default()
        };

        ui.add_space(8.0);
        ui.label(
            "Verify and repair also checks the search index, which Verify can't. Anything that \
             disagrees with the messages is rebuilt from them. Message data is not changed.",
        );
        let busy = self.writer_checking || self.account.is_none() || !self.connected;
        actions.repair = ui
            .add_enabled(!busy, egui::Button::new("Verify and repair"))
            .on_disabled_hover_text("Connect to your account first.")
            .clicked();
        if self.writer_checking {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Checking…");
            });
        } else if let Some(result) = &self.writer_check {
            if result.problems.is_empty() {
                ui.label("The cache is consistent.");
            } else {
                ui.colored_label(egui::Color32::LIGHT_RED, "Found:");
                for problem in &result.problems {
                    ui.label(format!("• {problem}"));
                }
                if result.repaired {
                    ui.label("Rebuilt the summaries and the search index from the messages.");
                }
            }
            if !result.remaining.is_empty() {
                ui.colored_label(egui::Color32::LIGHT_RED, "Still wrong:");
                for problem in &result.remaining {
                    ui.label(format!("• {problem}"));
                }
            }
        }

        ui.add_space(8.0);
        ui.label(
            "Check against server lists every message the server has, and compares that with \
             the cache. Messages the server no longer has are removed from the cache. Messages \
             the cache lacks are fetched in the background.",
        );
        actions.server = ui
            .add_enabled(!busy, egui::Button::new("Check against server"))
            .on_disabled_hover_text("Connect to your account first.")
            .clicked();
        if self.server_checking {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Comparing with the server…");
            });
        } else if let Some(check) = &self.server_check {
            if check.removed == 0 && check.queued == 0 {
                ui.label(format!(
                    "In sync: the server and the cache both have {} messages.",
                    check.server
                ));
            } else {
                ui.label(format!(
                    "The server has {} messages, and the cache had {} of them.",
                    check.server, check.cached
                ));
                if check.removed > 0 {
                    ui.label(format!(
                        "Removed {} messages the server no longer has.",
                        check.removed
                    ));
                }
                if check.queued > 0 {
                    ui.label(format!(
                        "Fetching the headers of {} messages the cache lacked.",
                        check.queued
                    ));
                }
            }
        }
        actions
    }

    /// Removes the cached message bodies, on a background thread with its own connection.
    fn start_clear_bodies(&mut self) {
        let Some(path) = self
            .account
            .as_deref()
            .and_then(frog::store::account_cache_path)
        else {
            return;
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let result = frog::store::Store::open(&path)
                .and_then(|mut store| store.clear_bodies())
                .map_err(|e| e.to_string());
            let _ = tx.send(result);
            ctx.request_repaint();
        });
        self.body_clear = Some(rx);
    }

    /// Runs the cache check on a background thread, on its own read-only connection, so the
    /// window and the list stay responsive while it runs.
    fn start_cache_check(&mut self) {
        let Some(path) = self
            .account
            .as_deref()
            .and_then(frog::store::account_cache_path)
        else {
            return;
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let result = frog::store::Store::open_reader(&path)
                .and_then(|store| store.check())
                .map_err(|e| e.to_string());
            let _ = tx.send(result);
            ctx.request_repaint();
        });
        self.cache_check = CacheCheck::Running(rx);
    }

    fn login_dialog(&mut self, ui: &mut egui::Ui) {
        let busy = self.connecting;
        ui.vertical_centered(|ui| {
            ui.add_space(ui.available_height() * 0.2);
            ui.heading("Sign in to Gmail");
            ui.add_space(12.0);
            ui.set_max_width(360.0);

            ui.label("Email");
            let email = ui.add_enabled(
                !busy,
                egui::TextEdit::singleline(&mut self.login.email)
                    .hint_text("you@gmail.com")
                    .desired_width(f32::INFINITY),
            );
            ui.add_space(6.0);

            ui.label("App password");
            let password = ui.add_enabled(
                !busy,
                egui::TextEdit::singleline(&mut self.login.password)
                    .password(true)
                    .hint_text("16-character app password")
                    .desired_width(f32::INFINITY),
            );
            ui.weak("Needs 2-Step Verification. Create one under Google Account > Security > App passwords.");
            ui.checkbox(&mut self.login.remember, "Remember password on this computer");
            ui.add_space(10.0);

            let can_submit = !busy
                && !self.login.email.trim().is_empty()
                && !self.login.password.is_empty();
            let submit = ui.add_enabled(can_submit, egui::Button::new("Sign in"));
            let enter = (email.lost_focus() || password.lost_focus())
                && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if (submit.clicked() || enter) && can_submit {
                let user = self.login.email.trim().to_string();
                let pass = self.login.password.clone();
                self.remember_password(&user, &pass);
                self.auto_signin = false;
                self.start_gmail(user, pass);
            }

            if busy {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.spinner();
                    let text = if self.auto_signin {
                        format!("Signing in automatically as {}…", self.login.email.trim())
                    } else {
                        "Connecting…".to_string()
                    };
                    ui.label(text);
                });
            }
            if let Some(err) = &self.login.error {
                ui.add_space(8.0);
                ui.colored_label(egui::Color32::LIGHT_RED, err);
            }
        });
    }

    /// Where this account's cache file lives, if the account is known.
    fn cache_path(&self) -> Option<PathBuf> {
        self.account
            .as_deref()
            .and_then(frog::store::account_cache_path)
    }

    /// Starts a new worker after the old one crashed. The cache is checked on the way in,
    /// since the crashed worker didn't close it cleanly.
    fn restart_worker(&mut self) {
        let Some((user, password)) = self.credentials.clone() else {
            self.notice(Level::Warning, "Sign in again to restart.");
            return;
        };
        self.crashed = None;
        self.status.clear_condition("crash");
        // Dropping the old link ends the old threads, once they notice.
        self.link = None;
        self.change_list();
        self.thread_msgs.clear();
        self.rendered.clear();
        self.requested_bodies.clear();
        self.open_thread = None;
        self.start_gmail(user, password);
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if let Some((loaded, total)) = self.loading {
                ui.spinner();
                if total == 0 {
                    ui.label("Loading messages…");
                } else {
                    ui.label(format!("Loading messages… {loaded} of {total}"));
                }
            } else {
                let busy = self.checking;
                let check = ui.add_enabled(!busy, egui::Button::new("Check for new"));
                if check.clicked() {
                    self.check_now();
                }
                if self.checking {
                    ui.spinner();
                    ui.label("Checking…");
                }
                if !self.idle_on {
                    ui.checkbox(&mut self.auto_check, "Check every 60s");
                }
            }

            let cached = ui.label(format!(
                "{} cached ({}) / {} in mailbox",
                self.cached_count,
                fmt_bytes(self.cache_bytes),
                self.mailbox_total
            ));
            if let Some(path) = self.cache_path() {
                cached.on_hover_text(format!("Cache file: {}", path.display()));
            }
            if self.cached_count < self.mailbox_total {
                ui.spinner();
                let fraction = self.cached_count as f32 / self.mailbox_total.max(1) as f32;
                ui.add(
                    egui::ProgressBar::new(fraction)
                        .desired_width(200.0)
                        .text(format!(
                            "Caching headers {} of {}",
                            self.cached_count, self.mailbox_total
                        )),
                );
            }

            // Right-aligned: the first button added sits at the far right.
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Settings").clicked() {
                    self.settings_open = true;
                }
                if ui.button("Log").clicked() {
                    self.log_open = !self.log_open;
                }
                if ui.button("Help").clicked() {
                    self.help_open = true;
                }
            });
        });
    }

    /// Pins a label to the top of the sidebar, or unpins it.
    fn toggle_favorite(&mut self, key: &str) {
        let favs = &mut self.settings.favorite_labels;
        if let Some(i) = favs.iter().position(|f| f == key) {
            favs.remove(i);
        } else {
            favs.push(key.to_string());
        }
        self.save_settings();
    }

    /// One sidebar row: a favorite toggle, then the label, which filters the list.
    /// `key` is `None` for All Mail, which can't be favorited.
    /// `count` is (threads with the label, of those unread).
    /// One row in the sidebar. Returns whether its arrow was clicked, for a row with children.
    fn label_row(
        &mut self,
        ui: &mut egui::Ui,
        key: Option<&str>,
        name: &str,
        count: (usize, usize),
        gutter: Gutter,
    ) -> bool {
        let is_fav = key.is_some_and(|k| self.settings.favorite_labels.iter().any(|f| f == k));
        // While a search is typed, the search is the view, so no label is shown as selected.
        let selected = self.search.trim().is_empty()
            && !self.storage_open
            && !self.senders_open
            && !self.waiting_open
            && self.filter.as_deref() == key;
        let mut toggle = false;
        let mut arrow_clicked = false;
        ui.horizontal(|ui| {
            // Truncate to the space the sidebar has, so a long name can't stop it shrinking.
            let width = ui.available_width().max(40.0);
            let height = ui.spacing().interact_size.y;
            let (threads, unread) = count;
            let text = format!("{name} ({unread}/{threads})");
            let hover = format!("{name}: {unread} unread of {threads} threads");
            let highlight = ui.painter().add(egui::Shape::Noop);
            // The highlight covers the arrow too, so a selected parent's arrow is in the band.
            let frame = egui::Frame::new()
                .fill(egui::Color32::TRANSPARENT)
                .corner_radius(4)
                .show(ui, |ui| {
                    ui.set_min_size(egui::vec2(width, height));
                    ui.set_max_width(width);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        // The accent bar sits at the left edge, so the content starts after it.
                        match gutter {
                            Gutter::None => ui.add_space(LABEL_INSET),
                            Gutter::Leaf => ui.add_space(BAR_CLEAR + ARROW_GUTTER),
                            Gutter::Parent { open } => {
                                ui.add_space(BAR_CLEAR);
                                let arrow = if open { "▾" } else { "▸" };
                                let text = egui::RichText::new(arrow).size(ARROW_TEXT);
                                let button = ui.add_sized(
                                    [ARROW_GUTTER, height],
                                    egui::Button::new(text).frame(false),
                                );
                                arrow_clicked = button.clicked();
                            }
                        }
                        ui.add(egui::Label::new(text).truncate());
                    });
                });
            // The label is clickable everywhere except the arrow.
            let mut label_area = frame.response.rect;
            if matches!(gutter, Gutter::Parent { .. }) {
                label_area.min.x += BAR_CLEAR + ARROW_GUTTER;
            }
            let response = ui
                .interact(
                    label_area,
                    ui.scope_id().with(("label", key.unwrap_or(name))),
                    egui::Sense::click(),
                )
                .on_hover_text(hover);
            paint_row_highlight(ui, highlight, frame.response.rect, selected);
            if response.clicked() {
                self.set_label_filter(key.map(str::to_owned));
            }
            // Right-click toggles the favourite. All Mail has no menu, since it can't be one.
            if key.is_some() {
                response.context_menu(|ui| {
                    let text = if is_fav {
                        "Remove from favorites"
                    } else {
                        "Add to favorites"
                    };
                    if ui.button(text).clicked() {
                        toggle = true;
                        ui.close();
                    }
                });
            }
        });
        if toggle && let Some(k) = key {
            self.toggle_favorite(k);
        }
        arrow_clicked
    }

    /// One saved search in the sidebar. Clicking it runs the search, and the list follows the
    /// cache as it changes. Returns whether the user asked to remove it.
    fn search_row(&mut self, ui: &mut egui::Ui, text: &str) -> bool {
        let selected = self.search.trim() == text;
        let width = ui.available_width().max(40.0);
        let height = ui.spacing().interact_size.y;
        let highlight = ui.painter().add(egui::Shape::Noop);
        let frame = egui::Frame::new()
            .fill(egui::Color32::TRANSPARENT)
            .corner_radius(4)
            .show(ui, |ui| {
                ui.set_min_size(egui::vec2(width, height));
                ui.set_max_width(width);
                ui.horizontal(|ui| {
                    ui.add_space(LABEL_INSET);
                    ui.add(egui::Label::new(text).truncate());
                });
            });
        let response = ui
            .interact(
                frame.response.rect,
                ui.scope_id().with(("search", text)),
                egui::Sense::click(),
            )
            .on_hover_text(format!("Search: {text}"));
        paint_row_highlight(ui, highlight, frame.response.rect, selected);
        if response.clicked() {
            self.search = text.to_string();
            self.change_list();
        }
        let mut remove = false;
        response.context_menu(|ui| {
            if ui.button("Remove saved search").clicked() {
                remove = true;
                ui.close();
            }
        });
        remove
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        // Shared handles, so the rows can call `&mut self` methods without copying the labels.
        let counts = Arc::clone(&self.counts);
        let known = Arc::clone(&self.known_labels);
        egui::ScrollArea::vertical()
            .id_salt("sidebar")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                section_heading(ui, "Search");
                let search = ui.add(
                    egui::TextEdit::singleline(&mut self.search)
                        .hint_text("Search mail")
                        .desired_width(f32::INFINITY),
                );
                if search.changed() {
                    self.search_typed = Some(Instant::now());
                    self.search_now = false;
                    self.change_list();
                }
                // Leaving the box, or pressing Enter in it, counts as running the search: it's
                // sent at once, rather than after the pause.
                if search.lost_focus() {
                    self.search_now = true;
                    let text = self.search.clone();
                    self.settings.note_search(&text);
                    self.save_settings();
                }
                let text = self.search.trim().to_string();
                let saveable = !text.is_empty()
                    && !self.settings.saved_searches.contains(&text)
                    && self.settings.saved_searches.len() < settings::MAX_SAVED_SEARCHES;
                let save = ui
                    .add_enabled(saveable, egui::Button::new("Save search"))
                    .on_disabled_hover_text(
                        "Type a search that isn't saved yet. Up to 10 are kept.",
                    );
                if save.clicked() && self.settings.save_search(&text) {
                    self.save_settings();
                }

                let active = self.search.trim().to_string();
                let recent = self.settings.recent_searches.clone();
                {
                    if self.settings.saved_searches.is_empty()
                        && active.is_empty()
                        && recent.is_empty()
                    {
                        ui.weak("Saved and recent searches appear here.");
                    }
                    let searches = self.settings.saved_searches.clone();
                    let mut remove: Option<usize> = None;
                    for (i, text) in searches.iter().enumerate() {
                        if self.search_row(ui, text) {
                            remove = Some(i);
                        }
                    }
                    if let Some(i) = remove {
                        self.settings.saved_searches.remove(i);
                        self.save_settings();
                    }
                    // The search on screen, in small type under the saved ones.
                    if !active.is_empty() {
                        ui.small(format!("Showing: {active}"));
                    }
                    if !recent.is_empty() {
                        // Indented under the Search heading, so it reads as part of the section.
                        ui.indent("recent_searches_group", |ui| {
                            egui::CollapsingHeader::new("Most recent")
                                .id_salt("recent_searches")
                                .default_open(false)
                                .show(ui, |ui| {
                                    for text in &recent {
                                        let selected = active == *text;
                                        if ui.selectable_label(selected, text).clicked() {
                                            self.search = text.clone();
                                            self.settings.note_search(text);
                                            self.save_settings();
                                            self.change_list();
                                        }
                                    }
                                });
                        });
                    }
                }
                // The divider comes after the search section, above the favourites and mailboxes.
                ui.separator();

                let favorites = self.settings.favorite_labels.clone();
                if !favorites.is_empty() {
                    section_heading(ui, "Favorites");
                    for key in &favorites {
                        let count = counts.get(key).copied().unwrap_or((0, 0));
                        self.label_row(ui, Some(key), &display_label(key), count, Gutter::None);
                    }
                    ui.separator();
                }

                section_heading(ui, "Mailboxes");
                for (name, key) in MAILBOXES {
                    let count = match key {
                        None => self.totals,
                        Some(k) => counts.get(k).copied().unwrap_or((0, 0)),
                    };
                    self.label_row(ui, key, name, count, Gutter::None);
                }
                ui.separator();
                section_heading(ui, "Tools");
                // A tool is a view, like a mailbox: it's highlighted while it's the one shown.
                let helper_open = self.storage_open && self.search.trim().is_empty();
                if ui.selectable_label(helper_open, "Storage Helper").clicked() {
                    self.open_storage();
                }
                let stats_open = self.senders_open && self.search.trim().is_empty();
                if ui
                    .selectable_label(stats_open, "Sender Statistics")
                    .clicked()
                {
                    self.open_senders();
                }
                let waiting_open = self.waiting_open && self.search.trim().is_empty();
                if ui
                    .selectable_label(waiting_open, "Waiting for Reply")
                    .clicked()
                {
                    self.open_waiting();
                }
                let codes_open = self.codes_open && self.search.trim().is_empty();
                if ui
                    .selectable_label(codes_open, "Verification codes")
                    .on_hover_text("Messages that look like one-time code emails, to clear out")
                    .clicked()
                {
                    self.open_codes();
                }

                // The label tree is built once per change to the labels or their counts, not per
                // frame. It's taken out while it's drawn, since drawing needs `&mut self`.
                if self.label_cache.is_none() {
                    // Labels from the server, plus any seen in the cache, with counts.
                    let mut user: BTreeMap<String, (usize, usize)> = counts
                        .iter()
                        .filter(|(k, _)| !k.starts_with('\\'))
                        .map(|(k, c)| (k.clone(), *c))
                        .collect();
                    for label in known.iter() {
                        user.entry(label.clone()).or_insert((0, 0));
                    }
                    let tree = label_tree(user.keys());
                    self.label_cache = Some(LabelCache { tree, counts: user });
                }
                if let Some(cache) = self.label_cache.take() {
                    if !cache.counts.is_empty() {
                        ui.separator();
                        section_heading(ui, "Labels");
                        self.label_tree(ui, &cache.tree, &cache.counts, "");
                    }
                    self.label_cache = Some(cache);
                }
            });
    }

    /// The label tree: a label with sub-labels opens to show them, and its own row comes first.
    fn label_tree(
        &mut self,
        ui: &mut egui::Ui,
        node: &LabelNode,
        counts: &BTreeMap<String, (usize, usize)>,
        path: &str,
    ) {
        for (segment, child) in &node.children {
            let child_path = if path.is_empty() {
                segment.clone()
            } else {
                format!("{path}/{segment}")
            };
            let count = child
                .label
                .as_ref()
                .and_then(|l| counts.get(l))
                .copied()
                .unwrap_or((0, 0));
            // Every row starts with the same gutter, so the names at one level line up.
            // A parent's arrow sits in that gutter, and leaves leave it empty.
            let open = self.label_open.contains(&child_path);
            let mut arrow_clicked = false;
            ui.horizontal(|ui| match &child.label {
                Some(raw) => {
                    let gutter = if child.children.is_empty() {
                        Gutter::Leaf
                    } else {
                        Gutter::Parent { open }
                    };
                    arrow_clicked = self.label_row(ui, Some(raw.as_str()), segment, count, gutter);
                }
                None => {
                    // A path with no label of its own: its arrow and name, with nothing to select.
                    let height = ui.spacing().interact_size.y;
                    let arrow = if open { "▾" } else { "▸" };
                    let text = egui::RichText::new(arrow).size(ARROW_TEXT);
                    arrow_clicked = ui
                        .add_sized([ARROW_GUTTER, height], egui::Button::new(text).frame(false))
                        .clicked();
                    ui.weak(segment.as_str());
                }
            });
            if arrow_clicked {
                if open {
                    self.label_open.remove(&child_path);
                } else {
                    self.label_open.insert(child_path.clone());
                }
            }
            if open && !child.children.is_empty() {
                ui.indent(child_path.as_str(), |ui| {
                    self.label_tree(ui, child, counts, &child_path)
                });
            }
        }
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            self.select_all_box(ui);
            ui.separator();
            self.action_buttons(ui);
        });
    }

    /// The actions on checked threads. With none checked they're shown, but disabled, so it's
    /// clear what's there.
    fn action_buttons(&mut self, ui: &mut egui::Ui) {
        let enabled = !self.checked.is_empty();
        ui.add_enabled_ui(enabled, |ui| self.action_group(ui));
        if !enabled {
            ui.weak("Check threads to act on them.");
        }
    }

    fn action_group(&mut self, ui: &mut egui::Ui) {
        // The buttons are in three groups: moving mail, read state, and labels.
        toolbar_group(ui, |ui| {
            if ui
                .button("Archive")
                .on_hover_text("Remove \\Inbox")
                .clicked()
            {
                self.apply(
                    LabelAction::Remove,
                    vec![SystemLabel::Inbox.as_wire().into()],
                );
            }
            // Trash adds \Trash and removes \Inbox, as Gmail's web app does. Adding \Trash alone
            // leaves the message in the Inbox.
            if ui
                .button("Trash")
                .on_hover_text("Move to Trash: add \\Trash and remove \\Inbox")
                .clicked()
            {
                self.apply(LabelAction::Add, vec![SystemLabel::Trash.as_wire().into()]);
                self.apply(
                    LabelAction::Remove,
                    vec![SystemLabel::Inbox.as_wire().into()],
                );
            }
            if ui.button("Star").on_hover_text("Add \\Starred").clicked() {
                self.apply(
                    LabelAction::Add,
                    vec![SystemLabel::Starred.as_wire().into()],
                );
            }
        });
        toolbar_group(ui, |ui| {
            if ui.button("Mark read").clicked() {
                self.apply_read_state(true);
            }
            if ui.button("Mark unread").clicked() {
                self.apply_read_state(false);
            }
        });
        toolbar_group(ui, |ui| {
            // Existing labels, to choose from. A label is taken off a conversation with the × on its
            // chip in the conversation view.
            // Type to filter the list. Enter takes the first match, and a click takes any one.
            let names = self.user_label_names();
            let query = self.label_input.trim().to_lowercase();
            let matches: Vec<String> = names
                .iter()
                .filter(|n| query.is_empty() || n.to_lowercase().contains(&query))
                .take(12)
                .cloned()
                .collect();
            let edit = ui.add_enabled(
                !names.is_empty(),
                egui::TextEdit::singleline(&mut self.label_input)
                    .id_salt("add_label")
                    .hint_text("Type a label")
                    .desired_width(160.0),
            );
            let enter = edit.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if enter
                && !names.contains(&self.label_input)
                && let Some(first) = matches.first()
            {
                self.label_input = first.clone();
            }
            // The list stays open while it's used. Clicking an item takes the focus from the box,
            // so the list can't depend on the box having focus.
            if edit.gained_focus() || edit.changed() {
                self.label_list_open = true;
            }
            let escape = edit.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape));
            let mut picked: Option<String> = None;
            let open = self.label_list_open && !matches.is_empty();
            let list = egui::Popup::from_response(&edit)
                .open(open)
                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                .show(|ui| {
                    for name in &matches {
                        if ui
                            .selectable_label(self.label_input == *name, name)
                            .clicked()
                        {
                            picked = Some(name.clone());
                        }
                    }
                });
            let clicked_away = ui.input(|i| i.pointer.any_pressed())
                && !edit.contains_pointer()
                && !list.is_some_and(|l| l.response.contains_pointer());
            let closing = picked.is_some() || escape || clicked_away;
            if let Some(name) = picked {
                self.label_input = name;
            }
            if closing {
                self.label_list_open = false;
            }
            let has_choice = names.contains(&self.label_input);
            if ui
                .add_enabled(has_choice, egui::Button::new("Add label"))
                .clicked()
            {
                let label = self.label_input.clone();
                self.apply(LabelAction::Add, vec![label]);
            }
        });
        // At the end of the row, so the buttons before it stay where they are while a change
        // is in flight.
        if self.pending_changes > 0 {
            ui.separator();
            ui.spinner();
            ui.weak(self.pending_note.clone());
        }
    }

    /// The threads a view lists, when the view holds them in memory (search and waiting for
    /// reply). `None` for the thread list, which reads its rows from the cache.
    fn listed_thrids(&self) -> Option<Vec<u64>> {
        let mut seen = HashSet::new();
        let thrids: Vec<u64> = if self.codes_open && self.search.trim().is_empty() {
            self.codes
                .as_ref()?
                .iter()
                .map(|r| r.thrid)
                .filter(|t| seen.insert(*t))
                .collect()
        } else if self.waiting_open && self.search.trim().is_empty() {
            self.waiting
                .as_ref()?
                .iter()
                .map(|r| r.thrid)
                .filter(|t| seen.insert(*t))
                .collect()
        } else if !self.search.trim().is_empty() {
            let query = search::parse(&self.search).query;
            match &self.search_results {
                Some((q, rows)) if *q == query => rows
                    .iter()
                    .map(|r| r.thrid)
                    .filter(|t| seen.insert(*t))
                    .collect(),
                _ => Vec::new(),
            }
        } else {
            return None;
        };
        Some(thrids)
    }

    /// The select-all box for the threads in view. It's blank when none are checked, dashed when
    /// some are, and ticked when all are. A click selects all, or unselects all when any are checked.
    fn select_all_box(&mut self, ui: &mut egui::Ui) {
        // Views without checkboxes have nothing to select.
        let checkable = !self.storage_open && !self.senders_open;
        let listed = self.listed_thrids();
        let total = match &listed {
            Some(thrids) => thrids.len(),
            None if checkable => self.window_total,
            None => 0,
        };
        let picked = match &listed {
            Some(thrids) => thrids.iter().filter(|t| self.checked.contains(t)).count(),
            None => self.checked.len(),
        };
        let all = total > 0 && picked >= total;
        let partial = picked > 0 && !all;
        let mut ticked = all;
        let hover = if picked > 0 {
            "Unselect all"
        } else {
            "Select all"
        };
        let response = ui
            .add_enabled(
                total > 0 && checkable,
                egui::Checkbox::without_text(&mut ticked).indeterminate(partial),
            )
            .on_hover_text(hover);
        if response.clicked() {
            if picked > 0 {
                self.checked.clear();
            } else if let Some(thrids) = listed {
                self.checked.extend(thrids);
            } else {
                self.request_thread_range(0, total, true);
            }
        }
    }

    /// The thread list. Rows are read from the cache a window at a time, and only
    /// the rows on screen are drawn. Every row is exactly one widget tall, so the
    /// virtual list can place rows without measuring them.
    fn message_list(&mut self, ui: &mut egui::Ui) {
        // The list keeps the height the user set, even while its content is short.
        ui.set_min_height(ui.available_height());
        let filter = self.thread_filter();
        if self.window_filter.as_ref() != Some(&filter) {
            // A new list, or one that was reset: read its first rows.
            self.request_window(0, WINDOW_CHUNK);
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Loading…");
            });
            return;
        }
        if self.window_total == 0 {
            ui.label(match filter {
                ThreadFilter::Search(_) => "No messages match this search.",
                _ if self.loading.is_some() => "Waiting for messages…",
                _ => "No messages with this label.",
            });
            return;
        }

        let row_height = ui.spacing().interact_size.y;
        // How many threads the list holds, so a search's size is known at a glance.
        let noun = if self.window_total == 1 {
            "thread"
        } else {
            "threads"
        };
        self.sort_bar(ui);
        ui.weak(match &filter {
            ThreadFilter::Search(text) => format!("{} {noun} match \"{text}\"", self.window_total),
            _ => format!("{} {noun}", self.window_total),
        });
        let filter_label: Option<String> = match &filter {
            ThreadFilter::Label(label) => Some(label.clone()),
            _ => None,
        };
        let total = self.window_total;
        let start = self.window_start;
        // Take the rows out of `self` so they can be drawn while `self` is used.
        let rows = std::mem::take(&mut self.window_rows);
        let mut wanted: Option<(usize, usize)> = None;
        let mut clicked_label: Option<String> = None;
        let mut sender_search: Option<String> = None;
        let mut opened: Option<u64> = None;
        let mut star_clicks: Vec<(u64, bool)> = Vec::new();
        // Checkbox clicks in this frame: row, the state it was set to, and whether shift was held.
        let mut box_clicks: Vec<(usize, bool, bool)> = Vec::new();
        egui::ScrollArea::vertical()
            .id_salt("message_list")
            .show_rows(ui, row_height, total, |ui, range| {
                wanted = Some((range.start, range.len()));
                for i in range {
                    let Some(entry) = i.checked_sub(start).and_then(|k| rows.get(k)) else {
                        // Not read yet. Keep the row's place so the list doesn't jump.
                        let _ = ui.allocate_exact_size(
                            egui::vec2(ui.available_width(), row_height),
                            egui::Sense::hover(),
                        );
                        continue;
                    };
                    let m = &entry.head;
                    let thrid = entry.thrid;
                    let count = entry.count;
                    let unread = entry.unread > 0;
                    // The highlight is painted behind the row, so it covers the whole row.
                    let row_band = if self.open_thread == Some(thrid) {
                        ui.visuals().selection.bg_fill
                    } else {
                        egui::Color32::TRANSPARENT
                    };
                    let highlight = ui.painter().add(egui::Shape::Noop);
                    let view = RowView {
                        head: m,
                        thrid,
                        count,
                        unread,
                        attachments: entry.attachments,
                        filter_label: filter_label.as_deref(),
                        row_height,
                    };
                    let action = draw_thread_row(ui, &view, self.checked.contains(&thrid));
                    if let Some(state) = action.checked {
                        if state {
                            self.checked.insert(thrid);
                        } else {
                            self.checked.remove(&thrid);
                        }
                        let shift = ui.input(|input| input.modifiers.shift);
                        box_clicks.push((i, state, shift));
                    }
                    if let Some(starred) = action.star {
                        star_clicks.push((thrid, starred));
                    }
                    if action.opened {
                        opened = Some(thrid);
                    }
                    if let Some(label) = action.label {
                        clicked_label = Some(label);
                    }
                    if action.search_sender.is_some() {
                        sender_search = action.search_sender;
                    }
                    ui.painter().set(
                        highlight,
                        egui::Shape::rect_filled(action.rect, 4.0, row_band),
                    );
                }
            });
        self.window_rows = rows;

        // A shift-click checks or unchecks every thread from the last plain click to this row.
        for (row, state, shift) in box_clicks {
            if let Some(anchor) = self.check_anchor
                && shift
            {
                let (first, last) = (anchor.min(row), anchor.max(row));
                self.request_thread_range(first, last - first + 1, state);
            }
            self.check_anchor = Some(row);
        }

        for (thrid, starred) in star_clicks {
            self.set_star(thrid, starred);
        }
        if let Some(thrid) = opened {
            self.open_conversation(thrid);
        }
        // Clicking a label chip shows the threads with that label. Otherwise, read the
        // rows on screen if they aren't held yet.
        if let Some(label) = clicked_label {
            self.set_label_filter(Some(label));
        }
        if let Some(address) = sender_search {
            self.search_from(&address);
        } else if let Some((first, len)) = wanted {
            let covered = first >= self.window_start
                && first + len <= self.window_start + self.window_rows.len();
            if !covered {
                let from = first.saturating_sub(WINDOW_PAD);
                let count = (len + 2 * WINDOW_PAD).max(WINDOW_CHUNK);
                self.request_window(from, count);
            }
        }
    }

    /// Saves the given messages to the Downloads folder: one `.eml` per message, or one text
    /// file. The messages are written oldest first, and the status bar shows where they went.
    fn export_thread(&mut self, uids: &[u32], eml: bool) {
        let mut messages: Vec<&Message> = uids
            .iter()
            .filter_map(|u| self.thread_msgs.get(u))
            .collect();
        messages.sort_by_key(|m| (m.when(), m.uid));
        let items: Vec<export::Item> = messages
            .iter()
            .filter_map(|m| {
                Some(export::Item {
                    from: &m.from,
                    subject: &m.subject,
                    date: &m.date,
                    raw: m.body.as_deref()?,
                })
            })
            .collect();
        let Some(dir) = export::downloads_dir() else {
            self.notice(Level::Error, "No Downloads folder was found to save into.");
            return;
        };
        let subject = items.first().map_or("", |i| i.subject);
        let result = if eml {
            export::write_eml(&dir, subject, &items)
        } else {
            export::write_text(&dir, subject, &items)
        };
        let (level, text) = match result {
            Ok(path) => (Level::Success, format!("Saved to {}", path.display())),
            Err(e) => (Level::Error, format!("Could not save: {e}")),
        };
        self.notice(level, text);
    }

    /// The reader: every message of the open conversation, newest first.
    fn reader(&mut self, ui: &mut egui::Ui) {
        let Some(thrid) = self.open_thread else {
            ui.label("Open a message to read it.");
            return;
        };
        let mut thread: Vec<u32> = self.thread_msgs.keys().copied().collect();
        // Newest first, by when each message was sent.
        thread.sort_by_key(|uid| {
            std::cmp::Reverse(
                self.thread_msgs
                    .get(uid)
                    .map_or((0i64, 0u32), |m| (m.when(), m.uid)),
            )
        });

        // Every label on the conversation, system labels first.
        let mut labels: BTreeSet<String> = BTreeSet::new();
        for m in self.thread_msgs.values() {
            labels.extend(m.labels.iter().cloned());
        }
        let mut sorted_labels: Vec<&String> = labels.iter().collect();
        sorted_labels.sort_by_key(|l| (!l.starts_with('\\'), l.to_lowercase()));
        let chip_names: Vec<(String, String)> = sorted_labels
            .iter()
            .map(|l| ((*l).clone(), display_label(l)))
            .collect();

        // One-time codes found in the conversation, each with a button that copies it.
        for &uid in &thread {
            let codes = self.found_codes.get(&uid).cloned().unwrap_or_default();
            if codes.is_empty() {
                continue;
            }
            let from = self
                .thread_msgs
                .get(&uid)
                .map(|m| m.from.clone())
                .unwrap_or_default();
            ui.horizontal(|ui| {
                ui.label(format!("One-time code from {from}:"));
                for code in &codes {
                    if ui.button(format!("Copy {code}")).clicked() {
                        ui.ctx().copy_text(code.clone());
                        self.notice(Level::Success, "Copied the code to the clipboard.");
                    }
                }
            });
        }

        // Bodies for the whole conversation, fetched in the background, and
        // each one rendered once.
        for &uid in &thread {
            self.request_body(uid);
        }
        for &uid in &thread {
            if self.rendered.contains_key(&uid) {
                continue;
            }
            let Some(body) = self.thread_msgs.get(&uid).and_then(|m| m.body.as_deref()) else {
                continue;
            };
            let text = render_plaintext(body).unwrap_or_else(|| "(could not parse message)".into());
            self.found_codes.insert(uid, frog::otp::find(&text));
            self.rendered.insert(uid, reader::blocks_limited(&text));
        }
        for &uid in &thread {
            if self.attachments.contains_key(&uid) {
                continue;
            }
            let Some(body) = self.thread_msgs.get(&uid).and_then(|m| m.body.as_deref()) else {
                continue;
            };
            let list = attachments::list(body);
            self.attachments.insert(uid, list);
        }
        if self.rendered.len() > 300 {
            let present = &self.thread_msgs;
            self.rendered.retain(|uid, _| present.contains_key(uid));
            self.found_codes.retain(|uid, _| present.contains_key(uid));
        }

        let open_url = (thrid != 0).then(|| gmail_thread_url(thrid));
        // Saving needs every body, so it waits until the background fetches finish.
        let exportable = !thread.is_empty()
            && thread
                .iter()
                .all(|uid| self.thread_msgs.get(uid).is_some_and(|m| m.body.is_some()));
        // Some(true) saves .eml files, Some(false) the text.
        let mut export: Option<bool> = None;
        // The actions and labels sit in one card, so the header reads as a unit.
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal(|ui| {
                let button = ui.add_enabled(open_url.is_some(), egui::Button::new("Open in Gmail"));
                if button
                    .on_disabled_hover_text("This message has no thread ID.")
                    .clicked()
                    && let Some(url) = open_url
                {
                    ui.ctx().open_url(egui::OpenUrl::new_tab(url));
                }
                let save = ui.add_enabled_ui(exportable, |ui| {
                    ui.menu_button("Save", |ui| {
                        if ui.button(".EML").clicked() {
                            export = Some(true);
                            ui.close();
                        }
                        if ui.button("Plaintext").clicked() {
                            export = Some(false);
                            ui.close();
                        }
                    })
                });
                if !exportable {
                    save.response
                        .on_disabled_hover_text("Waiting for the message bodies to load.");
                }
                ui.weak(format!("{} messages in this conversation", thread.len()));
                info_tip(ui, format!("Thread {thrid} (0x{thrid:x})"));
            });

            // The conversation's labels, as chips. A chip that's cut short has the full name on hover.
            let font = egui::TextStyle::Small.resolve(ui.style());
            let chip_h = ui.text_style_height(&egui::TextStyle::Small) + 6.0;
            let mut clicked_label: Option<String> = None;
            let mut removed_label: Option<String> = None;
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                for (raw, name) in &chip_names {
                    let w = chip_width(ui, name, &font);
                    let (rect, resp) =
                        ui.allocate_exact_size(egui::vec2(w, chip_h), egui::Sense::click());
                    paint_chip(ui, rect, name, &font);
                    if resp.on_hover_text(name).clicked() {
                        clicked_label = Some(raw.clone());
                    }
                    // The × takes the label off this conversation.
                    if ui
                        .small_button("×")
                        .on_hover_text(format!("Remove {name} from this conversation"))
                        .clicked()
                    {
                        removed_label = Some(raw.clone());
                    }
                }
            });
            if let Some(label) = clicked_label {
                self.set_label_filter(Some(label));
            }
            if let Some(label) = removed_label {
                self.apply_to(vec![thrid], LabelAction::Remove, vec![label]);
            }
        });
        if let Some(eml) = export {
            self.export_thread(&thread, eml);
        }
        ui.separator();
        if thread.is_empty() {
            ui.spinner();
            ui.label("Loading conversation…");
            return;
        }

        // When every message has the same subject, it's shown once, and each message keeps
        // only its sender and time.
        let bases: BTreeSet<String> = thread
            .iter()
            .filter_map(|u| self.thread_msgs.get(u))
            .map(|m| base_subject(&m.subject))
            .collect();
        let shared_subject: Option<String> = if bases.len() == 1 {
            thread
                .first()
                .and_then(|u| self.thread_msgs.get(u))
                .map(|m| m.subject.clone())
        } else {
            None
        };
        if let Some(subject) = &shared_subject {
            ui.heading(subject);
        }

        let newest = thread.first().copied();
        let mut open_original: Option<u32> = None;
        // An attachment chosen to save, as (message, index in its attachment list).
        let mut save_request: Option<(u32, usize)> = None;
        // A message whose attachments are all to be saved, into a folder the user picks.
        let mut save_all_request: Option<u32> = None;
        let mut pending: Option<LinkInfo> = None;
        let font = reading_family(self.settings.reading_font);
        egui::ScrollArea::vertical()
            .id_salt("reader")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for &uid in &thread {
                    let Some(m) = self.thread_msgs.get(&uid) else {
                        continue;
                    };
                    let title = if shared_subject.is_some() {
                        format!("{}   {}", sender_line(m), list_date(m.when()))
                    } else {
                        format!(
                            "{} — {}   {}",
                            sender_line(m),
                            m.subject,
                            list_date(m.when())
                        )
                    };
                    let warnings = impersonation::sender_warnings(&m.from, &m.from_email);
                    let title = if warnings.is_empty() {
                        title
                    } else {
                        format!("{title}   [possible impersonation]")
                    };
                    // The accent colours each message's header line and its bar. Bodies keep the
                    // normal text colour, so header and body read as separate.
                    let accent = ui.visuals().hyperlink_color;
                    let title = if m.seen {
                        egui::RichText::new(title).color(accent)
                    } else {
                        egui::RichText::new(title).strong().color(accent)
                    };
                    let expanded = Some(uid) == newest;
                    let block =
                        ui.horizontal_top(|ui| {
                            ui.add_space(ACCENT_GAP);
                            ui.vertical(|ui| {
                                ui.push_id(uid, |ui| {
                                    egui::CollapsingHeader::new(title)
                                        .default_open(expanded)
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                info_tip(
                                                    ui,
                                                    format!("Message {} (0x{:x})", m.msgid, m.msgid),
                                                );
                                                if ui.small_button("View original").clicked() {
                                                    open_original = Some(uid);
                                                }
                                            });
                                            auth_line(ui, &m.auth);
                                            if let Some(sent) = importance::sender_importance(&m.headers) {
                                                let level = match sent.level {
                                                    importance::Level::High => "high",
                                                    importance::Level::Low => "low",
                                                };
                                                ui.weak(format!(
                                                    "The sender marked this message as {level} importance ({}).",
                                                    sent.header
                                                ));
                                            }
                                            for warning in &warnings {
                                                ui.colored_label(
                                                    egui::Color32::LIGHT_RED,
                                                    format!("Possible impersonation: {warning}"),
                                                );
                                            }
                                            if let Some(list) = self.attachments.get(&uid).filter(|l| !l.is_empty()) {
                                                ui.horizontal_wrapped(|ui| {
                                                    ui.weak("Attachments:");
                                                    for (i, att) in list.iter().enumerate() {
                                                        let mut hover = format!("{}\nChoose where to save it.", att.content_type);
                                                        let program = attachments::is_program(&att.name);
                                                        if program {
                                                            hover.push_str("\nThis kind of file can run code or ask for a password when opened. Review it before opening.");
                                                        }
                                                        let text = format!(
                                                            "{}{} ({})",
                                                            if program { "⚠ " } else { "" },
                                                            att.name,
                                                            human_size(att.size)
                                                        );
                                                        if ui.button(text).on_hover_text(hover).clicked() {
                                                            save_request = Some((uid, i));
                                                        }
                                                    }
                                                    if list.len() > 1
                                                        && ui
                                                            .button(format!("Save all ({})…", list.len()))
                                                            .on_hover_text("Save every attachment into a folder you choose.")
                                                            .clicked()
                                                    {
                                                        save_all_request = Some(uid);
                                                    }
                                                });
                                            }
                                            match self.rendered.get(&uid) {
                                                Some(blocks) => {
                                                    for (i, block) in blocks.iter().enumerate() {
                                                        match block {
                                                            Block::Line(line) => {
                                                                render_line(ui, line, &mut pending, font.clone())
                                                            }
                                                            Block::Quote(lines) => {
                                                                ui.push_id(i, |ui| {
                                                        egui::CollapsingHeader::new(format!(
                                                            "▸ Quoted text ({} lines)",
                                                            lines.len()
                                                        ))
                                                        .default_open(false)
                                                        .show(ui, |ui| {
                                                            for line in lines {
                                                                render_line(ui, line, &mut pending, font.clone());
                                                            }
                                                        });
                                                    });
                                                            }
                                                            Block::Cut { shown, total } => {
                                                                ui.add_space(6.0);
                                                                ui.weak(format!(
                                                                    "This message is long, so only the first {shown} of its {total} lines are shown here. View original or Save has all of it."
                                                                ));
                                                            }
                                                        }
                                                    }
                                                }
                                                None => {
                                                    ui.spinner();
                                                    ui.label("Loading message…");
                                                    ui.monospace(format!(
                                                        "From:    {}\nSubject: {}\nDate:    {}",
                                                        sender_line(m),
                                                        m.subject,
                                                        m.date
                                                    ));
                                                }
                                            }
                                        })
                                        .header_response
                                        .on_hover_text(full_date(m.when()));
                                });
                            });
                        });
                    // Two bars in the gutter: the sender's colour, then the accent.
                    let r = block.response.rect;
                    let h = r.height();
                    let sender_bar = egui::Rect::from_min_size(r.min, egui::vec2(ACCENT_WIDTH, h));
                    let accent_bar = sender_bar.translate(egui::vec2(ACCENT_WIDTH + 2.0, 0.0));
                    ui.painter()
                        .rect_filled(sender_bar, 2.0, sender_color(sender_key(m)));
                    ui.painter().rect_filled(accent_bar, 2.0, accent);
                    ui.interact(
                        sender_bar,
                        ui.scope_id().with(("sender", uid)),
                        egui::Sense::hover(),
                    )
                    .on_hover_text(sender_line(m));
                }
            });
        if pending.is_some() {
            self.pending_link = pending;
        }
        if let Some((uid, index)) = save_request {
            self.save_attachment(uid, index);
        }
        if let Some(uid) = save_all_request {
            self.save_all_attachments(uid);
        }
        if let Some(uid) = open_original {
            self.original = Some(uid);
            self.request_body(uid);
        }
    }

    /// Saves one attachment to a file the user chooses. The dialog starts in Downloads.
    fn save_attachment(&mut self, uid: u32, index: usize) {
        let Some(raw) = self.thread_msgs.get(&uid).and_then(|m| m.body.as_deref()) else {
            self.notice(Level::Warning, "The message isn't loaded yet.");
            return;
        };
        let Some(bytes) = attachments::contents(raw, index) else {
            self.notice(Level::Error, "Could not read that attachment.");
            return;
        };
        let name = self
            .attachments
            .get(&uid)
            .and_then(|list| list.get(index))
            .map_or_else(|| "attachment".to_string(), |a| a.name.clone());
        let mut dialog = rfd::FileDialog::new()
            .set_title("Save attachment")
            .set_file_name(&name);
        if let Some(dir) = export::downloads_dir() {
            dialog = dialog.set_directory(dir);
        }
        // Cancelling the dialog saves nothing and says nothing.
        let Some(path) = dialog.save_file() else {
            return;
        };
        let (level, text) = match export::write_private_file(&path, &bytes) {
            Ok(()) => (Level::Success, format!("Saved {}", path.display())),
            Err(e) => (
                Level::Error,
                format!("Could not save {}: {e}", path.display()),
            ),
        };
        self.notice(level, text);
    }

    /// Saves every attachment of one message into a folder the user picks. A name that's already
    /// there gets " (2)" and so on, so nothing is overwritten.
    fn save_all_attachments(&mut self, uid: u32) {
        let Some(raw) = self.thread_msgs.get(&uid).and_then(|m| m.body.as_deref()) else {
            self.notice(Level::Warning, "The message isn't loaded yet.");
            return;
        };
        let Some(list) = self.attachments.get(&uid).cloned() else {
            return;
        };
        let mut dialog = rfd::FileDialog::new().set_title("Save attachments to folder");
        if let Some(dir) = export::downloads_dir() {
            dialog = dialog.set_directory(dir);
        }
        let Some(dir) = dialog.pick_folder() else {
            return;
        };
        let mut saved = 0;
        let mut failed = Vec::new();
        for (i, att) in list.iter().enumerate() {
            match attachments::contents(raw, i) {
                Some(bytes) => match export::write_download_to(&dir, &att.name, &bytes) {
                    Ok(_) => saved += 1,
                    Err(e) => failed.push(format!("{} ({e})", att.name)),
                },
                None => failed.push(format!("{} (could not be read)", att.name)),
            }
        }
        let (level, text) = if failed.is_empty() {
            (
                Level::Success,
                format!("Saved {saved} attachments to {}", dir.display()),
            )
        } else {
            (
                Level::Error,
                format!("Saved {saved}; could not save {}", failed.join(", ")),
            )
        };
        self.notice(level, text);
    }

    /// The original message, shown as Gmail's "Show original" shows it: a summary, the
    /// authentication checks, then the raw source. The source is read in full from the cache
    /// or the server, and shown up to a limit, since a very large message is slow to draw.
    fn original_window(&mut self, ctx: &egui::Context) {
        const SHOWN_CHARS: usize = 200_000;
        let Some(uid) = self.original else {
            return;
        };
        let mut open = true;
        let mut copy: Option<String> = None;
        egui::Window::new("Original message")
            .default_size([760.0, 600.0])
            .resizable(true)
            .open(&mut open)
            .show(ctx, |ui| {
                let Some(m) = self.thread_msgs.get(&uid) else {
                    ui.label("This message is no longer in the list.");
                    return;
                };
                egui::Grid::new("original_summary")
                    .num_columns(2)
                    .striped(true)
                    .show(ui, |ui| {
                        if let Some(ts) = m.received {
                            ui.strong("Received");
                            ui.label(format_time(ts));
                            ui.end_row();
                        }
                        for (name, value) in frog::original::summary(&m.headers) {
                            ui.strong(name);
                            ui.label(value);
                            ui.end_row();
                        }
                        for check in &m.auth {
                            ui.strong(check.method.to_uppercase());
                            ui.label(format!("{} — {}", check.result, check.detail));
                            ui.end_row();
                        }
                    });
                ui.separator();
                match &m.body {
                    Some(raw) => {
                        let text = String::from_utf8_lossy(raw).into_owned();
                        if ui.button("Copy to clipboard").clicked() {
                            copy = Some(text.clone());
                        }
                        let total = text.chars().count();
                        let shown: String = text.chars().take(SHOWN_CHARS).collect();
                        if total > SHOWN_CHARS {
                            ui.weak(format!(
                                "Showing the first {SHOWN_CHARS} of {total} characters. Copy has all of it."
                            ));
                        }
                        egui::ScrollArea::both()
                            .id_salt("original_source")
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.add(
                                    egui::Label::new(egui::RichText::new(shown).monospace())
                                        .wrap_mode(egui::TextWrapMode::Extend),
                                );
                            });
                    }
                    None => {
                        ui.spinner();
                        ui.label("Loading the message…");
                    }
                }
            });
        if let Some(text) = copy {
            ctx.copy_text(text);
        }
        if !open {
            self.original = None;
        }
    }

    /// The sign-in form, in its own window. It closes with the app if the user closes it, since
    /// nothing else is shown until a sign-in succeeds.
    fn login_window(&mut self, ctx: &egui::Context) {
        let builder = egui::ViewportBuilder::default()
            .with_title("Sign in")
            .with_app_id(APP_ID)
            .with_icon(app_icon())
            .with_inner_size([440.0, 330.0]);
        ctx.show_viewport_immediate(
            egui::ViewportId::from_hash_of("sign-in"),
            builder,
            |ctx, _class| {
                egui::CentralPanel::default().show(ctx, |ui| self.login_dialog(ui));
                if ctx.input(|i| i.viewport().close_requested()) {
                    ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Close);
                }
            },
        );
    }

    /// Records a change to the window's layout, and saves it soon after it stops changing.
    fn remember(&mut self, change: impl FnOnce(&mut settings::WindowLayout)) {
        let before = self.settings.window;
        change(&mut self.settings.window);
        if self.settings.window != before {
            self.layout_dirty = true;
        }
        if self.layout_dirty && self.layout_saved.elapsed() >= Duration::from_secs(1) {
            self.save_layout();
        }
    }

    fn save_layout(&mut self) {
        self.save_settings();
        self.layout_dirty = false;
        self.layout_saved = Instant::now();
    }

    /// Notes the window's size and position, which the system knows and the app doesn't.
    fn remember_window_position(&mut self, ctx: &egui::Context) {
        let (inner, outer) = ctx.input(|i| {
            let v = i.viewport();
            (v.inner_rect, v.outer_rect)
        });
        if let Some(rect) = inner {
            let size = [rect.width().round(), rect.height().round()];
            self.remember(|w| w.size = size);
        }
        if let Some(rect) = outer {
            let position = [rect.min.x.round(), rect.min.y.round()];
            self.remember(|w| w.position = Some(position));
        }
    }

    /// The confirmation shown before opening a link that looks disguised.
    fn link_confirmation(&mut self, ctx: &egui::Context) {
        let Some(info) = self.pending_link.clone() else {
            return;
        };
        let mut open = true;
        let mut decision = None;
        egui::Window::new("Check this link")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label("This link may be disguised. Check the real address before opening it.");
                ui.add_space(6.0);
                ui.monospace(format!("Link text:  {}", info.url));
                ui.monospace(format!("Goes to:    {}", info.target));
                ui.add_space(6.0);
                for w in &info.warnings {
                    ui.colored_label(egui::Color32::LIGHT_RED, format!("• {w}"));
                }
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button("Open the real address").clicked() {
                        decision = Some(true);
                    }
                    if ui.button("Cancel").clicked() {
                        decision = Some(false);
                    }
                });
            });
        match decision {
            Some(true) => {
                if linkcheck::is_web_address(&info.target) {
                    ctx.open_url(egui::OpenUrl::new_tab(info.target.clone()));
                } else {
                    self.notice(
                        Level::Warning,
                        "That link isn't a web address, so it wasn't opened.",
                    );
                }
                self.pending_link = None;
            }
            Some(false) => self.pending_link = None,
            None if !open => self.pending_link = None,
            None => {}
        }
    }

    /// Help, from `help.txt`: a title, then `== Headings ==`, `- ` bullets and plain paragraphs.
    fn help_window(&mut self, ctx: &egui::Context) {
        if !self.help_open {
            return;
        }
        let mut open = true;
        egui::Window::new("Help")
            .default_size([520.0, 440.0])
            .resizable(true)
            .open(&mut open)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("help")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for line in HELP_TEXT.lines() {
                            if let Some(heading) = line
                                .strip_prefix("== ")
                                .and_then(|rest| rest.strip_suffix(" =="))
                            {
                                ui.add_space(8.0);
                                ui.strong(heading);
                            } else if let Some(item) = line.strip_prefix("- ") {
                                ui.label(format!("\u{2022} {item}"));
                            } else if line.is_empty() {
                                ui.add_space(4.0);
                            } else {
                                ui.label(line);
                            }
                        }
                    });
            });
        if !open {
            self.help_open = false;
        }
    }

    /// The IMAP commands sent this session, in their own window.
    fn log_window(&mut self, ctx: &egui::Context) {
        if !self.log_open {
            return;
        }
        let mut open = true;
        egui::Window::new("Log")
            .default_size([720.0, 420.0])
            .resizable(true)
            .open(&mut open)
            .show(ctx, |ui| {
                // Only the lines on screen are drawn, and they're read in place, not copied.
                let row = ui.text_style_height(&egui::TextStyle::Monospace);
                frog::log::with_lines(|lines| {
                    egui::ScrollArea::vertical()
                        .id_salt("log")
                        .auto_shrink([false, false])
                        .stick_to_bottom(true)
                        .show_rows(ui, row, lines.len(), |ui, range| {
                            for line in lines.range(range) {
                                ui.monospace(line.as_str());
                            }
                        });
                });
            });
        if !open {
            self.log_open = false;
        }
    }
}

/// The search results: one row of a message, as the list and the search results both draw it.
#[derive(Clone)]
struct SearchRow {
    head: Message,
    thrid: u64,
    /// Messages in the thread, shown in the title.
    count: usize,
    unread: bool,
    attachments: bool,
}

/// One row of a thread list.
struct RowView<'a> {
    head: &'a Message,
    thrid: u64,
    count: usize,
    unread: bool,
    attachments: bool,
    /// The label the list is filtered by. Its chip isn't shown.
    filter_label: Option<&'a str>,
    row_height: f32,
}

/// What a row did this frame.
struct RowAction {
    /// The checkbox was clicked, and is now in this state.
    checked: Option<bool>,
    /// The title was clicked: open the thread.
    opened: bool,
    /// A label chip was clicked: show that label.
    label: Option<String>,
    /// Where the row was drawn, for its highlight.
    rect: egui::Rect,
    /// The star was clicked: the thread should now be starred (`true`) or unstarred.
    star: Option<bool>,
    /// The context menu asked for every message from this sender (their address).
    search_sender: Option<String>,
}

/// Draws a row: checkbox, unread dot and title, attachment, label chips, date. Lists and search
/// results both use it, so their rows line up the same way.
fn draw_thread_row(ui: &mut egui::Ui, view: &RowView, checked: bool) -> RowAction {
    let m = view.head;
    let row_height = view.row_height;
    let mut action = RowAction {
        checked: None,
        opened: false,
        search_sender: None,
        label: None,
        rect: egui::Rect::NOTHING,
        star: None,
    };
    let row = ui.horizontal(|ui| {
        // The gap between items is set here, and the widths below assume it.
        ui.spacing_mut().item_spacing.x = ROW_GAP;
        // Leave room for the scrollbar, which can sit over the right edge.
        let pane_w = ui.available_width() - ui.spacing().scroll.allocated_width();
        let mut is_checked = checked;
        let box_changed = ui
            .add_sized(
                [CHECK_WIDTH, row_height],
                egui::Checkbox::without_text(&mut is_checked),
            )
            .changed();
        if box_changed {
            action.checked = Some(is_checked);
        }
        // Every item has a fixed width, so the row can't grow frame to frame.
        // The date is the fixed column on the right. The subject takes the rest.
        // The star: grey outline when unstarred, filled gold when starred. Clicking it toggles it.
        let starred = m.labels.contains(SystemLabel::Starred.as_wire());
        let (star_rect, star_resp) =
            ui.allocate_exact_size(egui::vec2(STAR_WIDTH, row_height), egui::Sense::click());
        paint_star(ui, star_rect, starred);
        let hint = if starred {
            "Starred. Click to remove the star."
        } else {
            "Click to star"
        };
        if star_resp.on_hover_text(hint).clicked() {
            action.star = Some(!starred);
        }
        // The importance column: Gmail's marker for a message it thinks is important.
        let (marker_rect, _) = ui.allocate_exact_size(
            egui::vec2(IMPORTANCE_WIDTH, row_height),
            egui::Sense::hover(),
        );
        if m.labels.contains(SystemLabel::Important.as_wire()) {
            paint_importance_marker(ui, marker_rect);
        }
        let title_text = row_title(m, view.count, view.unread);
        let chips = row_chips(m, view.filter_label);
        let (shown, hidden) = chips.split_at(chips.len().min(MAX_CHIPS));
        // (raw label to filter by, shown text, tooltip). The "+N" chip has no label.
        let mut tags: Vec<(Option<String>, String, String)> = shown
            .iter()
            .map(|raw| {
                let text = display_label(raw);
                (Some(raw.clone()), text.clone(), text)
            })
            .collect();
        if !hidden.is_empty() {
            let names: Vec<String> = hidden.iter().map(|r| display_label(r)).collect();
            tags.push((None, format!("+{}", hidden.len()), names.join("\n")));
        }
        let font = egui::TextStyle::Small.resolve(ui.style());
        let widths: Vec<f32> = tags
            .iter()
            .map(|(_, t, _)| chip_width(ui, t, &font))
            .collect();
        // Gaps: subject to first chip, between chips, last chip to date.
        // Items in order: checkbox, subject, attachment, chips, date. That's
        // one gap between each pair.
        let gaps = (tags.len() as f32 + 5.0) * ROW_GAP;
        let title_w = (pane_w
            - CHECK_WIDTH
            - STAR_WIDTH
            - IMPORTANCE_WIDTH
            - DATE_WIDTH
            - ATTACH_WIDTH
            - widths.iter().sum::<f32>()
            - gaps)
            .max(40.0);

        let title = egui::Frame::new()
            .fill(egui::Color32::TRANSPARENT)
            .corner_radius(4)
            .show(ui, |ui| {
                ui.set_min_size(egui::vec2(title_w, row_height));
                ui.set_max_width(title_w);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    if view.unread {
                        // Bold isn't available in this font, so unread gets a dot, in the accent
                        // colour, since all text is the same bright white in the dark theme.
                        let (dot, _) = ui
                            .allocate_exact_size(egui::vec2(8.0, row_height), egui::Sense::hover());
                        ui.painter()
                            .circle_filled(dot.center(), 3.5, ui.visuals().hyperlink_color);
                    }
                    ui.add(
                        egui::Label::new(title_text)
                            .truncate()
                            .sense(egui::Sense::click()),
                    )
                })
                .inner
            })
            .inner;
        let title = title.on_hover_text(format!("{}\nthread {}", sender_line(m), view.thrid));
        if title.clicked() {
            action.opened = true;
        }
        if !m.from_email.is_empty() {
            title.context_menu(|ui| {
                if ui.button("Search for mail from this sender").clicked() {
                    action.search_sender = Some(m.from_email.clone());
                    ui.close();
                }
            });
        }

        // The attachment column: a paperclip for a thread with an attachment.
        let (clip_rect, clip) =
            ui.allocate_exact_size(egui::vec2(ATTACH_WIDTH, row_height), egui::Sense::hover());
        if view.attachments {
            paint_paperclip(ui, clip_rect);
            clip.on_hover_text("Has attachments");
        }

        for ((raw, text, tip), w) in tags.iter().zip(&widths) {
            let (rect, resp) =
                ui.allocate_exact_size(egui::vec2(*w, row_height), egui::Sense::click());
            paint_chip(ui, rect, text, &font);
            if resp.on_hover_text(tip).clicked()
                && let Some(label) = raw
            {
                action.label = Some(label.clone());
            }
        }

        let date = egui::RichText::new(list_date(m.when())).weak();
        ui.add_sized([DATE_WIDTH, row_height], egui::Label::new(date).truncate())
            .on_hover_text(full_date(m.when()));
    });
    action.rect = row.response.rect;
    action
}

/// Paints the background of a row, in the slot reserved for it before the row was drawn. A
/// selected row has the selection fill and an accent bar; a hovered one has a faint fill.
fn paint_row_highlight(
    ui: &mut egui::Ui,
    slot: egui::layers::ShapeIdx,
    rect: egui::Rect,
    selected: bool,
) {
    let fill = if selected {
        ui.visuals().selection.bg_fill
    } else if ui.rect_contains_pointer(rect) {
        ui.visuals().widgets.hovered.weak_bg_fill
    } else {
        egui::Color32::TRANSPARENT
    };
    ui.painter()
        .set(slot, egui::Shape::rect_filled(rect, 4.0, fill));
    if selected {
        let bar = egui::Rect::from_min_max(rect.min, egui::pos2(rect.min.x + 3.0, rect.max.y));
        ui.painter()
            .rect_filled(bar, 2.0, ui.visuals().hyperlink_color);
    }
}

/// Groups related toolbar buttons on a faint background, so the groups read apart.
fn toolbar_group<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    egui::Frame::new()
        .fill(ui.visuals().faint_bg_color)
        .corner_radius(6.0)
        .inner_margin(egui::Margin::symmetric(4, 2))
        .show(ui, add)
        .inner
}

/// The colour for a message's level. Colour is never the only cue: each level also has a prefix.
fn level_colour(ui: &egui::Ui, level: Level) -> egui::Color32 {
    match level {
        Level::Info => ui.visuals().text_color(),
        Level::Success => ui.visuals().hyperlink_color,
        Level::Warning => egui::Color32::YELLOW,
        Level::Error => egui::Color32::LIGHT_RED,
    }
}

/// A small heading that starts a group in the sidebar: capitals, with a little room above it.
fn section_heading(ui: &mut egui::Ui, text: &str) {
    ui.add_space(6.0);
    ui.label(
        egui::RichText::new(text.to_uppercase())
            .text_style(section_style())
            .strong(),
    );
    ui.add_space(2.0);
}

/// The style for sidebar section headings. Larger than body text, so they stand apart from rows.
fn section_style() -> egui::TextStyle {
    egui::TextStyle::Name("Section".into())
}

/// A small "ⓘ" that shows `text` on hover, for details that are rarely needed, such as IDs.
fn info_tip(ui: &mut egui::Ui, text: impl Into<String>) {
    ui.weak("ⓘ").on_hover_text(text.into());
}

/// The egui theme for a theme choice.
/// FROG's accent colours for one theme. The fill is the background of a selected row or
/// item. egui draws the text of a selected item in `selection_text`, so that's a readable
/// colour rather than the accent itself. The link colour is used for hyperlinks.
#[derive(Clone, Copy)]
struct Accent {
    selection_fill: egui::Color32,
    selection_text: egui::Color32,
    hyperlink: egui::Color32,
    /// The text colour for every label, weak text included. `None` keeps egui's own colour.
    text: Option<egui::Color32>,
}

fn accent(theme: egui::Theme) -> Accent {
    match theme {
        egui::Theme::Dark => Accent {
            selection_fill: egui::Color32::from_rgb(0x1F, 0x5C, 0x3A),
            selection_text: egui::Color32::from_rgb(0xF0, 0xF7, 0xF2),
            hyperlink: egui::Color32::from_rgb(0x5B, 0xD2, 0x8A),
            text: Some(egui::Color32::from_rgb(0xFA, 0xFA, 0xFA)),
        },
        egui::Theme::Light => Accent {
            selection_fill: egui::Color32::from_rgb(0xCD, 0xEB, 0xD8),
            selection_text: egui::Color32::from_rgb(0x0F, 0x24, 0x18),
            hyperlink: egui::Color32::from_rgb(0x1E, 0x7A, 0x43),
            text: None,
        },
    }
}

/// FROG's type scale, set once for both themes. Body text, buttons and headings keep egui's
/// sizes, so rows and fixed-width columns don't move. Small text is larger than egui's default,
/// since chips and dates were hard to read at that size.
fn apply_type(ctx: &egui::Context) {
    for theme in [egui::Theme::Dark, egui::Theme::Light] {
        ctx.style_mut_of(theme, |style| {
            style
                .text_styles
                .insert(egui::TextStyle::Small, egui::FontId::proportional(11.0));
            style
                .text_styles
                .insert(section_style(), egui::FontId::proportional(15.0));
        });
    }
}

/// The font family name of the bundled serif font, for the reading pane.
const READING_SERIF: &str = "Serif";

/// Adds the bundled serif font. The sans-serif and monospace fonts are egui's own, so they're
/// already there.
fn apply_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "liberation-serif".to_owned(),
        std::sync::Arc::new(egui::FontData::from_static(include_bytes!(
            "../assets/fonts/LiberationSerif-Regular.ttf"
        ))),
    );
    // The serif font comes first, then the sans-serif fonts for characters it lacks.
    let mut serif = vec!["liberation-serif".to_owned()];
    serif.extend(
        fonts
            .families
            .get(&egui::FontFamily::Proportional)
            .cloned()
            .unwrap_or_default(),
    );
    fonts
        .families
        .insert(egui::FontFamily::Name(READING_SERIF.into()), serif);
    ctx.set_fonts(fonts);
}

/// The font family the reading pane draws message text with.
fn reading_family(font: settings::ReadingFont) -> egui::FontFamily {
    match font {
        settings::ReadingFont::Monospace => egui::FontFamily::Monospace,
        settings::ReadingFont::Sans => egui::FontFamily::Proportional,
        settings::ReadingFont::Serif => egui::FontFamily::Name(READING_SERIF.into()),
    }
}

/// The name of a reading font, as the settings list it.
fn reading_font_name(font: settings::ReadingFont) -> &'static str {
    match font {
        settings::ReadingFont::Monospace => "Monospace",
        settings::ReadingFont::Sans => "Sans-serif",
        settings::ReadingFont::Serif => "Serif",
    }
}

/// Sets the accent colours for both themes, so they apply whichever theme is in use.
fn apply_accent(ctx: &egui::Context) {
    for theme in [egui::Theme::Dark, egui::Theme::Light] {
        let colours = accent(theme);
        ctx.style_mut_of(theme, |style| {
            style.visuals.selection.bg_fill = colours.selection_fill;
            style.visuals.selection.stroke = egui::Stroke::new(1.0, colours.selection_text);
            style.visuals.hyperlink_color = colours.hyperlink;
            if let Some(text) = colours.text {
                // Weak text is drawn from the text colour at reduced alpha, so set it directly.
                style.visuals.weak_text_color = Some(text);
                let widgets = &mut style.visuals.widgets;
                for w in [
                    &mut widgets.noninteractive,
                    &mut widgets.inactive,
                    &mut widgets.hovered,
                    &mut widgets.active,
                    &mut widgets.open,
                ] {
                    w.fg_stroke.color = text;
                }
            }
        });
    }
}

/// The WCAG contrast ratio between two colours, from 1 to 21. Used by the tests.
#[cfg(test)]
fn contrast(a: egui::Color32, b: egui::Color32) -> f32 {
    fn luminance(c: egui::Color32) -> f32 {
        let lin = |v: u8| {
            let v = f32::from(v) / 255.0;
            if v <= 0.03928 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * lin(c.r()) + 0.7152 * lin(c.g()) + 0.0722 * lin(c.b())
    }
    let (la, lb) = (luminance(a), luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

fn theme_preference(theme: Theme) -> egui::ThemePreference {
    match theme {
        Theme::System => egui::ThemePreference::System,
        Theme::Light => egui::ThemePreference::Light,
        Theme::Dark => egui::ThemePreference::Dark,
    }
}

/// A list of sender addresses, with a box to add one and a button beside each to remove it.
fn sender_list(
    ui: &mut egui::Ui,
    heading: &str,
    note: &str,
    id: &str,
    list: &mut Vec<String>,
    draft: &mut String,
) {
    ui.strong(heading);
    ui.weak(note);
    let mut remove: Option<usize> = None;
    for (i, address) in list.iter().enumerate() {
        ui.horizontal(|ui| {
            ui.label(address);
            if ui.small_button("Remove").clicked() {
                remove = Some(i);
            }
        });
    }
    if let Some(i) = remove {
        list.remove(i);
    }
    ui.horizontal(|ui| {
        ui.add(
            egui::TextEdit::singleline(draft)
                .id_salt(id)
                .hint_text("address@example.com")
                .desired_width(220.0),
        );
        let addable = !draft.trim().is_empty();
        if ui.add_enabled(addable, egui::Button::new("Add")).clicked() {
            list.push(draft.trim().to_string());
            draft.clear();
        }
    });
}

/// Bytes as a size for people: GB with one decimal, otherwise MB.
fn fmt_bytes(bytes: u64) -> String {
    const MB: f64 = 1_048_576.0;
    const GB: f64 = 1_073_741_824.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.1} GB", b / GB)
    } else {
        format!("{:.0} MB", b / MB)
    }
}

/// The size of a SQLite cache on disk, including its write-ahead log.
fn cache_file_bytes(path: &Path) -> u64 {
    let wal = path.with_extension("sqlite-wal");
    [path.to_path_buf(), wal]
        .iter()
        .filter_map(|p| std::fs::metadata(p).ok())
        .map(|m| m.len())
        .sum()
}

/// Saves the window layout if it changed since it was last saved. A change made just before
/// closing may not be followed by another frame, so this catches it.
impl Drop for App {
    fn drop(&mut self) {
        if self.layout_dirty {
            self.save_layout();
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.drain_events();
        self.poll_updates();
        self.open_clicked_notifications(ui.ctx());
        self.remember_window_position(ui.ctx());
        self.refresh_storage(ui.ctx());
        self.refresh_search(ui.ctx());
        self.run_read_timer(ui.ctx());

        if !self.connected {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.weak(if self.connecting {
                    "Signing in…"
                } else {
                    "Sign in to load your mail."
                });
            });
            let ctx = ui.ctx().clone();
            self.login_window(&ctx);
            return;
        }
        self.watch_cache_open();
        self.refresh_views();

        // Window title: the app name and the signed-in account.
        if self.connected
            && let Some(account) = &self.account
            && self.title_for.as_deref() != Some(account.as_str())
        {
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::Title(format!("FROG — {account}")));
            self.title_for = Some(account.clone());
        }
        // The cache file's size, checked every few seconds.
        if self.connected
            && self
                .cache_checked
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(5))
        {
            self.cache_checked = Some(Instant::now());
            self.cache_bytes = self.cache_path().map_or(0, |p| cache_file_bytes(&p));
        }

        // Auto-check: a timer that only runs while the toggle is on and nothing else is busy.
        if self.auto_check && !self.idle_on {
            if !self.checking
                && self.loading.is_none()
                && self.last_check.elapsed() >= self.check_interval()
            {
                self.check_now();
            }
            let remaining = self
                .check_interval()
                .saturating_sub(self.last_check.elapsed());
            ui.ctx()
                .request_repaint_after(remaining.max(Duration::from_secs(1)));
        }

        egui::Panel::top("status").show(ui, |ui| self.status_bar(ui));

        egui::Panel::bottom("messages").show(ui, |ui| self.message_line(ui));
        let sidebar = egui::Panel::left("sidebar")
            .resizable(true)
            .default_size(self.settings.window.sidebar_width)
            .min_size(120.0)
            .show(ui, |ui| self.sidebar(ui));
        let width = sidebar.response.rect.width().round();
        self.remember(|w| w.sidebar_width = width);

        egui::Panel::top("toolbar").show(ui, |ui| self.toolbar(ui));

        egui::CentralPanel::default().show(ui, |ui| {
            let list = egui::Panel::top("list")
                .resizable(true)
                .default_size(self.settings.window.list_height)
                .show(ui, |ui| {
                    // Keeps the pane at its height even when a view has only a few rows, so the
                    // list doesn't shrink on every view change. Each view's list fills the rest.
                    ui.set_min_height(ui.available_height());
                    if !self.search.trim().is_empty() {
                        self.search_list(ui);
                    } else if self.storage_open {
                        self.storage_list(ui);
                    } else if self.senders_open {
                        self.senders_list(ui);
                    } else if self.codes_open {
                        self.codes_list(ui);
                    } else if self.waiting_open {
                        self.waiting_list(ui);
                    } else {
                        self.message_list(ui);
                    }
                });
            let height = list.response.rect.height().round();
            self.remember(|w| w.list_height = height);
            egui::CentralPanel::default().show(ui, |ui| self.reader(ui));
        });
        let ctx = ui.ctx().clone();
        self.link_confirmation(&ctx);
        self.settings_window(&ctx);
        self.original_window(&ctx);
        self.log_window(&ctx);
        self.help_window(&ctx);
        self.cache_overlay(&ctx);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_sender_search_finds_that_address() {
        // The text the row's menu builds must parse as a search for that sender.
        let query = search::parse(&format!("from:{}", "ana@example.com")).query;
        assert_eq!(query.from, vec!["ana@example.com".to_string()]);
        assert!(query.words.is_empty() && query.subject.is_empty());
    }

    #[test]
    fn every_reading_font_is_defined_and_draws() {
        // egui panics on a font family it doesn't know, so each choice is drawn once.
        let ctx = egui::Context::default();
        apply_fonts(&ctx);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            for font in [
                settings::ReadingFont::Monospace,
                settings::ReadingFont::Sans,
                settings::ReadingFont::Serif,
            ] {
                ui.label(egui::RichText::new("Mail text, ünïcödé").family(reading_family(font)));
            }
        });
        // This test doesn't paint, so the font atlas changes it reports are dropped here.
        output.textures_delta.clear();
    }

    #[test]
    fn accent_colours_meet_contrast_on_both_themes() {
        for (theme, visuals) in [
            (egui::Theme::Dark, egui::Visuals::dark()),
            (egui::Theme::Light, egui::Visuals::light()),
        ] {
            let colours = accent(theme);
            // Links are text on the panel background.
            assert!(contrast(colours.hyperlink, visuals.panel_fill) >= 4.5);
            // The text of a selected row is drawn on the selection fill.
            assert!(contrast(colours.selection_text, colours.selection_fill) >= 4.5);
            // All text in the dark theme is bright, so it reads clearly on the panels.
            if let Some(text) = colours.text {
                assert!(contrast(text, visuals.panel_fill) >= 7.0);
                assert!(contrast(text, visuals.window_fill) >= 7.0);
            }
        }
    }

    use super::*;

    fn message_with(labels: &[&str]) -> Message {
        Message::from_headers(
            1,
            2,
            3,
            labels.iter().map(|s| s.to_string()).collect(),
            true,
            b"From: a@example.com\r\nSubject: hi\r\n\r\n".to_vec(),
        )
    }

    /// Times drawing a long list of thread rows, to compare before and after a performance
    /// change. Run with: cargo test --release bench_thread_rows -- --ignored --nocapture
    #[test]
    #[ignore]
    fn bench_thread_rows() {
        let msgs: Vec<Message> = (0..400)
            .map(|i| {
                let mut m =
                    message_with(&["\\Inbox", "Work", "Home/Bills", "2011/Moving", "Travel"]);
                m.subject = format!("Subject number {i} with some words in it");
                m.from = format!("Sender {i}");
                m
            })
            .collect();
        let ctx = egui::Context::default();
        let frame = || {
            let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    for m in &msgs {
                        let view = RowView {
                            head: m,
                            thrid: m.thrid,
                            count: 3,
                            unread: true,
                            attachments: true,
                            filter_label: None,
                            row_height: 20.0,
                        };
                        draw_thread_row(ui, &view, false);
                    }
                });
            });
        };
        for _ in 0..5 {
            frame();
        }
        const FRAMES: u32 = 50;
        let start = Instant::now();
        for _ in 0..FRAMES {
            frame();
        }
        println!(
            "{} rows: {:.2} ms per frame",
            msgs.len(),
            start.elapsed().as_secs_f64() * 1000.0 / f64::from(FRAMES)
        );
    }

    #[test]
    fn a_sender_always_gets_the_same_colour() {
        assert_eq!(sender_slot("Alice Smith"), sender_slot("  alice smith "));
        assert_eq!(sender_color("Bob"), sender_color("bob"));
        assert!(sender_slot("Alice Smith") < SENDER_COLORS.len());
        // The hash is fixed, so a sender's colour doesn't change between runs.
        assert_eq!(sender_slot(""), (0xcbf2_9ce4_8422_2325u64 % 8) as usize);
    }

    #[test]
    fn the_sender_key_is_the_address_when_there_is_one() {
        let mut m = message_with(&[]);
        m.from = "Alice Smith".into();
        m.from_email = "alice@example.com".into();
        assert_eq!(sender_key(&m), "alice@example.com");
        // A spoofed name with a different address gets a different key.
        let mut spoof = message_with(&[]);
        spoof.from = "Alice Smith".into();
        spoof.from_email = "alice@evil.example".into();
        assert_ne!(sender_key(&m), sender_key(&spoof));
        assert_eq!(sender_line(&m), "Alice Smith <alice@example.com>");
        m.from_email = String::new();
        assert_eq!(sender_key(&m), "Alice Smith");
        assert_eq!(sender_line(&m), "Alice Smith");
    }

    #[test]
    fn senders_are_spread_over_the_palette() {
        let names = [
            "Alice", "Bob", "Carol", "Dan", "Erin", "Frank", "Grace", "Heidi", "Ivan", "Judy",
        ];
        let used: std::collections::BTreeSet<usize> =
            names.iter().map(|n| sender_slot(n)).collect();
        assert!(used.len() >= 4, "{used:?}");
    }

    #[test]
    fn reply_and_forward_prefixes_do_not_change_a_subject() {
        assert_eq!(base_subject("Re: Re: Fwd: Hello"), "hello");
        assert_eq!(base_subject("  RE:hello "), "hello");
        assert_eq!(base_subject("Hello"), base_subject("re: hello"));
        assert_ne!(base_subject("Hello"), base_subject("Hello again"));
    }

    #[test]
    fn labels_nest_under_their_parents() {
        let names = [
            "2011/Moving".to_string(),
            "2011".to_string(),
            "Work".to_string(),
        ];
        let tree = label_tree(names.iter());
        assert_eq!(tree.children.len(), 2);
        let parent = &tree.children["2011"];
        assert_eq!(
            parent.label.as_deref(),
            Some("2011"),
            "a label can be its own parent"
        );
        assert_eq!(
            parent.children["Moving"].label.as_deref(),
            Some("2011/Moving")
        );
        assert!(tree.children["Work"].children.is_empty());
    }

    #[test]
    fn a_search_waits_for_the_pause_unless_asked_to_go_now() {
        let now = Instant::now();
        assert_eq!(search_wait(None, false, now), Duration::ZERO);
        assert_eq!(search_wait(Some(now), true, now), Duration::ZERO);
        let typing = search_wait(Some(now), false, now);
        assert!(
            typing > Duration::ZERO && typing <= SEARCH_PAUSE,
            "{typing:?}"
        );
        let later = now + SEARCH_PAUSE;
        assert_eq!(search_wait(Some(now), false, later), Duration::ZERO);
    }

    #[test]
    fn list_dates_follow_the_gmail_rules() {
        use chrono::{Local, TimeZone};
        let at = |y, mo, d, h, mi| Local.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap();
        let now = at(2026, 11, 14, 15, 0);
        // Today, and within the last 12 hours even across midnight: the time.
        assert_eq!(
            list_time(at(2026, 11, 14, 11, 15).timestamp(), now),
            "11:15 AM"
        );
        let early = at(2026, 11, 14, 3, 0);
        assert_eq!(
            list_time(at(2026, 11, 13, 20, 0).timestamp(), early),
            "8:00 PM"
        );
        // Earlier this year: month and day.
        assert_eq!(list_time(at(2026, 11, 2, 9, 0).timestamp(), now), "Nov 2");
        // An earlier year: an ISO date.
        assert_eq!(
            list_time(at(2025, 12, 31, 23, 0).timestamp(), now),
            "2025-12-31"
        );
        assert_eq!(list_time(0, now), "");
    }

    #[test]
    fn full_dates_are_iso_with_the_weekday() {
        use chrono::{Local, TimeZone};
        let ts = Local
            .with_ymd_and_hms(2026, 11, 14, 15, 0, 0)
            .unwrap()
            .timestamp();
        let full = full_date(ts);
        assert!(full.starts_with("2026-11-14T15:00:00"), "{full}");
        assert!(full.ends_with(" (Saturday)"), "{full}");
    }

    #[test]
    fn a_label_selects_with_its_parents_open() {
        assert_eq!(
            ancestor_paths("Work/Projects/Q1"),
            vec!["Work", "Work/Projects"]
        );
        assert_eq!(ancestor_paths("Inbox"), Vec::<String>::new());
        assert_eq!(ancestor_paths("Work/"), vec!["Work"]);
    }

    #[test]
    fn times_show_local_time_without_a_zone() {
        assert_eq!(format_time(0), "");
        let shown = format_time(1_794_303_000);
        assert!(shown.contains("2026"), "{shown}");
        assert!(!shown.contains("+") && !shown.contains("UTC"), "{shown}");
    }

    #[test]
    fn chips_leave_out_the_current_label() {
        let m = message_with(&["Work", "\\Starred", "Home"]);
        // \Starred is shown by the star column, not as a chip.
        assert_eq!(row_chips(&m, Some("Work")), vec!["Home"]);
    }

    #[test]
    fn chips_leave_out_inbox_only_in_mailbox_views() {
        let m = message_with(&["\\Inbox", "Work"]);
        // All Mail and system folders are mailbox views: no Inbox chip.
        assert_eq!(row_chips(&m, None), vec!["Work"]);
        assert_eq!(row_chips(&m, Some("\\Starred")), vec!["Work"]);
        // A label view keeps Inbox.
        assert_eq!(row_chips(&m, Some("Work")), vec!["\\Inbox"]);
    }

    #[test]
    fn system_labels_come_first() {
        let m = message_with(&["Zeta", "\\Important", "Alpha"]);
        assert_eq!(row_chips(&m, None), vec!["\\Important", "Alpha", "Zeta"]);
    }
}
