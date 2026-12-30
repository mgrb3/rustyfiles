//! HyperDownload's page (`Location::Downloads`, the sidebar's row above the Recycle Bin) and its window: what is downloading, with
//! the molten bar, and what was downloaded, with the space it takes. The design is in `notes/hyperdownload-ui.md`.
//!
//! THE MOLTEN BAR. One bar a download, split into the pieces its connections fetch (each as wide as its share of the file). The
//! written part of a piece is ember (HyperDownload's colour); where a connection is writing at this moment its fill ends in a hot cap.
//! A torrent's bar is its piece map: 120 cells, each as ember as the share of that stretch that has arrived.
//!
//! THE DATA. A watch (every [`EVERY`]) asks the running add-on for its active and waiting downloads (it is never started from here: a
//! page that only looks must not start it) and, for each torrent, its piece map. The finished list is `hd_history`, read again when it
//! changes, with which files are still there and the free space of the Downloads folder's drive looked at off the UI thread.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use rf_ui::IconName as L;
use rf_ui::{Icon, h_flex, v_flex};
use rf_ui::FluentBuilder as _;
use gpui::*;
use rf_core::format;
use serde_json::{Value, json};

use crate::hd_history::{self, Entry};
use crate::hyperdownload::Rpc;
use crate::t;
use crate::theme::{self, Palette};

/// The start argument (and the message to a running rustyfiles) that opens HyperDownload's window.
pub const LAUNCH_ARG: &str = "--downloads";

/// The same, sent by the switch button of hyperdownload's own window: this page is the one that opens from now on.
pub const PAGE_ARG: &str = "--downloads-page";

/// How often the add-on is asked.
const EVERY: Duration = Duration::from_millis(800);
/// How many speed readings the skyline keeps (a minute).
const HISTORY: usize = 100;
/// The piece map's cells.
const MAP_CELLS: usize = 120;

/// Brighter highlight derived from the active explorer accent color for the leading edge of active download segments.
fn accent_hot(p: &Palette) -> Hsla {
    Hsla { l: (p.accent.l + 0.22).min(0.95), ..p.accent }
}

/// One file inside a torrent, managed live from the Downloads page (include/exclude and priority).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TorrentFile {
    /// 1-based index as aria2 / HyperDownload RPC expects.
    pub index: usize,
    pub path: String,
    pub name: String,
    pub length: u64,
    pub completed: u64,
    pub selected: bool,
    /// 0 = skip/exclude, 1 = normal, 2 = high priority (downloaded first).
    pub priority: u8,
}

/// A download the add-on is working on.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Live {
    pub gid: String,
    pub torrent: bool,
    pub name: String,
    /// "active", "paused", "waiting", "error".
    pub status: String,
    pub total: u64,
    pub done: u64,
    pub speed: u64,
    /// Connections (HTTP) or peers (torrent).
    pub links: u64,
    /// Active upload speed in bytes/sec (torrents).
    pub up_speed: u64,
    /// Primary source URL (HTTP downloads), used for "Copy link".
    pub url: String,
    /// [start, end, written, a connection on it].
    pub segments: Vec<(u64, u64, u64, bool)>,
    /// '0'..='9' a cell (a torrent's).
    pub map: String,
    pub error: String,
    /// The file list waits for the user's choice.
    pub choosing: bool,
    /// A finished torrent that goes on sharing until its ratio or time limit (HyperDownload issue 5), and what it has sent.
    pub seeding: bool,
    /// True when a finished torrent's seeding is currently paused (stays in Seeding tab until files are removed).
    pub seed_paused: bool,
    pub uploaded: u64,
    pub eta: Option<u64>,
    /// A magnet whose file list is still asked of the peers (nothing to show in numbers yet).
    pub searching: bool,
    /// Waiting to reconnect after a dropped connection (HTTP downloads resume from where they stopped).
    pub reconnecting: bool,
    pub last_error: String,
    /// Paused while waiting for the user to confirm the destination folder.
    pub awaiting_dir: bool,
    /// Sequential piece download mode enabled (first/last pieces + sliding window in order).
    pub sequential: bool,
    /// Per-download speed limit in bytes/sec (0 = unlimited).
    pub limit_bps: u64,
    /// True when force-started past the queue concurrency limit.
    /// Playable main torrent file `(1-based index, display name)` while downloading.
    pub watch: Option<(usize, String)>,
    /// The files of a torrent (populated from `aria2.tellStatus`).
    pub files: Vec<TorrentFile>,
}

/// A torrent's main file when rustyfiles can play it while it downloads (its number from 1, its name). Pure.
pub fn watchable(v: &Value) -> Option<(usize, String)> {
    if v.get("hdKind").and_then(Value::as_str) != Some("torrent") || v.get("hdSeeding").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let main = v.get("hdMainFile").and_then(Value::as_str).and_then(|m| m.parse::<usize>().ok()).filter(|m| *m > 0)?;
    let path = v.get("files")?.as_array()?.get(main - 1)?.get("path")?.as_str()?;
    let path = std::path::Path::new(path);
    if !rf_player::can_open(path) {
        return None;
    }
    Some((main, path.file_name()?.to_string_lossy().into_owned()))
}

fn parse_torrent_files(v: &Value) -> Vec<TorrentFile> {
    v.get("files")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|f| {
                    let index = f.get("index").and_then(|x| x.as_str().and_then(|s| s.parse().ok()).or_else(|| x.as_u64().map(|n| n as usize)))?;
                    let path = f.get("path").and_then(Value::as_str).unwrap_or_default().to_string();
                    let name = path.rsplit(['/', '\\']).next().unwrap_or(&path).to_string();
                    let selected = f.get("selected").and_then(Value::as_str).is_none_or(|s| s == "true");
                    let priority = f
                        .get("hdPriority")
                        .and_then(|x| x.as_u64().map(|n| n as u8).or_else(|| x.as_str().and_then(|s| s.parse().ok())))
                        .unwrap_or(if selected { 1 } else { 0 });
                    Some(TorrentFile {
                        index,
                        path,
                        name,
                        length: num(f, "length"),
                        completed: num(f, "completedLength"),
                        selected,
                        priority,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Whether a download is a magnet still getting its file list from the peers: a torrent waiting, with no size yet, no choice to make
/// and no error (HyperDownload reports it so until the list arrives). Pure.
pub fn is_searching(v: &Value) -> bool {
    v.get("hdKind").and_then(Value::as_str) == Some("torrent")
        && v.get("status").and_then(Value::as_str) == Some("waiting")
        && num(v, "totalLength") == 0
        && v.get("hdChoice").and_then(Value::as_bool) != Some(true)
        && v.get("errorMessage").and_then(Value::as_str).is_none_or(str::is_empty)
}

fn num(v: &Value, k: &str) -> u64 {
    v.get(k).and_then(|x| x.as_str().and_then(|s| s.parse().ok()).or(x.as_u64())).unwrap_or(0)
}

/// One download from aria2's status object (with HyperDownload's own fields).
pub fn live_of(v: &Value) -> Live {
    let torrent = v.get("hdKind").and_then(Value::as_str) == Some("torrent");
    let file = v.pointer("/files/0/path").and_then(Value::as_str).filter(|p| !p.is_empty()).map(PathBuf::from);
    let name = if torrent {
        v.get("hdTitle").and_then(Value::as_str).filter(|s| !s.is_empty()).or_else(|| v.pointer("/bittorrent/info/name").and_then(Value::as_str)).unwrap_or_default().to_string()
    } else {
        file.as_ref().and_then(|f| f.file_name()).map(|n| n.to_string_lossy().into_owned()).or_else(|| v.pointer("/files/0/uris/0/uri").and_then(Value::as_str).map(crate::hyperdownload::label_of)).unwrap_or_default()
    };
    let segments = v
        .get("hdSegments")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|s| Some((s.get(0)?.as_u64()?, s.get(1)?.as_u64()?, s.get(2)?.as_u64()?, s.get(3)?.as_bool()?))).collect())
        .unwrap_or_default();
    let (total, done, speed) = (num(v, "totalLength"), num(v, "completedLength"), num(v, "downloadSpeed"));
    let eta = v.get("hdEta").and_then(Value::as_u64).or_else(|| (speed > 0 && total > done).then(|| (total - done) / speed));
    Live {
        gid: v.get("gid").and_then(Value::as_str).unwrap_or_default().to_string(),
        torrent,
        name,
        status: v.get("status").and_then(Value::as_str).unwrap_or_default().to_string(),
        total,
        done,
        speed,
        links: num(v, "connections"),
        up_speed: num(v, "uploadSpeed"),
        url: v.pointer("/files/0/uris/0/uri").and_then(Value::as_str).unwrap_or_default().to_string(),
        segments,
        map: v.get("hdMap").and_then(Value::as_str).unwrap_or_default().to_string(),
        error: v.get("errorMessage").and_then(Value::as_str).unwrap_or_default().to_string(),
        choosing: v.get("hdChoice").and_then(Value::as_bool) == Some(true),
        seeding: v.get("hdSeeding").and_then(Value::as_bool) == Some(true),
        seed_paused: v.get("hdSeedPaused").and_then(Value::as_bool) == Some(true),
        uploaded: num(v, "uploadLength"),
        eta,
        searching: is_searching(v),
        reconnecting: v.get("hdReconnecting").and_then(Value::as_bool) == Some(true),
        last_error: v.get("hdLastError").and_then(Value::as_str).unwrap_or_default().to_string(),
        awaiting_dir: v.get("hdAwaitingDir").and_then(Value::as_bool) == Some(true),
        sequential: v.get("hdSequential").and_then(Value::as_bool) == Some(true),
        limit_bps: num(v, "hdDownloadLimit").max(num(v, "maxDownloadLimit")),
        watch: watchable(v),
        files: if torrent { parse_torrent_files(v) } else { Vec::new() },
    }
}

/// The bar of a magnet still looking for its peers: a stripe that goes along it (still, with animations off), in place of an empty
/// "0 %" (the user, 2026-12-08: a magnet stood at "%0, 0 bayt" with no sign that anything was going on).
pub fn searching_bar(id: impl Into<ElementId>, p: &Palette) -> AnyElement {
    let stripe = div().absolute().top_0().h_full().w(relative(0.3)).rounded_full().bg(p.accent.opacity(0.7));
    let stripe = if crate::settings::animations() {
        stripe
            .with_animation(id, Animation::new(Duration::from_millis(1400)).repeat().with_easing(ease_in_out), |el, t| el.left(relative(t * 1.3 - 0.3)))
            .into_any_element()
    } else {
        stripe.left(relative(0.35)).into_any_element()
    };
    div().relative().h(px(6.)).w_full().rounded_full().overflow_hidden().bg(p.divider).child(stripe).into_any_element()
}

/// One look at the add-on: its downloads (torrents with their piece maps; the files only of the torrents in `expanded`), or `None`
/// when it is not running. With `allow_autostart` it is started when downloads were left unfinished.
fn fetch(rpc: &Option<Rpc>, allow_autostart: bool, expanded: &[String]) -> (Option<Rpc>, Option<Vec<Live>>) {
    if let Some(r) = rpc
        && let Some(list) = list_of(r, expanded)
    {
        return (Some(r.clone()), Some(list));
    }
    let next = crate::hyperdownload::running()
        .or_else(|| (allow_autostart && crate::hyperdownload::has_unfinished_jobs()).then(|| crate::hyperdownload::connect().ok()).flatten());
    let Some(r) = next else { return (None, None) };
    // (no answer to the list is not an empty one: the page keeps what it shows)
    let list = list_of(&r, expanded);
    (Some(r), list)
}

/// `None` when it does not answer: a list with a part missing would look as if downloads had gone.
fn list_of(r: &Rpc, expanded: &[String]) -> Option<Vec<Live>> {
    let mut all: Vec<Value> = Vec::new();
    for (m, p) in [("aria2.tellActive", vec![]), ("aria2.tellWaiting", vec![json!(0), json!(1000)])] {
        let Value::Array(a) = r.call(m, p).ok()? else { return None };
        all.extend(a);
    }
    // (a torrent whose seeding was paused by hand is a finished one to aria2)
    if let Value::Array(a) = r.call("aria2.tellStopped", vec![json!(0), json!(1000)]).ok()? {
        all.extend(a.into_iter().filter(|v| v.get("hdSeedPaused").and_then(Value::as_bool) == Some(true)));
    }
    let row = |v: &Value| {
        let mut l = live_of(v);
        if l.torrent
            && let Ok(full) = r.call("aria2.tellStatus", vec![json!(l.gid)])
        {
            l.map = full.get("hdMap").and_then(Value::as_str).unwrap_or_default().to_string();
            if expanded.contains(&l.gid) {
                l.files = parse_torrent_files(&full);
            }
        }
        l
    };
    Some(all.iter().map(row).collect())
}

/// What to ask about the disk `folder` is on: its drive (`C:\`), and where there are no drive letters the folder itself, since
/// another disk can be mounted anywhere above it.
fn volume_root(folder: &std::path::Path) -> PathBuf {
    if cfg!(windows) { folder.components().take(1).collect::<PathBuf>().join("\\") } else { folder.to_path_buf() }
}

/// What the finished list needs from the disk: whether each file is still there, and the Downloads folder's free space.
fn look_at_disk(list: &[Entry], folder: Option<PathBuf>) -> (Vec<bool>, Option<u64>) {
    let there = list.iter().map(|e| e.path.exists()).collect();
    let free = folder.or_else(dirs::download_dir).and_then(|d| {
        rf_win::volume::volume_info(&volume_root(&d)).ok().map(|v| v.free)
    });
    (there, free)
}

/// Filter cycle order: All -> Torrents -> Downloads -> All.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KindFilter {
    All,
    Torrents,
    Downloads,
}

impl KindFilter {
    fn next(self) -> Self {
        match self {
            Self::All => Self::Torrents,
            Self::Torrents => Self::Downloads,
            Self::Downloads => Self::All,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::All => t!("Tümü"),
            Self::Torrents => t!("Torrentler"),
            Self::Downloads => t!("İndirilenler"),
        }
    }

    fn icon(self) -> L {
        match self {
            Self::All => L::ListFilter,
            Self::Torrents => L::Magnet,
            Self::Downloads => L::ArrowDown,
        }
    }

    fn matches(self, is_torrent: bool) -> bool {
        match self {
            Self::All => true,
            Self::Torrents => is_torrent,
            Self::Downloads => !is_torrent,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SortCol {
    Name,
    State,
    Size,
    Speed,
}

/// Date range filter for the Downloaded tab (cycles All -> Today -> Last 7 days -> Last 30 days -> All).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DateFilter {
    All,
    Today,
    Last7Days,
    Last30Days,
}

impl DateFilter {
    fn next(self) -> Self {
        match self {
            Self::All => Self::Today,
            Self::Today => Self::Last7Days,
            Self::Last7Days => Self::Last30Days,
            Self::Last30Days => Self::All,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::All => t!("Tüm tarihler"),
            Self::Today => t!("Bugün"),
            Self::Last7Days => t!("Son 7 gün"),
            Self::Last30Days => t!("Son 30 gün"),
        }
    }

    fn matches(self, finished_ms: i64, now_ms: i64) -> bool {
        const DAY_MS: i64 = 86_400_000;
        let age = now_ms.saturating_sub(finished_ms).max(0);
        match self {
            Self::All => true,
            Self::Today => age <= DAY_MS,
            Self::Last7Days => age <= 7 * DAY_MS,
            Self::Last30Days => age <= 30 * DAY_MS,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DoneSortCol {
    Name,
    FileType,
    Size,
    Date,
}

const FOLDER_TYPE_KEY: &str = "FOLDER";

/// Returns the filter-chip key for a finished download (`"MKV"`, `"ZIP"`, or `"FOLDER"` for folder torrents), or `None` if unknown.
/// Avoids filesystem `is_dir()` calls on the UI thread.
fn done_type_key(e: &Entry) -> Option<String> {
    if let Some(ext) = crate::torrent_choice::file_ext(&e.name) {
        Some(ext)
    } else if e.torrent {
        Some(FOLDER_TYPE_KEY.to_string())
    } else {
        None
    }
}

fn type_chip_label(key: &str) -> String {
    if key == FOLDER_TYPE_KEY {
        t!("Klasör").to_string()
    } else {
        key.to_string()
    }
}

fn entry_file_type(e: &Entry) -> String {
    match done_type_key(e) {
        Some(k) => type_chip_label(&k),
        None => "—".to_string(),
    }
}

/// Collects `(key, count)` chips ordered by descending count, then ascending key, capped at `max`.
fn top_type_chips<I>(keys: I, max: usize) -> Vec<(String, usize)>
where
    I: IntoIterator<Item = String>,
{
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for k in keys {
        *counts.entry(k).or_insert(0) += 1;
    }
    let mut out: Vec<(String, usize)> = counts.into_iter().collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out.truncate(max);
    out
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct DeletePref {
    pub(crate) save: bool,
    pub(crate) delete_files: bool,
}

fn delete_pref_path() -> Option<PathBuf> {
    crate::settings::local_data_dir().map(|d| d.join("hyperdownload-delete-pref.json"))
}

pub(crate) fn load_delete_pref() -> DeletePref {
    let Some(path) = delete_pref_path() else { return DeletePref::default() };
    let Ok(bytes) = std::fs::read(path) else { return DeletePref::default() };
    let Ok(v) = serde_json::from_slice::<Value>(&bytes) else { return DeletePref::default() };
    DeletePref {
        save: v.get("save").and_then(Value::as_bool).unwrap_or(false),
        delete_files: v.get("deleteFiles").and_then(Value::as_bool).unwrap_or(false),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ViewTab {
    #[default]
    All,
    Downloading,
    Seeding,
    Downloaded,
}

impl ViewTab {
    fn next(self) -> Self {
        match self {
            Self::All => Self::Downloading,
            Self::Downloading => Self::Seeding,
            Self::Seeding => Self::Downloaded,
            Self::Downloaded => Self::All,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::All => t!("Tümü"),
            Self::Downloading => t!("İndiriliyor"),
            Self::Seeding => t!("Seed ediliyor"),
            Self::Downloaded => t!("İndirildi"),
        }
    }

    fn icon(self) -> L {
        match self {
            Self::All => L::Layers,
            Self::Downloading => L::ArrowDown,
            Self::Seeding => L::Upload,
            Self::Downloaded => L::Check,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct UiPrefs {
    filter: KindFilter,
    view_tab: ViewTab,
    sort: Option<(SortCol, bool)>,
}

impl Default for KindFilter {
    fn default() -> Self {
        Self::All
    }
}

fn ui_prefs_path() -> Option<PathBuf> {
    crate::settings::local_data_dir().map(|d| d.join("hyperdownload-ui-prefs.json"))
}

fn load_ui_prefs() -> UiPrefs {
    let Some(path) = ui_prefs_path() else { return UiPrefs::default() };
    let Ok(bytes) = std::fs::read(path) else { return UiPrefs::default() };
    let Ok(v) = serde_json::from_slice::<Value>(&bytes) else { return UiPrefs::default() };
    let filter = match v.get("filter").and_then(Value::as_str) {
        Some("torrents") => KindFilter::Torrents,
        Some("downloads") => KindFilter::Downloads,
        _ => KindFilter::All,
    };
    let view_tab = match v.get("sectionFilter").and_then(Value::as_str) {
        Some("downloading") => ViewTab::Downloading,
        Some("seeding") => ViewTab::Seeding,
        Some("downloaded") => ViewTab::Downloaded,
        _ => ViewTab::All,
    };
    let sort_col = match v.get("sortCol").and_then(Value::as_str) {
        Some("name") => Some(SortCol::Name),
        Some("state") => Some(SortCol::State),
        Some("size") => Some(SortCol::Size),
        Some("speed") => Some(SortCol::Speed),
        _ => None,
    };
    let sort_asc = v.get("sortAsc").and_then(Value::as_bool).unwrap_or(true);
    UiPrefs { filter, view_tab, sort: sort_col.map(|c| (c, sort_asc)) }
}

fn save_ui_prefs(prefs: UiPrefs) {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let Some(path) = ui_prefs_path() else { return };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let filter = match prefs.filter {
        KindFilter::All => "all",
        KindFilter::Torrents => "torrents",
        KindFilter::Downloads => "downloads",
    };
    let view_tab = match prefs.view_tab {
        ViewTab::All => "all",
        ViewTab::Downloading => "downloading",
        ViewTab::Seeding => "seeding",
        ViewTab::Downloaded => "downloaded",
    };
    let (sort_col, sort_asc) = match prefs.sort {
        Some((SortCol::Name, asc)) => (Value::from("name"), asc),
        Some((SortCol::State, asc)) => (Value::from("state"), asc),
        Some((SortCol::Size, asc)) => (Value::from("size"), asc),
        Some((SortCol::Speed, asc)) => (Value::from("speed"), asc),
        None => (Value::Null, true),
    };
    let v = json!({ "filter": filter, "sectionFilter": view_tab, "sortCol": sort_col, "sortAsc": sort_asc });
    if let Ok(bytes) = serde_json::to_vec_pretty(&v) {
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = path.with_file_name(format!("hyperdownload-ui-prefs.{}.{n}.tmp", std::process::id()));
        if std::fs::write(&tmp, bytes).is_ok() {
            if crate::hd_categories::rename_retry(&tmp, &path).is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
        } else {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

pub(crate) fn save_delete_pref(pref: DeletePref) {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let Some(path) = delete_pref_path() else { return };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let v = json!({ "save": pref.save, "deleteFiles": pref.delete_files });
    if let Ok(bytes) = serde_json::to_vec_pretty(&v) {
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = path.with_file_name(format!("hyperdownload-delete-pref.{}.{n}.tmp", std::process::id()));
        if std::fs::write(&tmp, bytes).is_ok() {
            if crate::hd_categories::rename_retry(&tmp, &path).is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
        } else {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

fn state_rank(d: &Live) -> u8 {
    if d.awaiting_dir {
        0
    } else if d.status == "error" {
        1
    } else if d.reconnecting {
        2
    } else if d.searching {
        3
    } else if d.choosing {
        4
    } else if d.status == "active" && !d.seeding {
        5
    } else if d.status == "paused" {
        6
    } else if d.seeding {
        7
    } else {
        8
    }
}

fn cmp_live(a: &Live, b: &Live, col: SortCol, asc: bool) -> std::cmp::Ordering {
    let ord = match col {
        SortCol::Name => a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()),
        SortCol::State => state_rank(a).cmp(&state_rank(b)).then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase())),
        SortCol::Size => a.total.cmp(&b.total).then_with(|| a.done.cmp(&b.done)),
        SortCol::Speed => a.speed.cmp(&b.speed),
    };
    if asc { ord } else { ord.reverse() }
}

fn sort_live_refs(rows: &mut [&Live], sort: Option<(SortCol, bool)>) {
    let Some((col, asc)) = sort else { return };
    rows.sort_by(|a, b| cmp_live(a, b, col, asc));
}

#[cfg(test)]
fn sort_live(rows: &mut [Live], sort: Option<(SortCol, bool)>) {
    let Some((col, asc)) = sort else { return };
    rows.sort_by(|a, b| cmp_live(a, b, col, asc));
}

#[derive(Clone, PartialEq, Eq)]
struct DoneCacheKey {
    history_gen: u64,
    history_len: usize,
    cat_gen: u64,
    query: String,
    filter: KindFilter,
    active_category: Option<String>,
    done_ext: Option<String>,
    done_date: DateFilter,
    done_sort: (DoneSortCol, bool),
    date_bucket: u64,
}

pub struct TfTreeCache {
    gid: String,
    files_len: usize,
    sort: (crate::torrent_choice::SortCol, bool),
    tree: crate::torrent_choice::Tree,
    ext_chips: Vec<(String, usize)>,
    all_folder_paths: std::collections::HashSet<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum QueuePower {
    #[default]
    Off,
    Sleep,
    Hibernate,
    Shutdown,
}

impl QueuePower {
    fn next(self, hibernate_ok: bool) -> Self {
        match self {
            Self::Off => Self::Sleep,
            Self::Sleep if hibernate_ok => Self::Hibernate,
            Self::Sleep => Self::Shutdown,
            Self::Hibernate => Self::Shutdown,
            Self::Shutdown => Self::Off,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Off => t!("Kuyruk bitince…"),
            Self::Sleep => t!("Uyku"),
            Self::Hibernate => t!("Hazırda beklet"),
            Self::Shutdown => t!("Kapat"),
        }
    }

    fn to_dock_action(self) -> Option<rf_win::dock::power::Action> {
        match self {
            Self::Off => None,
            Self::Sleep => Some(rf_win::dock::power::Action::Sleep),
            Self::Hibernate => Some(rf_win::dock::power::Action::Hibernate),
            Self::Shutdown => Some(rf_win::dock::power::Action::Shutdown),
        }
    }
}

/// What "When queue finishes" goes by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QueueState {
    /// Nothing has run since it was chosen.
    Idle,
    /// Downloads run, or wait for their turn.
    Running,
    /// Nothing runs, and not because all is done: the computer stays on.
    Held,
    Finished,
}

/// The downloads that ran since "When queue finishes" was chosen. Paused or failed ones counted as finished, and the computer was
/// turned off with everything still to download.
#[derive(Default)]
struct QueueWatch {
    /// ... and whether each was paused when last seen.
    ran: std::collections::HashMap<String, bool>,
}

impl QueueWatch {
    /// Those that ran and are not in the list any more: they ended, one way or another.
    fn left(&self, live: &[Live]) -> Vec<String> {
        self.ran.iter().filter(|(gid, paused)| !**paused && !live.iter().any(|d| d.gid == **gid)).map(|(gid, _)| gid.clone()).collect()
    }

    /// `failed`: those of `left` that ended with an error.
    fn look(&mut self, live: &[Live], failed: &std::collections::HashSet<String>) -> QueueState {
        let mut running = false;
        for d in live {
            if !d.seeding && matches!(d.status.as_str(), "active" | "waiting") {
                running = true;
                self.ran.insert(d.gid.clone(), false);
            } else if let Some(paused) = self.ran.get_mut(&d.gid) {
                *paused = !d.seeding && !d.seed_paused;
            }
        }
        // (one that was paused and then taken off the list was given up, not finished)
        self.ran.retain(|gid, paused| !*paused || live.iter().any(|d| d.gid == *gid));
        if running {
            QueueState::Running
        } else if self.ran.is_empty() {
            QueueState::Idle
        } else if self.ran.values().any(|paused| *paused) || self.ran.keys().all(|gid| failed.contains(gid)) {
            QueueState::Held
        } else {
            QueueState::Finished
        }
    }
}

pub struct DownloadsView {
    rpc: Option<Rpc>,
    /// `None`: the add-on is not running.
    live: Option<Vec<Live>>,
    speeds: VecDeque<u64>,
    history: Vec<Entry>,
    there: Vec<bool>,
    free: Option<u64>,
    history_gen: u64,
    /// Torrent GID whose live file manager panel is expanded (at most one at a time so shared filter inputs never double-mount).
    expanded_torrent: Option<String>,
    /// Current filter mode (All -> Torrents -> Downloads -> All).
    filter: KindFilter,
    /// Active sort column and direction (`true` = ascending).
    sort: Option<(SortCol, bool)>,
    /// Selected live/seeding download GIDs (supports single, Ctrl+click, Shift+click, Ctrl+A).
    selected: std::collections::HashSet<String>,
    /// Anchor GID for Shift+click / drag range selection.
    anchor: Option<String>,
    /// True while holding left mouse button to drag-select a group of rows.
    dragging_select: bool,
    /// Selected finished download paths (supports single, Ctrl+click, Shift+click, drag-select, Ctrl+A).
    selected_done: std::collections::HashSet<PathBuf>,
    anchor_done: Option<PathBuf>,
    dragging_done: bool,
    /// Download/torrent categories (name, color, optional save folder) and active category filter.
    cat_store: std::sync::Arc<crate::hd_categories::Store>,
    cat_gen: u64,
    active_category: Option<String>,
    /// Cached filtered & sorted `history` indices so polling / drag-select never re-sorts unchanged history.
    done_cache: std::cell::RefCell<Option<(DoneCacheKey, Vec<usize>)>>,
    /// Active top-level tab: Downloading, Seeding, or Downloaded.
    view_tab: ViewTab,
    /// Global search input across downloads, seeding torrents, torrent files, and finished history.
    search: Option<Entity<rf_ui::input::InputState>>,
    search_query: String,
    /// Downloaded tab filters & sorting (name uses global `search`).
    done_ext: Option<String>,
    done_date: DateFilter,
    done_sort: (DoneSortCol, bool),
    /// "Manage files & priority" panel filters & sorting.
    tf_search: Option<Entity<rf_ui::input::InputState>>,
    tf_search_val: String,
    tf_min_mb: Option<Entity<rf_ui::input::InputState>>,
    tf_min_mb_val: String,
    tf_size_unit: crate::torrent_choice::SizeUnit,
    tf_ext: Option<String>,
    tf_sort: (crate::torrent_choice::SortCol, bool),
    tf_open_folders: std::collections::HashMap<String, bool>,
    tf_filter_closed: std::collections::HashSet<String>,
    tf_last_filter_key: (String, Option<String>, u64),
    tf_tree_cache: std::cell::RefCell<Option<TfTreeCache>>,
    tf_scroll: gpui::UniformListScrollHandle,
    tf_inputs_reset: bool,
    /// The torrent whose "Trackers & peers" panel is open, and what was last read for it.
    expanded_trackers: Option<String>,
    tracker_meta: Option<Value>,
    tracker_peers: Option<Value>,
    /// "When queue finishes…": what to do, whether a download ran since it was chosen, and the seconds left before it is done.
    queue_power: QueuePower,
    queue_watch: QueueWatch,
    queue_waiting_extract: bool,
    power_countdown: Option<(QueuePower, u32)>,
    hibernate_offered: bool,
    _input_subs: Vec<Subscription>,
    /// Keyboard focus handle so Delete / Ctrl+A / Escape work right after clicking a row.
    focus_handle: FocusHandle,
    _watch: Task<()>,
}

impl DownloadsView {
    pub fn new(_windowed: bool, cx: &mut Context<Self>) -> Self {
        let prefs = load_ui_prefs();
        cx.background_executor().spawn(async move { crate::hd_categories::prune_missing_paths() }).detach();
        let initial_cat_store = crate::hd_categories::load_arc();
        let initial_cat_gen = crate::hd_categories::generation();
        let hibernate_offered = rf_win::dock::power::hibernate_offered();
        let watch = cx.spawn(async move |this, cx| {
            let mut last_scan: Option<std::time::Instant> = None;
            let mut last_free_check: std::time::Instant = std::time::Instant::now();
            let mut last_there_check: std::time::Instant = std::time::Instant::now();
            let mut last_tracker_check: Option<std::time::Instant> = None;
            let mut last_countdown_tick: Option<std::time::Instant> = None;
            let mut last_limits: Option<std::time::Instant> = None;
            let mut miss_counts: std::collections::HashMap<String, u8> = std::collections::HashMap::new();
            loop {
                let Ok((rpc, expanded, exp_trackers)) = this.update(cx, |v, _| {
                    let exp = if v.view_tab == ViewTab::Downloaded {
                        Vec::new()
                    } else {
                        v.expanded_torrent.iter().cloned().collect::<Vec<_>>()
                    };
                    let trk = if v.view_tab == ViewTab::Downloaded {
                        None
                    } else {
                        v.expanded_trackers.clone()
                    };
                    (v.rpc.clone(), exp, trk)
                }) else {
                    break;
                };
                let allow_autostart = last_scan.is_none_or(|t| t.elapsed() >= Duration::from_secs(15));
                if allow_autostart && rpc.is_none() {
                    last_scan = Some(std::time::Instant::now());
                }
                let need_trackers = exp_trackers.is_some() && last_tracker_check.is_none_or(|t| t.elapsed() >= Duration::from_secs(2));
                let trk_gid = exp_trackers.filter(|_| need_trackers);
                if need_trackers {
                    last_tracker_check = Some(std::time::Instant::now());
                }
                let limits_due = last_limits.is_none_or(|t| t.elapsed() >= Duration::from_secs(3));
                if limits_due {
                    last_limits = Some(std::time::Instant::now());
                }
                let watched = this.update(cx, |v, _| (v.queue_power != QueuePower::Off).then(|| v.queue_watch.ran.clone())).ok().flatten();
                let (rpc, live, trk_data, limits_new, look_new, failed) = cx
                    .background_executor()
                    .spawn(async move {
                        let (r, l) = fetch(&rpc, allow_autostart, &expanded);
                        let trk = trk_gid.map(|g| {
                            let (trackers, peers) = crate::hyperdownload::trackers_and_peers(&g);
                            (g, trackers, peers)
                        });
                        let limits_new = limits_due && crate::hyperdownload::look_at_limits(r.as_ref());
                        // (hyperdownload's own window may have changed them)
                        crate::hd_categories::look_again();
                        // (and the look both windows share: this one kept the old colours until it was opened again)
                        let look_new = limits_due && crate::hd_look::look_again();
                        let ended = watched.zip(l.as_deref()).map(|(ran, live)| QueueWatch { ran }.left(live)).unwrap_or_default();
                        let is_error = |gid: &String| {
                            r.as_ref().and_then(|r| r.call("aria2.tellStatus", vec![json!(gid)]).ok()).is_some_and(|s| s.get("status").and_then(Value::as_str) == Some("error"))
                        };
                        let failed: std::collections::HashSet<String> = ended.into_iter().filter(is_error).collect();
                        (r, l, trk, limits_new, look_new, failed)
                    })
                    .await;
                let reload = this.update(cx, |v, cx| {
                    let live = if live.is_none() && rpc.is_some() { v.live.clone() } else { live };
                    v.rpc = rpc;
                    if limits_new {
                        cx.notify();
                    }
                    if look_new {
                        cx.refresh_windows();
                    }
                    // Prune stale GIDs from selection/expanded sets only when we have a live snapshot.
                    if let Some(rows) = live.as_ref() {
                        let live_ids: std::collections::HashSet<&str> = rows.iter().map(|d| d.gid.as_str()).collect();
                        if v.expanded_torrent.as_deref().is_some_and(|g| !live_ids.contains(g)) {
                            v.expanded_torrent = None;
                            v.tf_ext = None;
                            v.tf_search_val.clear();
                            v.tf_min_mb_val.clear();
                            v.tf_open_folders.clear();
                            v.tf_filter_closed.clear();
                            v.tf_last_filter_key = (String::new(), None, 0);
                            *v.tf_tree_cache.borrow_mut() = None;
                            v.tf_inputs_reset = true;
                        }
                        v.selected.retain(|g| live_ids.contains(g.as_str()));
                        if v.anchor.as_deref().is_some_and(|a| !live_ids.contains(a)) {
                            v.anchor = None;
                        }
                        let missing: std::collections::HashSet<String> = v
                            .cat_store
                            .assignments
                            .keys()
                            .filter_map(|k| k.strip_prefix("gid:"))
                            .filter(|g| !live_ids.contains(*g))
                            .map(str::to_string)
                            .collect();
                        miss_counts.retain(|g, _| !live_ids.contains(g.as_str()) && missing.contains(g));
                        let mut ready_to_prune = false;
                        for g in missing {
                            let count = miss_counts.entry(g).or_insert(0);
                            *count = count.saturating_add(1);
                            if *count >= 3 {
                                ready_to_prune = true;
                            }
                        }
                        if ready_to_prune {
                            let mut keep_ids: std::collections::HashSet<String> = live_ids.iter().map(|s| s.to_string()).collect();
                            for (g, &c) in &miss_counts {
                                if c < 3 {
                                    keep_ids.insert(g.clone());
                                }
                            }
                            miss_counts.retain(|_, c| *c < 3);
                            cx.background_executor()
                                .spawn(async move {
                                    let refs: std::collections::HashSet<&str> = keep_ids.iter().map(String::as_str).collect();
                                    crate::hd_categories::prune_gids(&refs);
                                })
                                .detach();
                        }
                    } else {
                        miss_counts.clear();
                    }
                    let total: u64 = live.as_ref().map_or(0, |l| l.iter().map(|d| d.speed).sum());
                    let running = live.as_ref().is_some_and(|l| l.iter().any(|d| d.status == "active" && !d.seeding));
                    let emptied = !running && total == 0 && !v.speeds.is_empty();
                    if running || total > 0 {
                        v.speeds.push_back(total);
                    } else {
                        v.speeds.clear();
                    }
                    while v.speeds.len() > HISTORY {
                        v.speeds.pop_front();
                    }
                    if let Some((g, meta, peers)) = trk_data
                        && v.expanded_trackers.as_deref() == Some(g.as_str())
                    {
                        v.tracker_meta = meta;
                        v.tracker_peers = peers;
                        cx.notify();
                    }
                    if live != v.live || total > 0 || emptied {
                        v.live = live;
                        cx.notify();
                    }
                    // "When queue finishes…": the countdown starts when nothing is left to download
                    // (an add-on that does not answer has not finished: the computer stays on)
                    let queue = match (&v.live, v.queue_power) {
                        (_, QueuePower::Off) => QueueState::Idle,
                        (Some(live), _) => v.queue_watch.look(live, &failed),
                        (None, _) if v.power_countdown.is_some() => QueueState::Finished,
                        (None, _) => QueueState::Idle,
                    };
                    if v.queue_power == QueuePower::Off {
                        v.queue_watch = QueueWatch::default();
                        v.queue_waiting_extract = false;
                        v.power_countdown = None;
                        last_countdown_tick = None;
                    } else if matches!(queue, QueueState::Running | QueueState::Held) {
                        v.queue_waiting_extract = false;
                        if v.power_countdown.take().is_some() {
                            last_countdown_tick = None;
                            cx.notify();
                        }
                    } else if queue == QueueState::Finished {
                        if crate::hyperdownload::active_auto_extracts() > 0 {
                            if !v.queue_waiting_extract {
                                v.queue_waiting_extract = true;
                                cx.notify();
                            }
                            v.power_countdown = None;
                            last_countdown_tick = None;
                        } else {
                            v.queue_waiting_extract = false;
                            match v.power_countdown {
                                None => {
                                    v.power_countdown = Some((v.queue_power, 30));
                                    last_countdown_tick = Some(std::time::Instant::now());
                                    cx.notify();
                                }
                                Some((act, secs)) => {
                                    if last_countdown_tick.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
                                        last_countdown_tick = Some(std::time::Instant::now());
                                        if secs <= 1 {
                                            v.power_countdown = None;
                                            v.queue_watch = QueueWatch::default();
                                            v.queue_power = QueuePower::Off;
                                            if let Some(dock_act) = act.to_dock_action() {
                                                std::thread::spawn(move || {
                                                    let _ = rf_win::dock::power::perform(dock_act);
                                                });
                                            }
                                        } else {
                                            v.power_countdown = Some((act, secs - 1));
                                        }
                                        cx.notify();
                                    }
                                }
                            }
                        }
                    }
                    let hist = (v.history_gen != hd_history::generation()).then(hd_history::generation);
                    let cats = (v.cat_gen != crate::hd_categories::generation()).then(crate::hd_categories::generation);
                    (hist, cats)
                });
                match reload {
                    Ok((hist_gen, cat_gen)) => {
                        let periodic_there = hist_gen.is_none() && last_there_check.elapsed() >= Duration::from_secs(30);
                        let periodic_free = hist_gen.is_none() && !periodic_there && last_free_check.elapsed() >= Duration::from_secs(15);
                        if let Some(generation) = hist_gen {
                            let folder = this.update(cx, |_, cx| crate::hyperdownload::download_folder(cx.global::<crate::settings::Settings>())).ok().flatten();
                            let (list, (there, free)) = cx
                                .background_executor()
                                .spawn(async move {
                                    let list = hd_history::load();
                                    let disk = look_at_disk(&list, folder);
                                    (list, disk)
                                })
                                .await;
                            last_there_check = std::time::Instant::now();
                            last_free_check = last_there_check;
                            let _ = this.update(cx, |v, cx| {
                                let valid_paths: std::collections::HashSet<&PathBuf> = list.iter().map(|e| &e.path).collect();
                                v.selected_done.retain(|p| valid_paths.contains(p));
                                if v.anchor_done.as_ref().is_some_and(|a| !valid_paths.contains(a)) {
                                    v.anchor_done = None;
                                }
                                v.history = list;
                                v.there = there;
                                v.free = free;
                                v.history_gen = generation;
                                cx.notify();
                            });
                        } else if periodic_there {
                            let (list, folder) = this
                                .update(cx, |v, cx| {
                                    (v.history.clone(), crate::hyperdownload::download_folder(cx.global::<crate::settings::Settings>()))
                                })
                                .unwrap_or_default();
                            let (there, free) = cx.background_executor().spawn(async move { look_at_disk(&list, folder) }).await;
                            last_there_check = std::time::Instant::now();
                            last_free_check = last_there_check;
                            let _ = this.update(cx, |v, cx| {
                                if v.there != there || v.free != free {
                                    v.there = there;
                                    v.free = free;
                                    cx.notify();
                                }
                            });
                        } else if periodic_free {
                            let folder = this.update(cx, |_, cx| crate::hyperdownload::download_folder(cx.global::<crate::settings::Settings>())).ok().flatten();
                            let free = cx
                                .background_executor()
                                .spawn(async move {
                                    let empty: Vec<Entry> = Vec::new();
                                    look_at_disk(&empty, folder).1
                                })
                                .await;
                            last_free_check = std::time::Instant::now();
                            let _ = this.update(cx, |v, cx| {
                                if v.free != free {
                                    v.free = free;
                                    cx.notify();
                                }
                            });
                        }
                        if let Some(cgen) = cat_gen {
                            let store = cx.background_executor().spawn(async move { crate::hd_categories::load_arc() }).await;
                            let _ = this.update(cx, |v, cx| {
                                if v.active_category.as_deref().is_some_and(|id| store.find(id).is_none()) {
                                    v.active_category = None;
                                }
                                v.cat_store = store;
                                v.cat_gen = cgen;
                                cx.notify();
                            });
                        }
                    }
                    Err(_) => break,
                }
                cx.background_executor().timer(EVERY).await;
            }
        });
        DownloadsView {
            rpc: None,
            live: None,
            speeds: VecDeque::new(),
            history: Vec::new(),
            there: Vec::new(),
            free: None,
            history_gen: 0,
            expanded_torrent: None,
            filter: prefs.filter,
            sort: prefs.sort,
            selected: std::collections::HashSet::new(),
            anchor: None,
            dragging_select: false,
            selected_done: std::collections::HashSet::new(),
            anchor_done: None,
            dragging_done: false,
            cat_store: initial_cat_store,
            cat_gen: initial_cat_gen,
            active_category: None,
            done_cache: std::cell::RefCell::new(None),
            view_tab: prefs.view_tab,
            search: None,
            search_query: String::new(),
            done_ext: None,
            done_date: DateFilter::All,
            done_sort: (DoneSortCol::Date, false),
            tf_search: None,
            tf_search_val: String::new(),
            tf_min_mb: None,
            tf_min_mb_val: String::new(),
            tf_size_unit: crate::torrent_choice::SizeUnit::Mb,
            tf_ext: None,
            tf_sort: (crate::torrent_choice::SortCol::Name, true),
            tf_open_folders: std::collections::HashMap::new(),
            tf_filter_closed: std::collections::HashSet::new(),
            tf_last_filter_key: (String::new(), None, 0),
            tf_tree_cache: std::cell::RefCell::new(None),
            tf_scroll: gpui::UniformListScrollHandle::new(),
            tf_inputs_reset: false,
            expanded_trackers: None,
            tracker_meta: None,
            tracker_peers: None,
            queue_power: QueuePower::Off,
            queue_watch: QueueWatch::default(),
            queue_waiting_extract: false,
            power_countdown: None,
            hibernate_offered,
            _input_subs: Vec::new(),
            focus_handle: cx.focus_handle(),
            _watch: watch,
        }
    }

    fn category_for_live(&self, d: &Live) -> Option<&crate::hd_categories::Category> {
        if let Some(c) = self.cat_store.for_gid(&d.gid) {
            return Some(c);
        }
        if d.seeding {
            for e in &self.history {
                if e.torrent && e.name == d.name {
                    if let Some(c) = e.category.as_deref().and_then(|id| self.cat_store.find(id)).or_else(|| self.cat_store.for_path(&e.path)) {
                        return Some(c);
                    }
                }
            }
        }
        None
    }

    fn live_matches_query(&self, d: &Live, q: &str) -> bool {
        if q.is_empty() {
            return true;
        }
        if d.name.to_lowercase().contains(q) || d.url.to_lowercase().contains(q) {
            return true;
        }
        if self.category_for_live(d).is_some_and(|c| c.name.to_lowercase().contains(q)) {
            return true;
        }
        d.files.iter().any(|f| f.name.to_lowercase().contains(q) || f.path.to_lowercase().contains(q))
    }

    fn entry_matches_query(&self, e: &Entry, q: &str) -> bool {
        if q.is_empty() {
            return true;
        }
        if e.name.to_lowercase().contains(q)
            || e.source.to_lowercase().contains(q)
            || e.path.to_string_lossy().to_lowercase().contains(q)
        {
            return true;
        }
        e.category
            .as_deref()
            .and_then(|id| self.cat_store.find(id))
            .or_else(|| self.cat_store.for_path(&e.path))
            .is_some_and(|c| c.name.to_lowercase().contains(q))
    }

    fn visible_live_and_seeding(&self) -> (Vec<&Live>, Vec<&Live>) {
        let q = self.search_query.trim().to_lowercase();
        let mut seeding: Vec<&Live> = Vec::new();
        let mut live: Vec<&Live> = Vec::new();
        if let Some(rows) = self.live.as_deref() {
            for d in rows {
                if !self.filter.matches(d.torrent) {
                    continue;
                }
                if let Some(ref cat_id) = self.active_category
                    && self.category_for_live(d).map(|c| c.id.as_str()) != Some(cat_id.as_str())
                {
                    continue;
                }
                if !self.live_matches_query(d, &q) {
                    continue;
                }
                if d.seeding {
                    seeding.push(d);
                } else {
                    live.push(d);
                }
            }
        }
        sort_live_refs(&mut live, self.sort);
        sort_live_refs(&mut seeding, self.sort);
        (seeding, live)
    }

    fn visible_order_gids(&self) -> Vec<String> {
        let (seeding, live) = self.visible_live_and_seeding();
        match self.view_tab {
            ViewTab::All => live.into_iter().chain(seeding).map(|d| d.gid.clone()).collect(),
            ViewTab::Downloading => live.into_iter().map(|d| d.gid.clone()).collect(),
            ViewTab::Seeding => seeding.into_iter().map(|d| d.gid.clone()).collect(),
            ViewTab::Downloaded => Vec::new(),
        }
    }

    fn select_row(&mut self, gid: String, ctrl: bool, shift: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_handle.focus(window, cx);
        if shift
            && let Some(anchor) = self.anchor.clone()
        {
            let order = self.visible_order_gids();
            if let (Some(a), Some(b)) = (order.iter().position(|g| g == &anchor), order.iter().position(|g| g == &gid)) {
                let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                if !ctrl {
                    self.selected.clear();
                }
                for g in &order[lo..=hi] {
                    self.selected.insert(g.clone());
                }
                cx.notify();
                return;
            }
        }
        if ctrl {
            if !self.selected.remove(&gid) {
                self.selected.insert(gid.clone());
            }
            self.anchor = Some(gid);
        } else {
            self.selected_done.clear();
            self.anchor_done = None;
            self.selected.clear();
            self.selected.insert(gid.clone());
            self.anchor = Some(gid);
            self.dragging_select = true;
        }
        cx.notify();
    }

    fn filtered_done_items(&self) -> Vec<(usize, &Entry, bool)> {
        let q = self.search_query.trim().to_lowercase();
        let key = DoneCacheKey {
            history_gen: self.history_gen,
            history_len: self.history.len(),
            cat_gen: self.cat_gen,
            query: q.clone(),
            filter: self.filter,
            active_category: self.active_category.clone(),
            done_ext: self.done_ext.clone(),
            done_date: self.done_date,
            done_sort: self.done_sort,
            date_bucket: (hd_history::now_ms() / 60_000) as u64,
        };
        let cached_indices: Vec<usize> = {
            let mut slot = self.done_cache.borrow_mut();
            if let Some((ref k, ref idxs)) = *slot
                && *k == key
            {
                idxs.clone()
            } else {
                let now_ms = hd_history::now_ms();
                let mut indices: Vec<usize> = self
                    .history
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| {
                        self.filter.matches(e.torrent)
                            && self.entry_matches_query(e, &q)
                            && self.done_date.matches(e.finished_ms, now_ms)
                            && match self.done_ext.as_deref() {
                                Some(ext) => done_type_key(e).as_deref() == Some(ext),
                                None => true,
                            }
                            && match self.active_category.as_deref() {
                                Some(cid) => {
                                    e.category.as_deref() == Some(cid)
                                        || self.cat_store.for_path(&e.path).map(|c| c.id.as_str()) == Some(cid)
                                }
                                None => true,
                            }
                    })
                    .map(|(i, _)| i)
                    .collect();
                let (col, asc) = self.done_sort;
                indices.sort_by(|&ai, &bi| {
                    let (a, b) = (&self.history[ai], &self.history[bi]);
                    let ord = match col {
                        DoneSortCol::Name => a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()),
                        DoneSortCol::FileType => {
                            entry_file_type(a)
                                .to_ascii_lowercase()
                                .cmp(&entry_file_type(b).to_ascii_lowercase())
                                .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
                        }
                        DoneSortCol::Size => a.size.cmp(&b.size).then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase())),
                        DoneSortCol::Date => a.finished_ms.cmp(&b.finished_ms).then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase())),
                    };
                    if asc { ord } else { ord.reverse() }
                });
                *slot = Some((key, indices.clone()));
                indices
            }
        };
        cached_indices
            .into_iter()
            .filter_map(|i| self.history.get(i).map(|e| (i, e, self.there.get(i).copied().unwrap_or(true))))
            .collect()
    }

    fn toggle_done_sort(&mut self, col: DoneSortCol, cx: &mut Context<Self>) {
        if self.done_sort.0 == col {
            self.done_sort.1 = !self.done_sort.1;
        } else {
            self.done_sort = (col, matches!(col, DoneSortCol::Name | DoneSortCol::FileType));
        }
        cx.notify();
    }

    fn toggle_tf_sort(&mut self, col: crate::torrent_choice::SortCol, cx: &mut Context<Self>) {
        if self.tf_sort.0 == col {
            self.tf_sort.1 = !self.tf_sort.1;
        } else {
            self.tf_sort = (col, !matches!(col, crate::torrent_choice::SortCol::Size));
        }
        cx.notify();
    }

    fn cycle_done_date(&mut self, cx: &mut Context<Self>) {
        self.done_date = self.done_date.next();
        cx.notify();
    }

    fn any_input_focused(&self, window: &Window, cx: &App) -> bool {
        [&self.search, &self.tf_search, &self.tf_min_mb]
            .into_iter()
            .any(|opt| opt.as_ref().is_some_and(|e| e.read(cx).focus_handle(cx).is_focused(window)))
    }

    fn clear_focused_nonempty_input(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.search.as_ref().is_some_and(|s| s.read(cx).focus_handle(cx).is_focused(window)) && !self.search_query.is_empty() {
            if let Some(ref s) = self.search {
                s.update(cx, |st, cx| st.set_value("", window, cx));
            }
            self.search_query.clear();
            cx.notify();
            return true;
        }
        if self.tf_search.as_ref().is_some_and(|s| s.read(cx).focus_handle(cx).is_focused(window)) && !self.tf_search_val.is_empty() {
            if let Some(ref s) = self.tf_search {
                s.update(cx, |st, cx| st.set_value("", window, cx));
            }
            self.tf_search_val.clear();
            cx.notify();
            return true;
        }
        if self.tf_min_mb.as_ref().is_some_and(|s| s.read(cx).focus_handle(cx).is_focused(window)) && !self.tf_min_mb_val.is_empty() {
            if let Some(ref s) = self.tf_min_mb {
                s.update(cx, |st, cx| st.set_value("", window, cx));
            }
            self.tf_min_mb_val.clear();
            cx.notify();
            return true;
        }
        false
    }

    fn visible_done_paths(&self) -> Vec<PathBuf> {
        if !matches!(self.view_tab, ViewTab::All | ViewTab::Downloaded) {
            return Vec::new();
        }
        self.filtered_done_items().into_iter().map(|(_, e, _)| e.path.clone()).collect()
    }

    fn select_done_row(&mut self, path: PathBuf, ctrl: bool, shift: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_handle.focus(window, cx);
        if shift
            && let Some(anchor) = self.anchor_done.clone()
        {
            let order = self.visible_done_paths();
            if let (Some(a), Some(b)) = (order.iter().position(|p| p == &anchor), order.iter().position(|p| p == &path)) {
                let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                if !ctrl {
                    self.selected_done.clear();
                }
                for p in &order[lo..=hi] {
                    self.selected_done.insert(p.clone());
                }
                cx.notify();
                return;
            }
        }
        if ctrl {
            if !self.selected_done.remove(&path) {
                self.selected_done.insert(path.clone());
            }
            self.anchor_done = Some(path);
        } else {
            self.selected.clear();
            self.anchor = None;
            self.selected_done.clear();
            self.selected_done.insert(path.clone());
            self.anchor_done = Some(path);
            self.dragging_done = true;
        }
        cx.notify();
    }

    fn drag_select_done_to(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if !self.dragging_done {
            return;
        }
        let Some(anchor) = self.anchor_done.clone() else { return };
        let order = self.visible_done_paths();
        if let (Some(a), Some(b)) = (order.iter().position(|p| p == &anchor), order.iter().position(|p| p == &path)) {
            let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
            let next: std::collections::HashSet<PathBuf> = order[lo..=hi].iter().cloned().collect();
            if next != self.selected_done {
                self.selected_done = next;
                cx.notify();
            }
        }
    }

    fn drag_select_to(&mut self, gid: String, cx: &mut Context<Self>) {
        if !self.dragging_select {
            return;
        }
        let Some(anchor) = self.anchor.clone() else { return };
        let order = self.visible_order_gids();
        if let (Some(a), Some(b)) = (order.iter().position(|g| g == &anchor), order.iter().position(|g| g == &gid)) {
            let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
            let next: std::collections::HashSet<String> = order[lo..=hi].iter().cloned().collect();
            if next != self.selected {
                self.selected = next;
                cx.notify();
            }
        }
    }

    fn end_drag_select(&mut self) {
        self.dragging_select = false;
        self.dragging_done = false;
    }

    /// Invoked by `Delete` / `Shift+Delete` (via both GPUI actions inside `FolderView` and raw key events).
    pub(crate) fn trigger_delete_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.trigger_delete_key_mode(false, window, cx);
    }

    pub(crate) fn delete_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.trigger_delete_key(window, cx);
    }

    fn trigger_delete_key_mode(&mut self, permanent: bool, window: &mut Window, cx: &mut Context<Self>) {
        let gids: Vec<String> = self.visible_order_gids().into_iter().filter(|g| self.selected.contains(g)).collect();
        if !gids.is_empty() {
            self.prompt_delete_selected(gids, window, cx);
            return;
        }
        let done: Vec<PathBuf> = self.visible_done_paths().into_iter().filter(|p| self.selected_done.contains(p)).collect();
        if !done.is_empty() {
            self.delete_done(done, permanent, window, cx);
        }
    }

    /// Deletes finished downloads' files, asking first as Settings › "Confirm before deleting" says. The Status Center does it, so
    /// progress, undo and the open folders behave as in every other view. Rows whose file is gone already just leave the list.
    fn delete_done(&mut self, paths: Vec<PathBuf>, permanent: bool, window: &mut Window, cx: &mut Context<Self>) {
        // (what the last look at the disk found: no file check on the interface thread)
        let (paths, gone): (Vec<PathBuf>, Vec<PathBuf>) = paths.into_iter().partition(|p| self.is_there(p));
        if !gone.is_empty() {
            cx.background_executor().spawn(async move { hd_history::forget_many(&gone) }).detach();
        }
        let Some(first) = paths.first() else { return };
        let pref = cx.global::<crate::settings::Settings>().confirm_delete;
        if !crate::ops::delete_asks(false, false, permanent, pref, rf_win::recycle_settings::windows_asks_before_recycling) {
            self.delete_done_now(paths, permanent, cx);
            return;
        }
        let what = if paths.len() == 1 { format!("\"{}\"", rf_core::history::display_name(first)) } else { crate::i18n::items(paths.len()) };
        let (title, msg, kind) = if permanent {
            (t!("Kalıcı olarak silinsin mi?"), t!("geri alınamayacak şekilde silinecek."), crate::prompt::Kind::Danger)
        } else {
            (t!("Geri dönüşüm kutusuna taşınsın mı?"), t!("geri dönüşüm kutusuna taşınacak."), crate::prompt::Kind::Primary)
        };
        let me = cx.entity().downgrade();
        crate::prompt::show(
            title,
            Some(format!("{what} {msg}")),
            None,
            vec![
                crate::prompt::Button::new(t!("Sil"), kind, move |_, _, cx| {
                    let _ = me.update(cx, |v, cx| v.delete_done_now(paths.clone(), permanent, cx));
                    Ok(())
                }),
                crate::prompt::Button::cancel(),
            ],
            window,
            cx,
        );
    }

    /// The rows leave the list once their files have really left the disk: the delete can fail or be cancelled, and forgetting a row
    /// first lost a file that was still there. Looked at off the interface thread for a while; a file still there keeps its row.
    fn delete_done_now(&mut self, paths: Vec<PathBuf>, permanent: bool, cx: &mut Context<Self>) {
        self.selected_done.clear();
        self.anchor_done = None;
        cx.notify();
        crate::status_center::delete(cx, paths.clone(), permanent);
        let bg = cx.background_executor().clone();
        cx.background_executor()
            .spawn(async move {
                let mut left = paths;
                for _ in 0..240 {
                    bg.timer(Duration::from_millis(500)).await;
                    let (still, gone): (Vec<PathBuf>, Vec<PathBuf>) = left.into_iter().partition(|p| std::fs::symlink_metadata(p).is_ok());
                    if !gone.is_empty() {
                        hd_history::forget_many(&gone);
                    }
                    if still.is_empty() {
                        return;
                    }
                    left = still;
                }
            })
            .detach();
    }

    fn select_all_visible(&mut self, cx: &mut Context<Self>) {
        let live_gids: std::collections::HashSet<String> = self.visible_order_gids().into_iter().collect();
        if self.view_tab == ViewTab::All && !live_gids.is_empty() {
            self.selected = live_gids;
            self.selected_done.clear();
            self.anchor_done = None;
        } else {
            self.selected = live_gids;
            self.selected_done = self.visible_done_paths().into_iter().collect();
        }
        cx.notify();
    }

    fn clear_selection(&mut self, cx: &mut Context<Self>) {
        if !self.selected.is_empty() || !self.selected_done.is_empty() {
            self.selected.clear();
            self.anchor = None;
            self.selected_done.clear();
            self.anchor_done = None;
            cx.notify();
        }
    }

    fn set_view_tab(&mut self, tab: ViewTab, cx: &mut Context<Self>) {
        if self.view_tab == tab {
            return;
        }
        self.view_tab = tab;
        self.selected.clear();
        self.anchor = None;
        self.selected_done.clear();
        self.anchor_done = None;
        let prefs = UiPrefs { filter: self.filter, view_tab: self.view_tab, sort: self.sort };
        cx.background_executor().spawn(async move { save_ui_prefs(prefs) }).detach();
        cx.notify();
    }

    fn cycle_view_tab(&mut self, cx: &mut Context<Self>) {
        self.set_view_tab(self.view_tab.next(), cx);
    }

    fn cycle_filter(&mut self, cx: &mut Context<Self>) {
        self.filter = self.filter.next();
        self.done_ext = None;
        let prefs = UiPrefs { filter: self.filter, view_tab: self.view_tab, sort: self.sort };
        cx.background_executor().spawn(async move { save_ui_prefs(prefs) }).detach();
        cx.notify();
    }

    fn toggle_sort(&mut self, col: SortCol, cx: &mut Context<Self>) {
        self.sort = match self.sort {
            Some((c, asc)) if c == col => Some((col, !asc)),
            _ => Some((col, true)),
        };
        let prefs = UiPrefs { filter: self.filter, view_tab: self.view_tab, sort: self.sort };
        cx.background_executor().spawn(async move { save_ui_prefs(prefs) }).detach();
        cx.notify();
    }

    fn command_many(&mut self, method: &'static str, gids: Vec<String>, cx: &mut Context<Self>) {
        let Some(rpc) = self.rpc.clone() else { return };
        if gids.is_empty() {
            return;
        }
        cx.background_executor()
            .spawn(async move {
                for g in gids {
                    let _ = rpc.call(method, vec![json!(g)]);
                }
            })
            .detach();
    }

    fn delete_items(&mut self, gids: Vec<String>, delete_files: bool, cx: &mut Context<Self>) {
        let method = if delete_files { "hd.removeWithFiles" } else { "aria2.remove" };
        for g in &gids {
            self.selected.remove(g);
            if self.expanded_torrent.as_deref() == Some(g.as_str()) {
                self.expanded_torrent = None;
            }
        }
        self.command_many(method, gids, cx);
        cx.notify();
    }

    /// Handles the `"Stop and remove"` confirmation for direct HTTP downloads, including the race where a download
    /// finishes while the confirmation dialog is open (accepts pre-snapshotted `(gid, url, name)` hints).
    fn delete_http_stop_and_remove(&mut self, items: Vec<(String, String, String)>, cx: &mut Context<Self>) {
        let gids: Vec<String> = items.iter().map(|(g, _, _)| g.clone()).collect();
        let resolved: Vec<(String, String, String)> = items
            .into_iter()
            .map(|(g, snap_url, snap_name)| {
                let (url, name) = if !snap_url.is_empty() || !snap_name.is_empty() {
                    (snap_url, snap_name)
                } else {
                    self.live
                        .as_deref()
                        .and_then(|rows| rows.iter().find(|d| d.gid == g))
                        .map(|d| (d.url.clone(), d.name.clone()))
                        .unwrap_or_default()
                };
                (g, url, name)
            })
            .collect();
        for g in &gids {
            self.selected.remove(g);
            if self.expanded_torrent.as_deref() == Some(g.as_str()) {
                self.expanded_torrent = None;
                *self.tf_tree_cache.borrow_mut() = None;
            }
        }
        if let Some(ref mut rows) = self.live {
            rows.retain(|d| !gids.contains(&d.gid));
        }
        cx.background_executor()
            .spawn(async move {
                crate::hyperdownload::stop_and_remove_http_gids_with_hints(&resolved);
            })
            .detach();
        cx.notify();
    }

    fn prompt_delete_selected(&mut self, gids: Vec<String>, window: &mut Window, cx: &mut Context<Self>) {
        if gids.is_empty() {
            return;
        }
        let all = self.live.clone().unwrap_or_default();
        let has_torrent = gids.iter().any(|g| all.iter().any(|d| &d.gid == g && d.torrent));
        if !has_torrent {
            let has_active_http = gids
                .iter()
                .any(|g| all.iter().any(|d| &d.gid == g && !d.torrent && d.status != "error" && d.status != "complete"));
            if !has_active_http {
                self.delete_items(gids, false, cx);
                return;
            }
            let me_yes = cx.entity().downgrade();
            // Snapshot (gid, url, name) immediately when opening the prompt so hints survive if the download finishes
            // and leaves `self.live` before the user clicks "Stop and remove".
            let items_yes: Vec<(String, String, String)> = gids
                .iter()
                .map(|g| {
                    let (u, n) = all
                        .iter()
                        .find(|d| &d.gid == g)
                        .map(|d| (d.url.clone(), d.name.clone()))
                        .unwrap_or_default();
                    (g.clone(), u, n)
                })
                .collect();
            let msg = if gids.len() == 1 {
                all.iter()
                    .find(|d| d.gid == gids[0])
                    .map(|d| t!("\"{name}\" şu anda indiriliyor. İndirme durdurulup listeden kaldırılsın mı?").replace("{name}", &d.name))
                    .unwrap_or_else(|| t!("\"{name}\" şu anda indiriliyor. İndirme durdurulup listeden kaldırılsın mı?").replace("{name}", &gids[0]))
            } else {
                t!("{count} seçili indirme etkin. İndirmeler durdurulup listeden kaldırılsın mı?").replace("{count}", &gids.len().to_string())
            };
            let buttons = vec![
                crate::prompt::Button::new(t!("Durdur ve kaldır"), crate::prompt::Kind::Primary, move |_, _, cx| {
                    let items = items_yes.clone();
                    let _ = me_yes.update(cx, |v, cx| v.delete_http_stop_and_remove(items, cx));
                    Ok(())
                }),
                crate::prompt::Button::cancel(),
            ];
            crate::prompt::show_with_checks(t!("Etkin indirme durdurulsun mu?"), Some(msg), Vec::new(), Vec::new(), buttons, None, window, cx);
            return;
        }
        let pref = load_delete_pref();
        let save_toggle = std::rc::Rc::new(std::cell::Cell::new(pref.save));
        let save_a = save_toggle.clone();
        let save_b = save_toggle.clone();
        let me_a = cx.entity().downgrade();
        let me_b = cx.entity().downgrade();
        let gids_a = gids.clone();
        let gids_b = gids;
        let msg = if gids_a.len() == 1 {
            all.iter()
                .find(|d| d.gid == gids_a[0])
                .map(|d| t!("\"{name}\" kaldırılsın mı?\nYalnızca torrent kaydını mı yoksa indirilen dosyaları da mı silmek istediğinizi seçin.").replace("{name}", &d.name))
                .unwrap_or_else(|| t!("Seçili torrent kaldırılsın mı?").to_string())
        } else {
            t!("{count} seçili öğe kaldırılsın mı?\nYalnızca torrent kayıtlarını mı yoksa indirilen dosyaları da mı silmek istediğinizi seçin.").replace("{count}", &gids_a.len().to_string())
        };
        let check = crate::prompt::Check {
            label: t!("Son seçimimi hatırla").into(),
            note: SharedString::default(),
            on: save_toggle,
        };
        let only_kind = if pref.save && pref.delete_files { crate::prompt::Kind::Normal } else { crate::prompt::Kind::Primary };
        let files_kind = if pref.save && pref.delete_files { crate::prompt::Kind::Primary } else { crate::prompt::Kind::Normal };
        crate::prompt::show_with_checks(
            t!("Torrenti sil"),
            Some(msg),
            Vec::new(),
            vec![check],
            vec![
                crate::prompt::Button::new(t!("Yalnızca torrent"), only_kind, move |_, _, cx| {
                    let p = DeletePref { save: save_a.get(), delete_files: false };
                    cx.background_executor().spawn(async move { save_delete_pref(p) }).detach();
                    let _ = me_a.update(cx, |v, cx| v.delete_items(gids_a.clone(), false, cx));
                    Ok(())
                }),
                crate::prompt::Button::new(t!("Torrent ve dosyalar"), files_kind, move |_, _, cx| {
                    let p = DeletePref { save: save_b.get(), delete_files: true };
                    cx.background_executor().spawn(async move { save_delete_pref(p) }).detach();
                    let _ = me_b.update(cx, |v, cx| v.delete_items(gids_b.clone(), true, cx));
                    Ok(())
                }),
                crate::prompt::Button::cancel(),
            ],
            None,
            window,
            cx,
        );
    }

    fn show_row_menu(&mut self, gid: String, pos: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        use crate::fluent_menu::{Item, Menu, MenuIcon};
        if !self.selected.contains(&gid) {
            self.selected.clear();
            self.selected.insert(gid.clone());
            self.anchor = Some(gid.clone());
            cx.notify();
        }
        let gids: Vec<String> = self.visible_order_gids().into_iter().filter(|g| self.selected.contains(g)).collect();
        if gids.is_empty() {
            return;
        }
        let all = self.live.clone().unwrap_or_default();
        let selected_rows: Vec<Live> = gids.iter().filter_map(|g| all.iter().find(|d| &d.gid == g).cloned()).collect();
        let any_active = selected_rows.iter().any(|d| (d.status == "active" && !d.seeding) || (d.seeding && !d.seed_paused));
        let any_paused = selected_rows.iter().any(|d| d.status == "paused" || d.status == "error" || d.seed_paused);
        let me = cx.entity().downgrade();
        let icon = |l: L| MenuIcon::Lucide(l);
        let mut items: Vec<Item> = Vec::new();
        if any_paused {
            let (m, list) = (me.clone(), selected_rows.iter().filter(|d| d.status == "paused" || d.status == "error" || d.seed_paused).cloned().collect::<Vec<_>>());
            items.push(Item::action(t!("Sürdür"), icon(L::Play), move |_, cx| {
                let _ = m.update(cx, |v, cx| {
                    let http_and_dl: Vec<String> = list.iter().filter(|d| !d.seeding).map(|d| d.gid.clone()).collect();
                    if !http_and_dl.is_empty() {
                        v.command_many("aria2.unpause", http_and_dl, cx);
                    }
                    for d in list.iter().filter(|d| d.seeding && d.seed_paused) {
                        v.toggle_seeding_pause(d.clone(), cx);
                    }
                });
            }));
        }
        if any_active {
            let (m, list) = (me.clone(), selected_rows.iter().filter(|d| (d.status == "active" && !d.seeding) || (d.seeding && !d.seed_paused)).cloned().collect::<Vec<_>>());
            items.push(Item::action(t!("Duraklat"), icon(L::Pause), move |_, cx| {
                let _ = m.update(cx, |v, cx| {
                    let http_and_dl: Vec<String> = list.iter().filter(|d| !d.seeding).map(|d| d.gid.clone()).collect();
                    if !http_and_dl.is_empty() {
                        v.command_many("aria2.pause", http_and_dl, cx);
                    }
                    for d in list.iter().filter(|d| d.seeding && !d.seed_paused) {
                        v.toggle_seeding_pause(d.clone(), cx);
                    }
                });
            }));
        }
        if selected_rows.len() == 1 {
            let row = &selected_rows[0];
            if !row.url.is_empty() {
                let u = row.url.clone();
                items.push(Item::action(t!("Bağlantıyı kopyala"), icon(L::Copy), move |_, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(u.clone()));
                }));
            }
            if !row.torrent && (row.status == "paused" || row.status == "error") {
                let (m, g) = (me.clone(), row.gid.clone());
                items.push(Item::action(t!("Sürdürmek için yeni bağlantı yapıştır…"), icon(L::Link), move |window, cx| {
                    let m = m.clone();
                    let g = g.clone();
                    crate::prompt::show(
                        t!("Yeni bağlantı"),
                        Some(t!("Kısmi indirme korunarak yeni bir indirme bağlantısı yapıştırın:").to_string()),
                        // (empty: with the old link in it, a pasted one landed behind it and made one broken link of the two)
                        Some((String::new(), "https://…".to_string())),
                        vec![
                            crate::prompt::Button::new(t!("Uygula"), crate::prompt::Kind::Primary, move |text, _, cx| {
                                let raw = text.unwrap_or_default().trim().to_string();
                                if !(raw.starts_with("http://") || raw.starts_with("https://")) {
                                    return Err(t!("Geçerli bir http:// veya https:// bağlantısı girin").to_string());
                                }
                                let g2 = g.clone();
                                let m2 = m.clone();
                                cx.spawn(async move |cx| {
                                    let _ = cx.background_executor().spawn(async move { crate::hyperdownload::set_url(&g2, &raw) }).await;
                                    let _ = cx.update(|cx| {
                                        let _ = m2.update(cx, |v, cx| v.refresh_now(cx));
                                    });
                                })
                                .detach();
                                Ok(())
                            }),
                            crate::prompt::Button::cancel(),
                        ],
                        window,
                        cx,
                    );
                }));
            }
            if !row.seeding && (row.status == "waiting" || row.status == "paused") {
                let (m, g) = (me.clone(), row.gid.clone());
                items.push(Item::action(t!("Zorla başlat"), icon(L::Zap), move |_, cx| {
                    let g2 = g.clone();
                    let m2 = m.clone();
                    cx.spawn(async move |cx| {
                        let _ = cx.background_executor().spawn(async move { crate::hyperdownload::force_start(&g2) }).await;
                        let _ = cx.update(|cx| {
                            let _ = m2.update(cx, |v, cx| v.refresh_now(cx));
                        });
                    })
                    .detach();
                }));
            }
            if !row.seeding {
                let (m, g, cur_lim) = (me.clone(), row.gid.clone(), row.limit_bps / 1024);
                items.push(Item::action(t!("Hız sınırı…"), icon(L::Gauge), move |window, cx| {
                    let m = m.clone();
                    let g = g.clone();
                    let init = if cur_lim == 0 { String::new() } else { cur_lim.to_string() };
                    crate::prompt::show(
                        t!("İndirme hız sınırı"),
                        Some(t!("Bu indirme için azami hız, KB/sn (0 veya boş = sınırsız):").to_string()),
                        Some((init, t!("ör. 2 MB/sn için 2048").to_string())),
                        vec![
                            crate::prompt::Button::new(t!("Uygula"), crate::prompt::Kind::Primary, move |text, _, cx| {
                                let raw = text.unwrap_or_default();
                                let trimmed = raw.trim();
                                let kbps = if trimmed.is_empty() {
                                    0
                                } else {
                                    trimmed.parse::<u64>().map_err(|_| t!("KB/sn cinsinden bir sayı girin (0 = sınırsız)").to_string())?
                                };
                                let g2 = g.clone();
                                let m2 = m.clone();
                                cx.spawn(async move |cx| {
                                    let _ = cx.background_executor().spawn(async move { crate::hyperdownload::set_item_download_limit(&g2, kbps) }).await;
                                    let _ = cx.update(|cx| {
                                        let _ = m2.update(cx, |v, cx| v.refresh_now(cx));
                                    });
                                })
                                .detach();
                                Ok(())
                            }),
                            crate::prompt::Button::cancel(),
                        ],
                        window,
                        cx,
                    );
                }));
            }
            if row.torrent && !row.searching && !row.choosing {
                let (m, g) = (me.clone(), row.gid.clone());
                items.push(Item::action(t!("Dosyaları ve önceliği yönet"), icon(L::ListChecks), move |_, cx| {
                    let _ = m.update(cx, |v, cx| v.toggle_torrent_files(g.clone(), cx));
                }));
                let (m_t, g_t) = (me.clone(), row.gid.clone());
                items.push(Item::action(t!("İzleyiciler ve eşler"), icon(L::Network), move |_, cx| {
                    let _ = m_t.update(cx, |v, cx| v.toggle_trackers_panel(g_t.clone(), cx));
                }));
                if !row.seeding {
                    let (m, g) = (me.clone(), row.gid.clone());
                    let next_seq = !row.sequential;
                    let ic = if row.sequential { L::Check } else { L::Play };
                    items.push(Item::action(t!("Sıralı indirme"), icon(ic), move |_, cx| {
                        let _ = m.update(cx, |v, cx| v.set_sequential(g.clone(), next_seq, cx));
                    }));
                }
            }
            if row.seeding {
                let (m, r) = (me.clone(), row.clone());
                items.push(Item::action(t!("Şuraya taşı…"), icon(L::FolderInput), move |_, cx| {
                    let _ = m.update(cx, |v, cx| v.move_seeding_to_folder(r.clone(), cx));
                }));
            }
        }
        if !self.cat_store.categories.is_empty() {
            if !items.is_empty() {
                items.push(Item::Separator);
            }
            let mut cat_items: Vec<Item> = Vec::new();
            for cat in &self.cat_store.categories {
                let (m, list, cid) = (me.clone(), gids.clone(), cat.id.clone());
                let dot = MenuIcon::Dot(crate::hd_categories::color_hsla(cat.color));
                cat_items.push(Item::action(cat.name.clone(), dot, move |_, cx| {
                    let _ = m.update(cx, |v, cx| v.assign_gids_to_category(list.clone(), Some(cid.clone()), false, cx));
                }));
            }
            if selected_rows.iter().any(|r| self.category_for_live(r).is_some()) {
                cat_items.push(Item::Separator);
                let (m, list) = (me.clone(), gids.clone());
                cat_items.push(Item::action(t!("Kategoriyi kaldır"), icon(L::X), move |_, cx| {
                    let _ = m.update(cx, |v, cx| v.assign_gids_to_category(list.clone(), None, false, cx));
                }));
            }
            items.push(Item::sub(t!("Kategori"), icon(L::Tag), cat_items));
            if selected_rows.len() == 1
                && let Some(domain) = crate::hd_categories::extract_site_domain(&selected_rows[0].url)
            {
                let mut site_items: Vec<Item> = Vec::new();
                for cat in &self.cat_store.categories {
                    let cid = cat.id.clone();
                    let dom = domain.clone();
                    let m = me.clone();
                    let dot = MenuIcon::Dot(crate::hd_categories::color_hsla(cat.color));
                    site_items.push(Item::action(cat.name.clone(), dot, move |_, cx| {
                        let cid = cid.clone();
                        let dom = dom.clone();
                        let m = m.clone();
                        cx.spawn(async move |cx| {
                            cx.background_executor()
                                .spawn(async move {
                                    crate::hd_categories::add_url_rule(&cid, &dom);
                                })
                                .await;
                            let _ = cx.update(|cx| {
                                let _ = m.update(cx, |v, cx| {
                                    v.cat_store = crate::hd_categories::load_arc();
                                    cx.notify();
                                });
                            });
                        })
                        .detach();
                    }));
                }
                let label = t!("Siteyi kategoriye ekle ({domain})").replace("{domain}", &domain);
                items.push(Item::sub(label, icon(L::Globe), site_items));
            }
        }
        items.push(Item::Separator);
        {
            let (m, del_list) = (me.clone(), gids.clone());
            items.push(Item::action(t!("Sil"), icon(L::Trash), move |window, cx| {
                let _ = m.update(cx, |v, cx| v.prompt_delete_selected(del_list.clone(), window, cx));
            }));
        }
        items.push(Item::Separator);
        {
            let m = me.clone();
            items.push(Item::action(t!("Tümünü seç"), icon(L::CopyCheck), move |_, cx| {
                let _ = m.update(cx, |v, cx| v.select_all_visible(cx));
            }));
        }
        if !self.selected.is_empty() {
            let m = me;
            items.push(Item::action(t!("Seçimi kaldır"), icon(L::X), move |_, cx| {
                let _ = m.update(cx, |v, cx| v.clear_selection(cx));
            }));
        }
        crate::fluent_menu::show(Menu { quick: Vec::new(), items }, pos, window, cx);
    }

    /// Expands or collapses the Trackers & peers panel under a torrent row.
    fn toggle_trackers_panel(&mut self, gid: String, cx: &mut Context<Self>) {
        if self.expanded_trackers.as_deref() == Some(gid.as_str()) {
            self.expanded_trackers = None;
            self.tracker_meta = None;
            self.tracker_peers = None;
            cx.notify();
            return;
        }
        self.expanded_trackers = Some(gid.clone());
        self.tracker_meta = None;
        self.tracker_peers = None;
        let g_bg = gid.clone();
        cx.spawn(async move |this, cx| {
            let (meta, peers) = cx
                .background_executor()
                .spawn(async move { crate::hyperdownload::trackers_and_peers(&g_bg) })
                .await;
            let _ = this.update(cx, |v, cx| {
                if v.expanded_trackers.as_deref() == Some(gid.as_str()) {
                    v.tracker_meta = meta;
                    v.tracker_peers = peers;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// Forces an immediate live status refresh (used after RPC mutations like setUrl / forceStart / speed limit).
    fn refresh_now(&mut self, cx: &mut Context<Self>) {
        let rpc = self.rpc.clone();
        let expanded: Vec<String> = self.expanded_torrent.iter().cloned().collect();
        cx.spawn(async move |this, cx| {
            let (r, live) = cx.background_executor().spawn(async move { fetch(&rpc, false, &expanded) }).await;
            let _ = this.update(cx, |v, cx| {
                v.rpc = r;
                v.live = live;
                cx.notify();
            });
        })
        .detach();
    }

    /// Expands or collapses the live file manager panel under a torrent row.
    fn toggle_torrent_files(&mut self, gid: String, cx: &mut Context<Self>) {
        if self.expanded_torrent.as_deref() == Some(gid.as_str()) {
            self.expanded_torrent = None;
        } else {
            self.expanded_torrent = Some(gid);
        }
        self.tf_ext = None;
        self.tf_search_val.clear();
        self.tf_min_mb_val.clear();
        self.tf_open_folders.clear();
        self.tf_filter_closed.clear();
        self.tf_last_filter_key = (String::new(), None, 0);
        *self.tf_tree_cache.borrow_mut() = None;
        self.tf_scroll.scroll_to_item(0, gpui::ScrollStrategy::Top);
        self.tf_inputs_reset = true;
        cx.notify();
    }

    /// Sets one or more torrent files' priorities live (`0` = skip, `1` = normal, `2` = high) with optimistic UI update.
    fn set_file_priorities(&mut self, gid: String, pairs: Vec<(usize, u8)>, cx: &mut Context<Self>) {
        if pairs.is_empty() {
            return;
        }
        let Some(rpc) = self.rpc.clone() else { return };
        if let Some(ref mut rows) = self.live
            && let Some(row) = rows.iter_mut().find(|r| r.gid == gid)
        {
            for &(rpc_idx, pri) in &pairs {
                if let Some(f) = row.files.iter_mut().find(|f| f.index == rpc_idx) {
                    f.selected = pri > 0;
                    f.priority = pri;
                }
            }
        }
        let payload: Vec<Value> = pairs.into_iter().map(|(idx, pri)| json!([idx, pri])).collect();
        cx.background_executor()
            .spawn(async move {
                let _ = rpc.call("hd.setFilePriorities", vec![json!(gid), Value::Array(payload)]);
            })
            .detach();
        cx.notify();
    }

    /// Sets one torrent file's priority live: `0` = skip/exclude, `1` = normal (include), `2` = high priority (download first).
    fn set_file_priority(&mut self, gid: String, file_index: usize, priority: u8, cx: &mut Context<Self>) {
        self.set_file_priorities(gid, vec![(file_index, priority)], cx);
    }

    /// Toggles sequential download mode (first/last pieces + sliding window in order) for a live torrent.
    fn set_sequential(&mut self, gid: String, on: bool, cx: &mut Context<Self>) {
        let Some(rpc) = self.rpc.clone() else { return };
        if let Some(ref mut rows) = self.live
            && let Some(row) = rows.iter_mut().find(|r| r.gid == gid)
        {
            row.sequential = on;
        }
        cx.background_executor()
            .spawn(async move {
                let _ = rpc.call("hd.setSequential", vec![json!(gid), json!(on)]);
            })
            .detach();
        cx.notify();
    }

    /// Assigns `gids` to `cat_id` (or removes category when `None`). When `move_pending_to_folder` is true
    /// and the category has a save folder, redirects any unstarted/awaiting-folder downloads to that folder.
    fn assign_gids_to_category(&mut self, gids: Vec<String>, cat_id: Option<String>, move_pending_to_folder: bool, cx: &mut Context<Self>) {
        let folder = cat_id
            .as_deref()
            .filter(|_| move_pending_to_folder)
            .and_then(|id| self.cat_store.find(id))
            .and_then(|c| c.folder.clone());
        let pending_gids: Vec<String> = if folder.is_some() {
            self.live
                .as_deref()
                .map(|rows| {
                    rows.iter()
                        .filter(|d| gids.contains(&d.gid) && (d.awaiting_dir || (d.status == "paused" && d.done == 0)))
                        .map(|d| d.gid.clone())
                        .collect()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let matching_history_paths: Vec<PathBuf> = self
            .live
            .as_deref()
            .map(|rows| {
                rows.iter()
                    .filter(|d| d.seeding && gids.contains(&d.gid))
                    .flat_map(|d| {
                        self.history
                            .iter()
                            .filter(move |e| {
                                e.torrent
                                    && ((!d.url.is_empty() && e.source == d.url)
                                        || (!d.name.is_empty() && e.name == d.name)
                                        || e.path.file_name().is_some_and(|n| !d.name.is_empty() && n.to_string_lossy().eq_ignore_ascii_case(&d.name)))
                            })
                            .map(|e| e.path.clone())
                    })
                    .collect()
            })
            .unwrap_or_default();
        let rpc = self.rpc.clone();
        let gids_bg = gids;
        cx.background_executor()
            .spawn(async move {
                crate::hd_categories::assign_gids(&gids_bg, cat_id.as_deref());
                crate::hd_categories::assign_paths(&matching_history_paths, cat_id.as_deref());
                hd_history::set_category_many(&matching_history_paths, cat_id);
                if let (Some(r), Some(dir)) = (rpc, folder) {
                    let dir_s = dir.display().to_string();
                    for g in pending_gids {
                        let _ = r.call("aria2.changeOption", vec![json!(g), json!({ "dir": dir_s })]);
                        let _ = r.call("aria2.unpause", vec![json!(g)]);
                    }
                }
            })
            .detach();
    }

    fn double_click_category(&mut self, cat: crate::hd_categories::Category, window: &mut Window, cx: &mut Context<Self>) {
        let selected_gids: Vec<String> = self.visible_order_gids().into_iter().filter(|g| self.selected.contains(g)).collect();
        if !selected_gids.is_empty() {
            self.assign_gids_to_category(selected_gids, Some(cat.id), true, cx);
            return;
        }
        let selected_done: Vec<PathBuf> = self.visible_done_paths().into_iter().filter(|p| self.selected_done.contains(p)).collect();
        if !selected_done.is_empty() {
            let cid = cat.id;
            cx.background_executor()
                .spawn(async move {
                    crate::hd_categories::assign_paths(&selected_done, Some(&cid));
                    hd_history::set_category_many(&selected_done, Some(cid));
                })
                .detach();
            return;
        }
        let dir = cat
            .folder
            .clone()
            .or_else(|| crate::hyperdownload::download_folder(cx.global::<crate::settings::Settings>()))
            .unwrap_or_default();
        crate::hyperdownload::ask_link_for_category(dir, Some(cat.id), window, cx);
    }

    fn double_click_live(&mut self, d: Live, cx: &mut Context<Self>) {
        if d.awaiting_dir {
            if crate::hyperdownload::is_asking(&d.gid) {
                return;
            }
            let Some(rpc) = self.rpc.clone() else { return };
            let gid = d.gid.clone();
            let (tx, rx) = futures::channel::oneshot::channel::<Option<PathBuf>>();
            rf_win::sta::run(move |owner| {
                let _ = tx.send(rf_win::dialogs::pick(owner, t!("İndirmenin kaydedileceği klasörü seçin"), rf_win::dialogs::Pick::Folder));
            });
            cx.spawn(async move |_, cx| {
                if let Ok(Some(folder)) = rx.await {
                    let dir_s = folder.display().to_string();
                    cx.background_executor()
                        .spawn(async move {
                            let _ = rpc.call("aria2.changeOption", vec![json!(gid), json!({ "dir": dir_s })]);
                            let _ = rpc.call("aria2.unpause", vec![json!(gid)]);
                        })
                        .await;
                }
            })
            .detach();
        } else if d.seeding {
            self.toggle_seeding_pause(d, cx);
        } else {
            let method = if d.status == "paused" || d.status == "error" { "aria2.unpause" } else { "aria2.pause" };
            self.command_many(method, vec![d.gid], cx);
        }
    }

    /// Pauses or resumes a seeding torrent without removing it from the Seeding tab or deleting its files.
    /// Keeps its history/category synced so it stays visible until the user explicitly removes it or deletes the files.
    fn toggle_seeding_pause(&mut self, d: Live, cx: &mut Context<Self>) {
        let Some(rpc) = self.rpc.clone() else { return };
        let gid = d.gid.clone();
        let next_paused = !d.seed_paused;
        let method = if d.seed_paused { "aria2.unpause" } else { "aria2.pause" };
        // Optimistically update UI immediately so the user sees feedback before the next poll tick.
        if let Some(ref mut rows) = self.live
            && let Some(row) = rows.iter_mut().find(|r| r.gid == gid)
        {
            row.seed_paused = next_paused;
        }
        let cfg_dir = crate::hyperdownload::download_folder(cx.global::<crate::settings::Settings>());
        cx.background_executor()
            .spawn(async move {
                if !d.seed_paused
                    && let Ok(v) = rpc.call("aria2.tellStatus", vec![json!(gid)])
                {
                    let roots = crate::hyperdownload::excluded_torrent_roots(cfg_dir.as_deref());
                    let source = if !d.url.is_empty() {
                        d.url.clone()
                    } else if let Some(hash) = v.get("infoHash").and_then(Value::as_str).filter(|h| !h.is_empty()) {
                        format!("magnet:?xt=urn:btih:{hash}")
                    } else {
                        String::new()
                    };
                    if let Some((p, clean_name)) = crate::hyperdownload::resolve_torrent_place(&v, None, &roots) {
                        let category = crate::hd_categories::copy_gid_to_path(&gid, &p);
                        hd_history::record_if_absent(Entry {
                            name: clean_name,
                            path: p,
                            size: d.total,
                            source,
                            torrent: true,
                            finished_ms: hd_history::now_ms(),
                            category,
                        });
                    }
                }
                let _ = rpc.call(method, vec![json!(gid)]);
            })
            .detach();
        cx.notify();
    }

    /// Whether a finished download's file was still there when the page last looked.
    fn is_there(&self, path: &std::path::Path) -> bool {
        self.history.iter().position(|e| e.path == path).and_then(|i| self.there.get(i).copied()).unwrap_or(true)
    }

    fn move_seeding_to_folder(&mut self, d: Live, cx: &mut Context<Self>) {
        let Some(rpc) = self.rpc.clone() else { return };
        let gid = d.gid.clone();
        let rpc_q = rpc;
        let cfg_dir = crate::hyperdownload::download_folder(cx.global::<crate::settings::Settings>());
        cx.spawn(async move |_, cx| {
            let info = cx
                .background_executor()
                .spawn(async move {
                    let v = rpc_q.call("aria2.tellStatus", vec![json!(gid)]).ok()?;
                    let roots = crate::hyperdownload::excluded_torrent_roots(cfg_dir.as_deref());
                    let (primary, name) = crate::hyperdownload::resolve_torrent_place(&v, None, &roots)?;
                    let tdir = v.get("dir").and_then(Value::as_str).filter(|s| !s.is_empty()).map(PathBuf::from);
                    let mut selected_indices: Vec<usize> = Vec::new();
                    let mut selected_paths: Vec<PathBuf> = Vec::new();
                    if let Some(arr) = v.get("files").and_then(Value::as_array) {
                        for (pos, f) in arr.iter().enumerate() {
                            let is_sel = f.get("selected").and_then(Value::as_str).is_none_or(|s| s != "false");
                            if !is_sel {
                                continue;
                            }
                            let idx0 = f
                                .get("index")
                                .and_then(|x| x.as_str().and_then(|s| s.parse::<usize>().ok()).or_else(|| x.as_u64().map(|n| n as usize)))
                                .and_then(|i| i.checked_sub(1))
                                .unwrap_or(pos);
                            selected_indices.push(idx0);
                            if let (Some(td), Some(raw)) = (&tdir, f.get("path").and_then(Value::as_str).filter(|s| !s.is_empty())) {
                                let mut full = td.clone();
                                let mut ok = true;
                                for part in raw.split(['/', '\\']).filter(|s| !s.is_empty()) {
                                    match crate::hyperdownload::safe_filename_component(part) {
                                        Some(clean) => full.push(clean),
                                        None => {
                                            ok = false;
                                            break;
                                        }
                                    }
                                }
                                if ok && full.exists() {
                                    selected_paths.push(full);
                                }
                            }
                        }
                    }
                    // For flat multi-file torrents (primary is a file while >1 selected files exist on disk), move all selected files.
                    let srcs = if primary.is_file() && selected_paths.len() > 1 {
                        selected_paths
                    } else if primary.exists() {
                        vec![primary]
                    } else {
                        selected_paths
                    };
                    if srcs.is_empty() {
                        return None;
                    }
                    let source = if !d.url.is_empty() {
                        d.url.clone()
                    } else if let Some(hash) = v.get("infoHash").and_then(Value::as_str).filter(|h| !h.is_empty()) {
                        format!("magnet:?xt=urn:btih:{hash}")
                    } else {
                        String::new()
                    };
                    let sel_opt = (!selected_indices.is_empty()).then_some(selected_indices);
                    let hash = v.get("infoHash").and_then(Value::as_str).unwrap_or_default().to_string();
                    let torrent_name = v.pointer("/bittorrent/info/name").and_then(Value::as_str).unwrap_or_default().to_string();
                    let file_count = v.get("files").and_then(Value::as_array).map_or(0, Vec::len);
                    Some((srcs, StopSeedInfo { rpc: rpc_q, gid, hash, name, size: d.total, source, selected_files: sel_opt, dir: tdir?, torrent_name, file_count }))
                })
                .await;
            let Some((srcs, stop_seed)) = info else { return };
            let _ = cx.update(|cx| move_paths_to_folder(srcs, Some(stop_seed), cx));
        })
        .detach();
    }

    fn show_category_menu(&mut self, cat: crate::hd_categories::Category, pos: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        use crate::fluent_menu::{Item, Menu, MenuIcon};
        let icon = |l: L| MenuIcon::Lucide(l);
        let me = cx.entity().downgrade();
        let mut items = Vec::new();
        {
            let (m, c) = (me.clone(), cat.clone());
            items.push(Item::action(t!("Kategoriyi düzenle"), icon(L::Pencil), move |window, cx| {
                let _ = m.update(cx, |v, cx| v.open_category_dialog(Some(c.clone()), window, cx));
            }));
        }
        {
            let (m, c) = (me.clone(), cat.clone());
            items.push(Item::action(t!("Kaydetme klasörünü seç…"), icon(L::FolderOpen), move |_, cx| {
                let _ = m.update(cx, |v, cx| v.pick_category_folder(c.clone(), cx));
            }));
        }
        if let Some(ref f) = cat.folder {
            let folder = f.clone();
            items.push(Item::action(t!("Kaydetme klasörünü aç"), icon(L::ExternalLink), move |_, _| {
                let _ = rf_win::shell::open(&folder);
            }));
        }
        items.push(Item::Separator);
        {
            let (m, id) = (me, cat.id.clone());
            items.push(Item::action(t!("Kategoriyi sil"), icon(L::Trash), move |_, cx| {
                let _ = m.update(cx, |v, cx| {
                    if v.active_category.as_deref() == Some(id.as_str()) {
                        v.active_category = None;
                    }
                    let id_bg = id.clone();
                    cx.background_executor().spawn(async move { crate::hd_categories::remove(&id_bg) }).detach();
                    cx.notify();
                });
            }));
        }
        crate::fluent_menu::show(Menu { quick: Vec::new(), items }, pos, window, cx);
    }

    fn pick_category_folder(&mut self, cat: crate::hd_categories::Category, cx: &mut Context<Self>) {
        let (tx, rx) = futures::channel::oneshot::channel::<Option<PathBuf>>();
        rf_win::sta::run(move |owner| {
            let _ = tx.send(rf_win::dialogs::pick(owner, t!("Kaydetme klasörünü seç…"), rf_win::dialogs::Pick::Folder));
        });
        cx.spawn(async move |_, cx| {
            if let Ok(Some(folder)) = rx.await {
                cx.background_executor()
                    .spawn(async move {
                        crate::hd_categories::update(
                            &cat.id,
                            cat.name,
                            cat.color,
                            Some(folder),
                            cat.extensions,
                            cat.urls,
                            cat.keywords,
                            cat.subfolder_mode,
                            cat.auto_save,
                            cat.auto_extract,
                        );
                    })
                    .await;
            }
        })
        .detach();
    }

    fn open_category_dialog(&mut self, editing: Option<crate::hd_categories::Category>, window: &mut Window, cx: &mut Context<Self>) {
        use crate::prompt::{Body, Button, Kind};
        use std::cell::RefCell;
        use std::rc::Rc;

        let title = if editing.is_some() { t!("Kategoriyi düzenle") } else { t!("Yeni kategori") };
        let edit_id = editing.as_ref().map(|c| c.id.clone());
        let form: Rc<RefCell<Option<WeakEntity<CategoryForm>>>> = Rc::default();
        let made = form.clone();
        let body: crate::prompt::MakeBody = Box::new(move |submit, window, cx| {
            let view = cx.new(|cx| CategoryForm::new(editing, submit, window, cx));
            *made.borrow_mut() = Some(view.downgrade());
            let (keys, enter) = (view.clone(), view.clone());
            Body {
                view: view.into(),
                has_keys: Rc::new(move |window: &Window, cx: &App| keys.read(cx).has_keys(window, cx)),
                enter: Rc::new(move |first: bool, window: &mut Window, cx: &mut App| enter.update(cx, |f, cx| f.enter(first, window, cx))),
            }
        });
        let apply = Button::new(t!("Uygula"), Kind::Primary, move |_, _, cx| {
            let Some(view) = form.borrow().as_ref().and_then(WeakEntity::upgrade) else { return Ok(()) };
            let Some((name, color, folder, extensions, urls, keywords, subfolder_mode, auto_save, auto_extract)) = view.update(cx, |f, cx| f.values(cx)) else {
                return Err(String::new());
            };
            let id = edit_id.clone();
            cx.background_executor()
                .spawn(async move {
                    match id {
                        Some(id) => crate::hd_categories::update(&id, name, color, folder, extensions, urls, keywords, subfolder_mode, auto_save, auto_extract),
                        None => {
                            crate::hd_categories::add(name, color, folder, extensions, urls, keywords, subfolder_mode, auto_save, auto_extract);
                        }
                    }
                })
                .detach();
            Ok(())
        });
        crate::prompt::show_form(title, None, body, vec![apply, Button::cancel()], window, cx);
    }

    fn render_category_bar(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let me = cx.entity().downgrade();
        let hover = p.hover;
        let all_on = self.active_category.is_none();
        let m_all = me.clone();
        let mut bar = h_flex()
            .px_5()
            .py_1p5()
            .gap_1p5()
            .items_center()
            .flex_wrap()
            .child(
                div()
                    .id("dl-cat-all")
                    .h(px(24.))
                    .px_2p5()
                    .flex()
                    .items_center()
                    .rounded_full()
                    .border_1()
                    .border_color(if all_on { p.accent.opacity(0.65) } else { p.divider })
                    .bg(if all_on { p.accent.opacity(0.14) } else { gpui::transparent_black() })
                    .text_xs()
                    .text_color(if all_on { p.accent } else { p.text_secondary })
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover))
                    .child(t!("Tümü"))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, _, cx| {
                        let _ = m_all.update(cx, |v, cx| {
                            v.active_category = None;
                            cx.notify();
                        });
                    }),
            );
        for cat in &self.cat_store.categories {
            let active = self.active_category.as_deref() == Some(cat.id.as_str());
            let c_hsla = crate::hd_categories::color_hsla(cat.color);
            let (m_click, m_ctx) = (me.clone(), me.clone());
            let (cat_click, cat_ctx) = (cat.clone(), cat.clone());
            let key = hash_of(&cat.id);
            bar = bar.child(
                h_flex()
                    .id(("dl-cat", key))
                    .h(px(24.))
                    .px_2p5()
                    .gap_1p5()
                    .items_center()
                    .rounded_full()
                    .border_1()
                    .border_color(if active { c_hsla.opacity(0.8) } else { c_hsla.opacity(0.32) })
                    .bg(if active { c_hsla.opacity(0.22) } else { c_hsla.opacity(0.07) })
                    .text_xs()
                    .text_color(if active { c_hsla } else { p.text_secondary })
                    .cursor_pointer()
                    .hover(move |s| s.bg(c_hsla.opacity(0.18)))
                    .tooltip(|_, cx| rf_ui::tooltip::label(t!("Çift tıkla: bu kategoriye kaydet veya yeni bağlantı indir"), cx))
                    .child(div().size(px(8.)).rounded_full().bg(c_hsla).flex_shrink_0())
                    .child(cat.name.clone())
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |ev: &ClickEvent, window, cx| {
                        if ev.click_count() >= 2 {
                            let _ = m_click.update(cx, |v, cx| v.double_click_category(cat_click.clone(), window, cx));
                        } else {
                            let id = cat_click.id.clone();
                            let _ = m_click.update(cx, |v, cx| {
                                v.active_category = if v.active_category.as_deref() == Some(id.as_str()) { None } else { Some(id) };
                                cx.notify();
                            });
                        }
                    })
                    .on_mouse_down(MouseButton::Right, move |ev: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        let _ = m_ctx.update(cx, |v, cx| v.show_category_menu(cat_ctx.clone(), ev.position, window, cx));
                    }),
            );
        }
        let m_add = me;
        bar = bar.child(
            div()
                .id("dl-cat-add")
                .size(px(24.))
                .flex()
                .items_center()
                .justify_center()
                .rounded_full()
                .border_1()
                .border_color(p.divider)
                .cursor_pointer()
                .hover(move |s| s.bg(hover))
                .tooltip(|_, cx| rf_ui::tooltip::label(t!("Yeni kategori"), cx))
                .child(Icon::new(L::Plus).size(px(13.)).text_color(p.text_secondary))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, window, cx| {
                    let _ = m_add.update(cx, |v, cx| v.open_category_dialog(None, window, cx));
                }),
        );
        bar.into_any_element()
    }

    /// Runs a global RPC command such as `aria2.pauseAll` or `aria2.unpauseAll`.
    fn global_command(&mut self, method: &'static str, cx: &mut Context<Self>) {
        let Some(rpc) = self.rpc.clone() else { return };
        if let Some(ref mut rows) = self.live {
            match method {
                "aria2.pauseAll" => {
                    for d in rows.iter_mut() {
                        if !d.seeding && d.status == "active" {
                            d.status = "paused".into();
                            d.speed = 0;
                        }
                    }
                    cx.notify();
                }
                "aria2.unpauseAll" => {
                    for d in rows.iter_mut() {
                        if !d.seeding && !d.awaiting_dir && d.status == "paused" {
                            d.status = "active".into();
                        }
                    }
                    cx.notify();
                }
                _ => {}
            }
        }
        cx.background_executor()
            .spawn(async move {
                let _ = rpc.call(method, vec![]);
            })
            .detach();
    }

    /// The last minute's total speed: thin columns over one hairline painted in a single canvas quad pass,
    /// the newest at the right and the brightest.
    fn render_skyline(&self, p: &Palette) -> impl IntoElement {
        let base = div().relative().h(px(36.)).w_full().child(div().absolute().bottom_0().left_0().right_0().h(px(1.)).bg(p.divider));
        if self.speeds.is_empty() {
            return base;
        }
        let max = (self.speeds.iter().copied().max().unwrap_or(0) as f32 * 1.35).max(1_048_576.0);
        let pad = HISTORY.saturating_sub(self.speeds.len());
        let n = self.speeds.len();
        let accent = p.accent;
        let bars: Vec<(usize, f32, f32)> = self
            .speeds
            .iter()
            .enumerate()
            .filter_map(|(i, &s)| {
                if s == 0 {
                    return None;
                }
                let f = (s as f32 / max).clamp(0.03, 1.0);
                let alpha = if i + 1 == n { 0.95 } else { 0.22 + 0.38 * (i as f32 / n as f32) };
                Some((pad + i, f, alpha))
            })
            .collect();
        base.child(
            canvas(
                |_, _, _| {},
                move |bounds, _, window, _| {
                    let total_w = f32::from(bounds.size.width);
                    let total_h = f32::from(bounds.size.height);
                    let gap = 2.0_f32;
                    let slots = HISTORY as f32;
                    let bar_w = ((total_w - gap * (slots - 1.0)) / slots).max(1.0);
                    let radii = Corners { top_left: px(1.5), top_right: px(1.5), bottom_left: px(0.), bottom_right: px(0.) };
                    for &(slot, frac, alpha) in &bars {
                        let bh = (total_h * frac).max(1.0);
                        let x = f32::from(bounds.origin.x) + slot as f32 * (bar_w + gap);
                        let y = f32::from(bounds.origin.y) + total_h - bh;
                        let rect = Bounds::new(point(px(x), px(y)), size(px(bar_w), px(bh)));
                        window.paint_quad(gpui::fill(rect, accent.opacity(alpha)).corner_radii(radii));
                    }
                },
            )
            .size_full(),
        )
    }
}

struct CategoryForm {
    name: Entity<rf_ui::input::InputState>,
    folder: Entity<rf_ui::input::InputState>,
    extensions: Entity<rf_ui::input::InputState>,
    urls: Entity<rf_ui::input::InputState>,
    keywords: Entity<rf_ui::input::InputState>,
    subfolder_mode: String,
    auto_save: bool,
    auto_extract: Option<bool>,
    color_ix: usize,
    name_error: Option<SharedString>,
    _subs: Vec<Subscription>,
}

impl CategoryForm {
    fn new(
        editing: Option<crate::hd_categories::Category>,
        submit: std::rc::Rc<dyn Fn(&mut Window, &mut App)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        use rf_ui::input::{InputEvent, InputState};

        let init_name = editing.as_ref().map(|c| c.name.clone()).unwrap_or_default();
        let init_folder = editing.as_ref().and_then(|c| c.folder.as_ref()).map(|f| f.display().to_string()).unwrap_or_default();
        let init_exts = editing.as_ref().map(|c| c.extensions.join(", ")).unwrap_or_default();
        let init_urls = editing.as_ref().map(|c| c.urls.join(", ")).unwrap_or_default();
        let init_keywords = editing.as_ref().map(|c| c.keywords.join(", ")).unwrap_or_default();
        let subfolder_mode = match editing.as_ref().map(|c| c.subfolder_mode.as_str()) {
            Some("always") => "always".to_string(),
            Some("flat") => "flat".to_string(),
            _ => "auto".to_string(),
        };
        let auto_save = editing.as_ref().is_some_and(|c| c.auto_save);
        let auto_extract = editing.as_ref().and_then(|c| c.auto_extract);
        let color_ix = editing
            .as_ref()
            .and_then(|c| crate::hd_categories::COLORS.iter().position(|&col| col == c.color))
            .unwrap_or(0);
        let name = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder(t!("Kategori adı"));
            s.set_value(init_name, window, cx);
            s
        });
        let folder = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder(t!("Klasör seçilmedi (varsayılan)"));
            s.set_value(init_folder, window, cx);
            s
        });
        let extensions = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder(t!("ör. mkv, mp4, avi"));
            s.set_value(init_exts, window, cx);
            s
        });
        let urls = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder(t!("ör. example.com, github.com"));
            s.set_value(init_urls, window, cx);
            s
        });
        let keywords = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder(t!("ör. 1080p, Repack, OST"));
            s.set_value(init_keywords, window, cx);
            s
        });
        let s1 = submit.clone();
        let s2 = submit.clone();
        let s3 = submit.clone();
        let s4 = submit.clone();
        let sub_name = cx.subscribe_in(&name, window, move |this: &mut Self, _, ev: &InputEvent, window, cx| match ev {
            InputEvent::PressEnter { .. } => s1(window, cx),
            InputEvent::Change if this.name_error.take().is_some() => cx.notify(),
            _ => {}
        });
        let sub_folder = cx.subscribe_in(&folder, window, move |_: &mut Self, _, ev: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = ev {
                s2(window, cx);
            }
        });
        let sub_exts = cx.subscribe_in(&extensions, window, move |_: &mut Self, _, ev: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = ev {
                s3(window, cx);
            }
        });
        let sub_urls = cx.subscribe_in(&urls, window, move |_: &mut Self, _, ev: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = ev {
                s4(window, cx);
            }
        });
        let sub_keywords = cx.subscribe_in(&keywords, window, move |_: &mut Self, _, ev: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = ev {
                submit(window, cx);
            }
        });
        Self { name, folder, extensions, urls, keywords, subfolder_mode, auto_save, auto_extract, color_ix, name_error: None, _subs: vec![sub_name, sub_folder, sub_exts, sub_urls, sub_keywords] }
    }

    fn has_keys(&self, window: &Window, cx: &App) -> bool {
        self.name.read(cx).focus_handle(cx).is_focused(window)
            || self.folder.read(cx).focus_handle(cx).is_focused(window)
            || self.extensions.read(cx).focus_handle(cx).is_focused(window)
            || self.urls.read(cx).focus_handle(cx).is_focused(window)
            || self.keywords.read(cx).focus_handle(cx).is_focused(window)
    }

    fn enter(&mut self, first: bool, window: &mut Window, cx: &mut Context<Self>) {
        if first {
            self.name.update(cx, |s, cx| s.focus(window, cx));
        } else {
            self.keywords.update(cx, |s, cx| s.focus(window, cx));
        }
    }

    fn values(&mut self, cx: &mut Context<Self>) -> Option<(String, u32, Option<PathBuf>, Vec<String>, Vec<String>, Vec<String>, String, bool, Option<bool>)> {
        let name = self.name.read(cx).value().trim().to_string();
        if name.is_empty() {
            self.name_error = Some(t!("Bir ad girin").into());
            cx.notify();
            return None;
        }
        let color = *crate::hd_categories::COLORS.get(self.color_ix).unwrap_or(&crate::hd_categories::COLORS[0]);
        let folder_str = self.folder.read(cx).value().trim().to_string();
        let folder = (!folder_str.is_empty()).then(|| PathBuf::from(folder_str));
        let extensions = crate::hd_categories::parse_extensions(self.extensions.read(cx).value().as_ref());
        let urls = crate::hd_categories::parse_urls(self.urls.read(cx).value().as_ref());
        let keywords = crate::hd_categories::parse_keywords(self.keywords.read(cx).value().as_ref());
        let subfolder_mode = self.subfolder_mode.clone();
        Some((name, color, folder, extensions, urls, keywords, subfolder_mode, self.auto_save, self.auto_extract))
    }
}

impl Render for CategoryForm {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);
        let color_names = [t!("Mavi"), t!("Mor"), t!("Kırmızı"), t!("Yeşil"), t!("Turuncu"), t!("Sarı"), t!("Camgöbeği"), t!("Gri")];
        let mut color_row = h_flex().gap_1p5().flex_wrap();
        for (i, &col) in crate::hd_categories::COLORS.iter().enumerate() {
            let on = self.color_ix == i;
            let c_hsla = crate::hd_categories::color_hsla(col);
            let label = *color_names.get(i).unwrap_or(&t!("Gri"));
            color_row = color_row.child(
                h_flex()
                    .id(("cat-dlg-col", i))
                    .h(px(26.))
                    .px_2p5()
                    .gap_1p5()
                    .items_center()
                    .rounded_full()
                    .border_1()
                    .border_color(if on { c_hsla.opacity(0.8) } else { p.border })
                    .bg(if on { c_hsla.opacity(0.22) } else { p.content_bg })
                    .text_xs()
                    .text_color(if on { c_hsla } else { p.text_secondary })
                    .when(on, |d| d.font_weight(FontWeight::MEDIUM))
                    .cursor_pointer()
                    .hover(move |s| s.bg(c_hsla.opacity(0.18)))
                    .child(div().size(px(8.)).rounded_full().bg(c_hsla).flex_shrink_0())
                    .child(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.color_ix = i;
                        cx.notify();
                    })),
            );
        }
        let has_folder = !self.folder.read(cx).value().trim().is_empty();
        let hover = p.dialog_button_hover();
        let pressed = p.dialog_button_pressed();
        v_flex()
            .gap_3()
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_xs().text_color(p.text_secondary).child(t!("Kategori adı")))
                    .child(crate::prompt::text_box(&self.name, false, None, if self.name_error.is_some() { p.danger } else { p.accent }, &p))
                    .children(self.name_error.clone().map(|e| div().text_xs().text_color(p.danger).child(e))),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_xs().text_color(p.text_secondary).child(t!("Renk")))
                    .child(color_row),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_xs().text_color(p.text_secondary).child(t!("Kaydetme klasörü")))
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(div().flex_1().min_w_0().child(crate::prompt::text_box(&self.folder, false, None, p.border, &p)))
                            .when(has_folder, |d| {
                                d.child(
                                    div()
                                        .id("cat-dlg-clear-dir")
                                        .size(px(34.))
                                        .flex_shrink_0()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .rounded(theme::RADIUS_SM)
                                        .border_1()
                                        .border_color(p.border)
                                        .bg(p.hover)
                                        .cursor_pointer()
                                        .hover(move |s| s.bg(hover))
                                        .active(move |s| s.bg(pressed))
                                        .tooltip(|_, cx| rf_ui::tooltip::label(t!("Temizle"), cx))
                                        .child(Icon::new(L::X).size(px(14.)).text_color(p.text_secondary))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.folder.update(cx, |s, cx| s.set_value(String::new(), window, cx));
                                            cx.notify();
                                        })),
                                )
                            })
                            .child(
                                h_flex()
                                    .id("cat-dlg-browse")
                                    .h(px(34.))
                                    .px_2p5()
                                    .gap_1p5()
                                    .flex_shrink_0()
                                    .items_center()
                                    .rounded(theme::RADIUS_SM)
                                    .border_1()
                                    .border_color(p.border)
                                    .bg(p.hover)
                                    .text_sm()
                                    .text_color(p.text)
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(hover))
                                    .active(move |s| s.bg(pressed))
                                    .child(Icon::new(L::FolderOpen).size(px(14.)).text_color(p.text_secondary))
                                    .child(t!("Gözat"))
                                    .on_click(cx.listener(|_, _, window, cx| {
                                        let weak = cx.entity().downgrade();
                                        let (tx, rx) = futures::channel::oneshot::channel::<Option<PathBuf>>();
                                        rf_win::sta::run(move |owner| {
                                            let _ = tx.send(rf_win::dialogs::pick(owner, t!("Kaydetme klasörünü seç…"), rf_win::dialogs::Pick::Folder));
                                        });
                                        window
                                            .spawn(cx, async move |cx| {
                                                if let Ok(Some(picked)) = rx.await {
                                                    let _ = cx.update(|window, cx| {
                                                        let _ = weak.update(cx, |f, cx| {
                                                            f.folder.update(cx, |s, cx| s.set_value(picked.display().to_string(), window, cx));
                                                            cx.notify();
                                                        });
                                                    });
                                                }
                                            })
                                            .detach();
                                    })),
                            ),
                    ),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_xs().text_color(p.text_secondary).child(t!("Dosya uzantıları (isteğe bağlı)")))
                    .child(crate::prompt::text_box(&self.extensions, false, None, p.border, &p)),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_xs().text_color(p.text_secondary).child(t!("URL / siteler (isteğe bağlı)")))
                    .child(crate::prompt::text_box(&self.urls, false, None, p.border, &p)),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_xs().text_color(p.text_secondary).child(t!("Anahtar kelimeler (isteğe bağlı)")))
                    .child(crate::prompt::text_box(&self.keywords, false, None, p.border, &p)),
            )
            .child({
                let hover_pill = p.hover;
                let mut row = h_flex().gap_1p5().flex_wrap();
                for (ix, (val, label)) in [
                    ("auto", t!("Otomatik")),
                    ("always", t!("Her zaman")),
                    ("flat", t!("Düz kaydet")),
                ]
                .into_iter()
                .enumerate()
                {
                    let on = self.subfolder_mode == val;
                    let set_val = val.to_string();
                    row = row.child(
                        div()
                            .id(("cat-sub-mode", ix))
                            .h(px(26.))
                            .px_2p5()
                            .flex()
                            .items_center()
                            .rounded(theme::RADIUS_SM)
                            .border_1()
                            .border_color(if on { p.accent.opacity(0.75) } else { p.border })
                            .bg(if on { p.accent.opacity(0.16) } else { p.content_bg })
                            .text_xs()
                            .font_weight(if on { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                            .text_color(if on { p.accent } else { p.text_secondary })
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover_pill))
                            .child(label)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.subfolder_mode = set_val.clone();
                                cx.notify();
                            })),
                    );
                }
                v_flex()
                    .gap_1()
                    .child(div().text_xs().text_color(p.text_secondary).child(t!("Çok dosyalı torrent alt klasörü")))
                    .child(row)
            })
            .child({
                let auto_save = self.auto_save;
                let hover_pill = p.hover;
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .id("cat-auto-save")
                            .h(px(26.))
                            .px_2p5()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .rounded(theme::RADIUS_SM)
                            .border_1()
                            .border_color(if auto_save { p.accent.opacity(0.75) } else { p.border })
                            .bg(if auto_save { p.accent.opacity(0.16) } else { p.content_bg })
                            .text_xs()
                            .text_color(if auto_save { p.accent } else { p.text_secondary })
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover_pill))
                            .child(Icon::new(if auto_save { L::Check } else { L::Square }).size(px(12.)))
                            .child(t!("Sormadan otomatik kaydet"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.auto_save = !this.auto_save;
                                cx.notify();
                            })),
                    )
            })
            .child({
                let hover_pill = p.hover;
                let mut row = h_flex().gap_1p5().flex_wrap();
                for (ix, (val, label)) in [
                    (None, t!("Devral")),
                    (Some(true), t!("Her zaman")),
                    (Some(false), t!("Asla")),
                ]
                .into_iter()
                .enumerate()
                {
                    let on = self.auto_extract == val;
                    row = row.child(
                        div()
                            .id(("cat-auto-extract", ix))
                            .h(px(26.))
                            .px_2p5()
                            .flex()
                            .items_center()
                            .rounded(theme::RADIUS_SM)
                            .border_1()
                            .border_color(if on { p.accent.opacity(0.75) } else { p.border })
                            .bg(if on { p.accent.opacity(0.16) } else { p.content_bg })
                            .text_xs()
                            .font_weight(if on { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                            .text_color(if on { p.accent } else { p.text_secondary })
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover_pill))
                            .child(label)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.auto_extract = val;
                                cx.notify();
                            })),
                    );
                }
                v_flex()
                    .gap_1()
                    .child(div().text_xs().text_color(p.text_secondary).child(t!("Arşivleri otomatik çıkar")))
                    .child(row)
            })
    }
}

/// A small square button with an icon and a tooltip.
fn icon_button(id: impl Into<ElementId>, icon: L, tip: &'static str, p: &Palette) -> Stateful<Div> {
    let hover = p.hover;
    div()
        .id(id.into())
        .size(px(28.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(theme::RADIUS_SM)
        .cursor_pointer()
        .hover(move |s| s.bg(hover))
        .tooltip(move |_, cx| rf_ui::tooltip::label(tip, cx))
        .child(Icon::new(icon).size(px(15.)).text_color(p.text_secondary))
}

/// The molten bar of an HTTP download: its pieces side by side, each as wide as its share of the file.
pub fn segment_bar(segs: &[(u64, u64, u64, bool)], total: u64, done: u64, p: &Palette) -> AnyElement {
    let track = p.divider;
    if segs.is_empty() || total == 0 {
        // (no size known: one bar of what came, or nothing yet)
        let f = if total > 0 { done as f32 / total as f32 } else { 0.0 };
        return div().h(px(6.)).w_full().rounded_full().bg(track).child(div().h_full().w(relative(f.clamp(0.0, 1.0))).rounded_full().bg(p.accent)).into_any_element();
    }
    let span_all: u64 = segs.iter().map(|s| s.1.saturating_sub(s.0)).sum::<u64>().max(1);
    let mut row = h_flex().h(px(6.)).w_full();
    let last = segs.len() - 1;
    for (i, &(start, end, written, active)) in segs.iter().enumerate() {
        let span = end.saturating_sub(start).max(1);
        let share = span as f32 / span_all as f32;
        let f = (written as f32 / span as f32).clamp(0.0, 1.0);
        let fill = h_flex()
            .h_full()
            .w(relative(f))
            .justify_end()
            .rounded_full()
            .bg(p.accent)
            .when(active && f < 1.0, |d| d.child(div().h_full().w(px(3.)).rounded_full().bg(accent_hot(p))));
        row = row.child(div().h_full().w(relative(share)).when(i < last, |d| d.pr(px(2.))).child(div().size_full().rounded_full().bg(track).child(fill)));
    }
    row.into_any_element()
}

/// A torrent's bar: its piece map, run-length encoded so consecutive equal cells share one div.
pub fn map_bar(map: &str, total: u64, done: u64, p: &Palette) -> AnyElement {
    if map.is_empty() {
        return segment_bar(&[], total, done, p);
    }
    let vals: Vec<u8> = map.bytes().take(MAP_CELLS).map(|b| b.saturating_sub(b'0').min(9)).collect();
    let n = vals.len().max(1);
    let mut row = h_flex().h(px(6.)).w_full().rounded_full().overflow_hidden().bg(p.divider);
    let mut i = 0;
    while i < vals.len() {
        let v = vals[i];
        let mut j = i + 1;
        while j < vals.len() && vals[j] == v {
            j += 1;
        }
        let share = (j - i) as f32 / n as f32;
        let f = f32::from(v) / 9.0;
        row = row.child(div().h_full().w(relative(share)).when(v > 0, |d| d.bg(p.accent.opacity(0.2 + 0.8 * f))));
        i = j;
    }
    row.into_any_element()
}

// ---------------------------------------------------------------------------------------------
// The molten bar on a download's Status Center card
// ---------------------------------------------------------------------------------------------

/// What a download's bar is drawn from: an HTTP download's pieces, or a torrent's piece map (with the bytes done and in all).
#[derive(Clone, Debug, PartialEq)]
pub enum Shape {
    Segments(Vec<(u64, u64, u64, bool)>, u64, u64),
    Map(String, u64, u64),
}

static SHAPES: std::sync::Mutex<Option<std::collections::HashMap<u64, Shape>>> = std::sync::Mutex::new(None);

/// The bar of the download behind the Status Center card `card` (`None`: the card is done with it). From the download's thread.
pub fn set_shape(card: u64, shape: Option<Shape>) {
    let mut g = SHAPES.lock().unwrap_or_else(|e| e.into_inner());
    let map = g.get_or_insert_with(Default::default);
    match shape {
        Some(s) => {
            map.insert(card, s);
        }
        None => {
            map.remove(&card);
        }
    }
}

/// A status object's bar (avoids allocating/parsing full torrent `files` arrays).
pub fn shape_of(v: &Value) -> Shape {
    let total = num(v, "totalLength");
    let done = num(v, "completedLength");
    if v.get("hdKind").and_then(Value::as_str) == Some("torrent") {
        Shape::Map(v.get("hdMap").and_then(Value::as_str).unwrap_or_default().to_string(), total, done)
    } else {
        let segments = v
            .get("hdSegments")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|s| Some((s.get(0)?.as_u64()?, s.get(1)?.as_u64()?, s.get(2)?.as_u64()?, s.get(3)?.as_bool()?))).collect())
            .unwrap_or_default();
        Shape::Segments(segments, total, done)
    }
}

/// The molten bar for a card, when the card is a download's.
pub fn card_bar(card: u64, p: &Palette) -> Option<AnyElement> {
    let shape = SHAPES.lock().ok()?.as_ref()?.get(&card).cloned()?;
    Some(match shape {
        Shape::Segments(s, total, done) => segment_bar(&s, total, done, p),
        Shape::Map(m, total, done) => map_bar(&m, total, done, p),
    })
}

/// "1 dk 20 sn" (from the Status Center's wording).
fn eta_text(secs: u64) -> String {
    crate::status_center::fmt_duration(secs as f32)
}

impl EventEmitter<()> for DownloadsView {}

impl Render for DownloadsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.search.is_none() {
            let e = cx.new(|cx| rf_ui::input::InputState::new(window, cx).placeholder(t!("İndirmelerde ve dosyalarda ara…")));
            cx.observe(&e, |this: &mut Self, state, cx| {
                let next = state.read(cx).value().to_string();
                if next != this.search_query {
                    this.search_query = next;
                    cx.notify();
                }
            })
            .detach();
            self.search = Some(e);
        }
        if self.tf_search.is_none() {
            let e = cx.new(|cx| rf_ui::input::InputState::new(window, cx).placeholder(t!("Ada göre filtrele…")));
            cx.observe(&e, |this: &mut Self, state, cx| {
                let next = state.read(cx).value().to_string();
                if next != this.tf_search_val {
                    this.tf_search_val = next;
                    cx.notify();
                }
            })
            .detach();
            self.tf_search = Some(e);
        }
        if self.tf_min_mb.is_none() {
            let e = cx.new(|cx| rf_ui::input::InputState::new(window, cx).placeholder("Min"));
            let sub = cx.subscribe_in(&e, window, |this: &mut Self, state, ev: &rf_ui::input::InputEvent, window, cx| {
                if let rf_ui::input::InputEvent::Change = ev {
                    let raw = state.read(cx).value().to_string();
                    let cleaned = crate::torrent_choice::digits_only(&raw);
                    if cleaned != raw {
                        state.update(cx, |s, cx| s.set_value(cleaned.clone(), window, cx));
                    }
                    if this.tf_min_mb_val != cleaned {
                        this.tf_min_mb_val = cleaned;
                        cx.notify();
                    }
                }
            });
            self._input_subs.push(sub);
            self.tf_min_mb = Some(e);
        }
        if self.tf_inputs_reset {
            self.tf_inputs_reset = false;
            if let Some(ref s) = self.tf_search {
                s.update(cx, |st, cx| st.set_value("", window, cx));
            }
            if let Some(ref s) = self.tf_min_mb {
                s.update(cx, |st, cx| st.set_value("", window, cx));
            }
        }
        if self.expanded_torrent.is_some() {
            let min_bytes = crate::torrent_choice::parse_min_size(&self.tf_min_mb_val, self.tf_size_unit);
            let fkey = (self.tf_search_val.trim().to_lowercase(), self.tf_ext.clone(), min_bytes);
            if fkey != self.tf_last_filter_key {
                self.tf_filter_closed.clear();
                self.tf_last_filter_key = fkey;
                self.tf_scroll.scroll_to_item(0, gpui::ScrollStrategy::Top);
            }
        }
        let p = Palette::for_window(window);
        let me = cx.entity().downgrade();
        let (seeding, live) = self.visible_live_and_seeding();
        let done_items = self.filtered_done_items();
        let vlist_done = self.view_tab == ViewTab::Downloaded && done_items.len() > 24;
        let mut list = v_flex().id("dl-list").flex_1().min_h_0().when(!vlist_done, |el| el.overflow_y_scroll()).px_3().pb_4();

        // --- compact section cycle filter button + search bar
        let tab_bar = {
            let hover = p.hover;
            let active = self.view_tab != ViewTab::All;
            let section_count = match self.view_tab {
                ViewTab::All => live.len() + seeding.len() + done_items.len(),
                ViewTab::Downloading => live.len(),
                ViewTab::Seeding => seeding.len(),
                ViewTab::Downloaded => done_items.len(),
            };
            let m = me.clone();
            let section_btn = div()
                .id("dl-section-filter")
                .h(px(28.))
                .px_2p5()
                .flex()
                .items_center()
                .gap_1p5()
                .flex_shrink_0()
                .rounded(theme::RADIUS_SM)
                .border_1()
                .border_color(if active { p.accent.opacity(0.6) } else { p.divider })
                .bg(if active { p.accent.opacity(0.12) } else { gpui::transparent_black() })
                .cursor_pointer()
                .text_xs()
                .text_color(if active { p.accent } else { p.text_secondary })
                .hover(move |s| s.bg(hover))
                .tooltip(|_, cx| rf_ui::tooltip::label(t!("Görünüm: Tümü → İndiriliyor → Seed ediliyor → İndirildi"), cx))
                .child(Icon::new(self.view_tab.icon()).size(px(13.)).text_color(if active { p.accent } else { p.text_secondary }))
                .child(format!("{} ({section_count})", self.view_tab.label()))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    let _ = m.update(cx, |v, cx| v.cycle_view_tab(cx));
                });
            let search_box = self.search.as_ref().map(|e| {
                h_flex()
                    .flex_1()
                    .min_w(px(180.))
                    .max_w(px(360.))
                    .h(px(30.))
                    .px_2()
                    .gap_1p5()
                    .items_center()
                    .rounded(theme::RADIUS_SM)
                    .bg(p.hover.opacity(0.6))
                    .border_1()
                    .border_color(p.border)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(Icon::new(L::Search).size(px(14.)).text_color(p.text_secondary))
                    .child(crate::text_menu::input(e).appearance(false).flex_1())
            });
            h_flex().px_5().pt_2().pb_1().gap_3().items_center().flex_wrap().child(section_btn).child(div().flex_1()).children(search_box)
        };

        let show_downloading = matches!(self.view_tab, ViewTab::All | ViewTab::Downloading);
        let show_seeding = self.view_tab == ViewTab::Seeding || (self.view_tab == ViewTab::All && !seeding.is_empty());
        let show_downloaded = matches!(self.view_tab, ViewTab::All | ViewTab::Downloaded);

        if show_downloading {
            let sel_live: Vec<String> = live.iter().filter(|d| self.selected.contains(&d.gid)).map(|d| d.gid.clone()).collect();
            let sel_count = sel_live.len();
            let sel_badge = (sel_count > 0).then(|| format!("{} · {} {}", live.len(), sel_count, t!("seçildi")));
            let sel_actions: Option<AnyElement> = (sel_count >= 2).then(|| {
                let selected_gids = sel_live;
                let pause_gids: Vec<String> = live.iter().filter(|d| self.selected.contains(&d.gid) && d.status == "active").map(|d| d.gid.clone()).collect();
                let resume_gids: Vec<String> = live.iter().filter(|d| self.selected.contains(&d.gid) && (d.status == "paused" || d.status == "error")).map(|d| d.gid.clone()).collect();
                let (m_res, m_pau, m_del) = (me.clone(), me.clone(), me.clone());
                h_flex()
                    .gap_1()
                    .items_center()
                    .when(!resume_gids.is_empty(), |el| {
                        el.child(
                            icon_button("dl-sel-resume", L::Play, t!("Sürdür"), &p)
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(move |_, _, cx| {
                                    let _ = m_res.update(cx, |v, cx| v.command_many("aria2.unpause", resume_gids.clone(), cx));
                                }),
                        )
                    })
                    .when(!pause_gids.is_empty(), |el| {
                        el.child(
                            icon_button("dl-sel-pause", L::Pause, t!("Duraklat"), &p)
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(move |_, _, cx| {
                                    let _ = m_pau.update(cx, |v, cx| v.command_many("aria2.pause", pause_gids.clone(), cx));
                                }),
                        )
                    })
                    .child(
                        icon_button("dl-sel-delete", L::Trash, t!("Sil"), &p)
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(move |_, window, cx| {
                                let _ = m_del.update(cx, |v, cx| v.prompt_delete_selected(selected_gids.clone(), window, cx));
                            }),
                    )
                    .into_any_element()
            });
            let total_size: u64 = live.iter().map(|d| d.total).sum();
            let count_label = if live.is_empty() {
                Some("0".to_string())
            } else {
                Some(format!("{}, {}", crate::i18n::items(live.len()), format::size(total_size)))
            };
            list = list.child(section_title(t!("İndiriliyor"), sel_badge.or(count_label), sel_actions.map(|el| (None, Some(el))), &p));
            if !live.is_empty() {
                list = list.child(sort_header(self.sort, &p, me.clone()));
            }
            if live.is_empty() {
                let line = if self.live.is_none() {
                    t!("hyperdownload şu an çalışmıyor: bir indirme başlayınca kendiliğinden açılır.")
                } else {
                    t!("Şu an inen bir şey yok. Bir bağlantıyı herhangi bir klasöre yapıştırın ya da buradan ekleyin.")
                };
                list = list.child(div().px_2().py_3().text_sm().text_color(p.text_secondary).child(line));
            }
            for d in &live {
                let expanded = d.torrent && self.expanded_torrent.as_deref() == Some(d.gid.as_str());
                let exp_trk = d.torrent && self.expanded_trackers.as_deref() == Some(d.gid.as_str());
                let selected = self.selected.contains(&d.gid);
                let cat = self.category_for_live(d).cloned();
                list = list.child(live_row(d, cat.as_ref(), expanded, exp_trk, selected, &p, me.clone()));
                if expanded {
                    let tf_state = TfFilterState {
                        search: self.tf_search.as_ref(),
                        search_val: &self.tf_search_val,
                        min_mb: self.tf_min_mb.as_ref(),
                        min_mb_val: &self.tf_min_mb_val,
                        size_unit: self.tf_size_unit,
                        ext: self.tf_ext.as_deref(),
                        sort: self.tf_sort,
                        open_folders: &self.tf_open_folders,
                        filter_closed: &self.tf_filter_closed,
                        tree_cache: &self.tf_tree_cache,
                        scroll: &self.tf_scroll,
                    };
                    list = list.child(torrent_files_panel(d, &tf_state, &p, me.clone()));
                }
                if exp_trk {
                    list = list.child(trackers_peers_panel(d, self.tracker_meta.as_ref(), self.tracker_peers.as_ref(), &p, me.clone()));
                }
            }
        }
        if show_seeding {
            let total_size: u64 = seeding.iter().map(|d| d.total).sum();
            let summary = (!seeding.is_empty()).then(|| format!("{}, {}", crate::i18n::items(seeding.len()), format::size(total_size)));
            let sel_seeding: Vec<String> = seeding.iter().filter(|d| self.selected.contains(&d.gid)).map(|d| d.gid.clone()).collect();
            let sel_actions: Option<AnyElement> = (sel_seeding.len() >= 2).then(|| {
                let resume_rows: Vec<Live> = seeding.iter().filter(|d| self.selected.contains(&d.gid) && d.seed_paused).map(|d| (*d).clone()).collect();
                let pause_rows: Vec<Live> = seeding.iter().filter(|d| self.selected.contains(&d.gid) && !d.seed_paused).map(|d| (*d).clone()).collect();
                let has_seed_paused = !resume_rows.is_empty();
                let has_seed_running = !pause_rows.is_empty();
                let selected_gids = sel_seeding;
                let m_pause = me.clone();
                let m_resume = me.clone();
                let m_del = me.clone();
                h_flex()
                    .gap_1()
                    .items_center()
                    .when(has_seed_paused, |el| {
                        el.child(
                            icon_button("dl-seed-resume", L::Play, t!("Sürdür"), &p)
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(move |_, _, cx| {
                                    let _ = m_resume.update(cx, |v, cx| {
                                        for r in resume_rows.clone() {
                                            v.toggle_seeding_pause(r, cx);
                                        }
                                    });
                                }),
                        )
                    })
                    .when(has_seed_running, |el| {
                        el.child(
                            icon_button("dl-seed-pause", L::Pause, t!("Duraklat"), &p)
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(move |_, _, cx| {
                                    let _ = m_pause.update(cx, |v, cx| {
                                        for r in pause_rows.clone() {
                                            v.toggle_seeding_pause(r, cx);
                                        }
                                    });
                                }),
                        )
                    })
                    .child(
                        icon_button("dl-seed-del", L::Trash, t!("Sil"), &p)
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(move |_, window, cx| {
                                let _ = m_del.update(cx, |v, cx| v.prompt_delete_selected(selected_gids.clone(), window, cx));
                            }),
                    )
                    .into_any_element()
            });
            list = list.child(section_title(t!("Seed ediliyor"), summary, sel_actions.map(|el| (None, Some(el))), &p));
            if !seeding.is_empty() {
                list = list.child(sort_header(self.sort, &p, me.clone()));
            }
            if seeding.is_empty() {
                list = list.child(div().px_2().py_3().text_sm().text_color(p.text_secondary).child(t!("Şu an seed edilen torrent yok.")));
            }
            for d in &seeding {
                let expanded = self.expanded_torrent.as_deref() == Some(d.gid.as_str());
                let exp_trk = self.expanded_trackers.as_deref() == Some(d.gid.as_str());
                let selected = self.selected.contains(&d.gid);
                let cat = self.category_for_live(d).cloned();
                list = list.child(seeding_row(d, cat.as_ref(), expanded, exp_trk, selected, &p, me.clone()));
                if expanded {
                    let tf_state = TfFilterState {
                        search: self.tf_search.as_ref(),
                        search_val: &self.tf_search_val,
                        min_mb: self.tf_min_mb.as_ref(),
                        min_mb_val: &self.tf_min_mb_val,
                        size_unit: self.tf_size_unit,
                        ext: self.tf_ext.as_deref(),
                        sort: self.tf_sort,
                        open_folders: &self.tf_open_folders,
                        filter_closed: &self.tf_filter_closed,
                        tree_cache: &self.tf_tree_cache,
                        scroll: &self.tf_scroll,
                    };
                    list = list.child(torrent_files_panel(d, &tf_state, &p, me.clone()));
                }
                if exp_trk {
                    list = list.child(trackers_peers_panel(d, self.tracker_meta.as_ref(), self.tracker_peers.as_ref(), &p, me.clone()));
                }
            }
        }
        if (show_downloading || show_seeding) && show_downloaded {
            list = list.child(div().h(px(1.)).mx_2().my_2().bg(p.divider));
        }
        if show_downloaded {
            let total_size: u64 = done_items.iter().map(|(_, e, _)| e.size).sum();
            let summary = (!done_items.is_empty()).then(|| format!("{}, {}", crate::i18n::items(done_items.len()), format::size(total_size)));
            let free = self.free.map(|f| format!("{} {}", format::size(f), t!("boş (İndirilenler)")));
            let clear = (!self.history.is_empty()).then(|| {
                div()
                    .id("dl-clear")
                    .px_2()
                    .py_1()
                    .rounded(theme::RADIUS_SM)
                    .text_xs()
                    .text_color(p.text_secondary)
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover).text_color(p.text))
                    .child(t!("Listeyi temizle"))
                    .on_click(|_, _, cx| {
                        cx.background_executor().spawn(async { hd_history::clear() }).detach();
                    })
                    .into_any_element()
            });
            let missing_paths: Vec<PathBuf> = self
                .history
                .iter()
                .enumerate()
                .filter(|(i, _)| self.there.get(*i).copied() == Some(false))
                .map(|(_, e)| e.path.clone())
                .collect();
            let clear_missing = (!missing_paths.is_empty()).then(|| {
                div()
                    .id("dl-clear-missing")
                    .px_2()
                    .py_1()
                    .rounded(theme::RADIUS_SM)
                    .text_xs()
                    .text_color(p.text_secondary)
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover).text_color(p.text))
                    .child(t!("Silinmişleri temizle"))
                    .on_click(move |_, _, cx| {
                        let paths = missing_paths.clone();
                        cx.background_executor().spawn(async move { hd_history::forget_many(&paths) }).detach();
                    })
                    .into_any_element()
            });
            let sel_done_list: Vec<PathBuf> = done_items.iter().filter(|(_, e, _)| self.selected_done.contains(&e.path)).map(|(_, e, _)| e.path.clone()).collect();
            let done_bulk = (sel_done_list.len() >= 2).then(|| {
                let m_del = me.clone();
                let mut bar = h_flex().gap_1().items_center();
                if !self.cat_store.categories.is_empty() {
                    let cats = self.cat_store.categories.clone();
                    let paths_cat = sel_done_list.clone();
                    bar = bar.child(
                        icon_button("dl-done-bulk-cat", L::Tag, t!("Kategori"), &p)
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(move |ev, window, cx| {
                                use crate::fluent_menu::{Item, Menu, MenuIcon};
                                let mut mitems: Vec<Item> = cats
                                    .iter()
                                    .map(|c| {
                                        let cid = c.id.clone();
                                        let ps = paths_cat.clone();
                                        Item::action(c.name.clone(), MenuIcon::Dot(crate::hd_categories::color_hsla(c.color)), move |_, cx| {
                                            let cid = cid.clone();
                                            let ps = ps.clone();
                                            cx.background_executor()
                                                .spawn(async move {
                                                    crate::hd_categories::assign_paths(&ps, Some(&cid));
                                                    hd_history::set_category_many(&ps, Some(cid));
                                                })
                                                .detach();
                                        })
                                    })
                                    .collect();
                                let ps_none = paths_cat.clone();
                                mitems.push(Item::Separator);
                                mitems.push(Item::action(t!("Yok"), MenuIcon::Lucide(L::X), move |_, cx| {
                                    let ps = ps_none.clone();
                                    cx.background_executor()
                                        .spawn(async move {
                                            crate::hd_categories::assign_paths(&ps, None);
                                            hd_history::set_category_many(&ps, None);
                                        })
                                        .detach();
                                }));
                                crate::fluent_menu::show(Menu { quick: Vec::new(), items: mitems }, ev.position(), window, cx);
                            }),
                    );
                }
                bar = bar.child(
                    icon_button("dl-done-bulk-del", L::Trash, t!("Sil"), &p)
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, window, cx| {
                            let _ = m_del.update(cx, |v, cx| v.trigger_delete_key_mode(false, window, cx));
                        }),
                );
                bar.into_any_element()
            });
            list = list.child(
                h_flex()
                    .px_2()
                    .pt_3()
                    .pb_1()
                    .gap_2()
                    .items_center()
                    .flex_wrap()
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(t!("İndirildi")))
                    .children(summary.map(|b| div().text_xs().text_color(p.text_tertiary).child(b)))
                    .child(div().flex_1())
                    .children(done_bulk)
                    .children(free.map(|n| div().text_xs().text_color(p.text_tertiary).child(n)))
                    .children(clear_missing)
                    .children(clear),
            );
            let done_type_chips = top_type_chips(
                self.history.iter().filter_map(|e| {
                    let cat_ok = match self.active_category.as_deref() {
                        Some(cid) => {
                            e.category.as_deref() == Some(cid)
                                || self.cat_store.for_path(&e.path).map(|c| c.id.as_str()) == Some(cid)
                        }
                        None => true,
                    };
                    if self.filter.matches(e.torrent) && cat_ok {
                        done_type_key(e)
                    } else {
                        None
                    }
                }),
                12,
            );
            let done_filter_bar = {
                let hover = p.hover;
                let date_active = self.done_date != DateFilter::All;
                let m_date = me.clone();
                let date_pill = h_flex()
                    .id("dl-done-date-filter")
                    .h(px(30.))
                    .px_2p5()
                    .gap_1p5()
                    .flex_shrink_0()
                    .items_center()
                    .rounded(theme::RADIUS_SM)
                    .border_1()
                    .border_color(if date_active { p.accent.opacity(0.65) } else { p.divider })
                    .bg(if date_active { p.accent.opacity(0.14) } else { gpui::transparent_black() })
                    .text_xs()
                    .text_color(if date_active { p.accent } else { p.text_secondary })
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover))
                    .child(Icon::new(L::Calendar).size(px(12.)).text_color(if date_active { p.accent } else { p.text_secondary }))
                    .child(self.done_date.label())
                    .on_click(move |_, _, cx| {
                        let _ = m_date.update(cx, |v, cx| v.cycle_done_date(cx));
                    });
                let mut bar = h_flex()
                    .px_2()
                    .py_1()
                    .gap_2()
                    .items_center()
                    .flex_wrap()
                    .child(date_pill);
                if !done_type_chips.is_empty() {
                    let m_all = me.clone();
                    let all_on = self.done_ext.is_none();
                    bar = bar.child(type_chip_btn(("dl-done-ext-all", 0usize), t!("Tümü").to_string(), all_on, &p, move |cx| {
                        let _ = m_all.update(cx, |v, cx| {
                            v.done_ext = None;
                            cx.notify();
                        });
                    }));
                    for (ix, (key, count)) in done_type_chips.iter().enumerate() {
                        let on = self.done_ext.as_deref() == Some(key.as_str());
                        let k_click = key.clone();
                        let m_k = me.clone();
                        let label = format!("{} ({count})", type_chip_label(key));
                        bar = bar.child(type_chip_btn(("dl-done-ext", ix), label, on, &p, move |cx| {
                            let _ = m_k.update(cx, |v, cx| {
                                v.done_ext = if v.done_ext.as_deref() == Some(k_click.as_str()) { None } else { Some(k_click.clone()) };
                                cx.notify();
                            });
                        }));
                    }
                }
                bar
            };
            if !self.history.is_empty() {
                list = list.child(done_filter_bar);
            }
            if !done_items.is_empty() {
                list = list.child(done_sort_header(self.done_sort, &p, me.clone()));
            }
            if done_items.is_empty() {
                let msg = if self.history.is_empty() {
                    t!("Biten indirmeler burada, kapladıkları yerle birlikte listelenir.")
                } else {
                    t!("Eşleşen dosya yok.")
                };
                list = list.child(div().px_2().py_3().text_sm().text_color(p.text_secondary).child(msg));
            } else if vlist_done {
                let rows_data: std::rc::Rc<Vec<usize>> = std::rc::Rc::new(done_items.iter().map(|&(i, _, _)| i).collect());
                let count = rows_data.len();
                let me_ul = me.clone();
                let p_ul = p.clone();
                list = list.child(
                    gpui::uniform_list("dl-done-vlist", count, move |range: std::ops::Range<usize>, _window, cx| {
                        let mut out = Vec::with_capacity(range.len());
                        let _ = me_ul.update(cx, |v, _| {
                            for pos in range {
                                let Some(&i) = rows_data.get(pos) else { continue };
                                let Some(e) = v.history.get(i) else { continue };
                                let there = v.there.get(i).copied().unwrap_or(true);
                                let selected = v.selected_done.contains(&e.path);
                                let cat = e
                                    .category
                                    .as_deref()
                                    .and_then(|id| v.cat_store.find(id))
                                    .or_else(|| v.cat_store.for_path(&e.path));
                                out.push(done_row(i, e, there, selected, cat, &p_ul, me_ul.clone()));
                            }
                        });
                        out
                    })
                    .flex_1()
                    .min_h_0(),
                );
            } else {
                for &(i, e, there) in &done_items {
                    let selected = self.selected_done.contains(&e.path);
                    let cat = e
                        .category
                        .as_deref()
                        .and_then(|id| self.cat_store.find(id))
                        .or_else(|| self.cat_store.for_path(&e.path));
                    list = list.child(done_row(i, e, there, selected, cat, &p, me.clone()));
                }
            }
        }

        v_flex()
            .id("dl-root")
            .size_full()
            .text_color(p.text)
            .track_focus(&self.focus_handle)
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| this.clear_selection(cx)))
            .drag_over::<ExternalPaths>({
                let over = p.accent.opacity(0.12);
                move |s, _, _, _| s.bg(over)
            })
            .on_drop(|files: &ExternalPaths, window, cx| {
                cx.stop_propagation();
                crate::hyperdownload::dropped(files.paths().to_vec(), window, cx);
            })
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _: &MouseUpEvent, _, _| this.end_drag_select()))
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, _| {
                if (this.dragging_select || this.dragging_done) && ev.pressed_button != Some(MouseButton::Left) {
                    this.end_drag_select();
                }
            }))
            .on_action(cx.listener(|this, _: &crate::actions::DeleteItems, window, cx| {
                if this.any_input_focused(window, cx) {
                    return;
                }
                this.trigger_delete_key(window, cx);
            }))
            .on_action(cx.listener(|this, _: &crate::actions::DeletePermanently, window, cx| {
                if this.any_input_focused(window, cx) {
                    return;
                }
                this.trigger_delete_key_mode(true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &crate::actions::SelectAll, window, cx| {
                if this.any_input_focused(window, cx) {
                    return;
                }
                this.select_all_visible(cx);
            }))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                let key = ev.keystroke.key.as_str();
                if key == "f" && ev.keystroke.modifiers.control {
                    if let Some(ref s) = this.search {
                        cx.stop_propagation();
                        s.update(cx, |st, cx| st.focus(window, cx));
                    }
                    return;
                }
                if key == "escape" {
                    if this.clear_focused_nonempty_input(window, cx) {
                        cx.stop_propagation();
                        return;
                    }
                    if !this.selected.is_empty() || !this.selected_done.is_empty() {
                        cx.stop_propagation();
                        this.clear_selection(cx);
                    }
                    return;
                }
                if this.any_input_focused(window, cx) {
                    return;
                }
                if key == "delete" {
                    if !this.selected.is_empty() || !this.selected_done.is_empty() {
                        cx.stop_propagation();
                        this.trigger_delete_key_mode(ev.keystroke.modifiers.shift, window, cx);
                    }
                } else if key == "a" && ev.keystroke.modifiers.control {
                    cx.stop_propagation();
                    this.select_all_visible(cx);
                }
            }))
            .child(self.render_header_el(&p, cx))
            .when_some(self.power_countdown, |d, (act, secs)| {
                let m = me.clone();
                let msg = t!("Kuyruk tamamlandı — {s} sn sonra {action}")
                    .replace("{s}", &secs.to_string())
                    .replace("{action}", act.label());
                d.child(
                    h_flex()
                        .mx_5()
                        .mb_2()
                        .px_3()
                        .py_2()
                        .gap_3()
                        .items_center()
                        .rounded(theme::RADIUS_SM)
                        .border_1()
                        .border_color(p.accent.opacity(0.6))
                        .bg(p.accent.opacity(0.14))
                        .child(Icon::new(L::Power).size(px(15.)).text_color(p.accent))
                        .child(div().flex_1().text_xs().font_weight(FontWeight::MEDIUM).child(msg))
                        .child(
                            div()
                                .id("dl-power-cancel")
                                .px_2p5()
                                .py_1()
                                .rounded(theme::RADIUS_SM)
                                .border_1()
                                .border_color(p.border)
                                .bg(p.card_bg)
                                .text_xs()
                                .cursor_pointer()
                                .hover(|s| s.bg(p.hover))
                                .child(t!("İptal"))
                                .on_click(move |_, _, cx| {
                                    let _ = m.update(cx, |v, cx| {
                                        v.power_countdown = None;
                                        v.queue_watch = QueueWatch::default();
                                        v.queue_power = QueuePower::Off;
                                        cx.notify();
                                    });
                                }),
                        ),
                )
            })
            .when(self.queue_waiting_extract && self.power_countdown.is_none(), |d| {
                d.child(
                    h_flex()
                        .mx_5()
                        .mb_2()
                        .px_3()
                        .py_1p5()
                        .gap_2()
                        .items_center()
                        .rounded(theme::RADIUS_SM)
                        .bg(p.hover.opacity(0.65))
                        .child(Icon::new(L::FileArchive).size(px(14.)).text_color(p.accent))
                        .child(div().text_xs().text_color(p.text_secondary).child(t!("Arşiv çıkarılması bekleniyor…"))),
                )
            })
            .child(tab_bar)
            .child(self.render_category_bar(&p, cx))
            .child(div().h(px(1.)).bg(p.divider))
            .child(list)
    }
}

impl DownloadsView {
    fn render_header_el(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let total: u64 = self.live.as_ref().map_or(0, |l| l.iter().map(|d| d.speed).sum());
        let total_up: u64 = self.live.as_ref().map_or(0, |l| l.iter().map(|d| d.up_speed).sum());
        let limits = crate::hyperdownload::limits();
        let (dl_limit_kbps, ul_limit_kbps) = (limits.down, limits.up);
        let (turtle_on, turtle_dl_kbps, turtle_ul_kbps) = (limits.slow, limits.slow_down, limits.slow_up);
        let fmt_lim = format_limit_kbps;
        let turtle_tip: SharedString = {
            let state = if turtle_on { t!("açık") } else { t!("kapalı") };
            let dl_s = if turtle_dl_kbps > 0 { fmt_lim(turtle_dl_kbps) } else { t!("Sınırsız").to_string() };
            let ul_s = if turtle_ul_kbps > 0 { fmt_lim(turtle_ul_kbps) } else { t!("Sınırsız").to_string() };
            format!("{} ({state}) · ↓ {dl_s} / ↑ {ul_s} · {}", t!("Kaplumbağa modu"), t!("Sınırları düzenlemek için sağ tıkla")).into()
        };
        let turtle_color = if turtle_on { gpui::rgb(0xFF9F0A).into() } else { p.text_secondary };
        let turtle_hover = p.hover;
        let turtle_btn = div()
            .id("dl-turtle")
            .h(px(28.))
            .min_w(px(28.))
            .when(turtle_on, |d| d.px_2().gap_1().border_1().border_color(gpui::rgba(0xFF9F0A99)).bg(gpui::rgba(0xFF9F0A22)))
            .flex()
            .items_center()
            .justify_center()
            .rounded(theme::RADIUS_SM)
            .cursor_pointer()
            .text_xs()
            .text_color(turtle_color)
            .hover(move |s| s.bg(turtle_hover))
            .tooltip(move |_, cx| rf_ui::tooltip::text(&turtle_tip, cx))
            .child(Icon::new(L::Gauge).size(px(15.)).text_color(turtle_color))
            .when(turtle_on, |d| d.child(format!("{} / {}", if turtle_dl_kbps > 0 { fmt_lim(turtle_dl_kbps) } else { "∞".into() }, if turtle_ul_kbps > 0 { fmt_lim(turtle_ul_kbps) } else { "∞".into() })))
            .on_click(move |_, _, cx| crate::hyperdownload::change_options(json!({ "hd-slow-mode": !turtle_on }), cx))
            .on_mouse_down(gpui::MouseButton::Right, move |_, window, cx| {
                cx.stop_propagation();
                let initial = format!("{turtle_dl_kbps}/{turtle_ul_kbps}");
                crate::prompt::show(
                    t!("Kaplumbağa modu hız sınırları"),
                    Some(t!("İndirme/yükleme hızını KB/sn olarak girin (ör. 512/128, 0 = sınırsız):").to_string()),
                    Some((initial, "512/128".to_string())),
                    vec![
                        crate::prompt::Button::new(t!("Uygula"), crate::prompt::Kind::Primary, move |text, _, cx| {
                            let raw = text.unwrap_or_default();
                            let trimmed = raw.trim();
                            let (dl, ul) = match trimmed.split_once('/') {
                                Some((a, b)) => (
                                    a.trim().parse::<u64>().map_err(|_| t!("ör. 512/128 biçiminde girin").to_string())?,
                                    b.trim().parse::<u64>().map_err(|_| t!("ör. 512/128 biçiminde girin").to_string())?,
                                ),
                                None => return Err(t!("ör. 512/128 biçiminde girin").to_string()),
                            };
                            let change = json!({ "hd-alt-download-limit": crate::hyperdownload::rate_text(dl), "hd-alt-upload-limit": crate::hyperdownload::rate_text(ul) });
                            crate::hyperdownload::change_options(change, cx);
                            Ok(())
                        }),
                        crate::prompt::Button::cancel(),
                    ],
                    window,
                    cx,
                );
            });
        let dl_tip: SharedString = if dl_limit_kbps > 0 {
            t!("Özel indirme hız sınırı: {limit}").replace("{limit}", &fmt_lim(dl_limit_kbps)).into()
        } else {
            t!("Özel hız sınırı ayarla (KB/sn, 0 = sınırsız)").into()
        };
        let hover = p.hover;
        let speed_custom = div()
            .id("dl-limit-custom")
            .h(px(28.))
            .min_w(px(28.))
            .when(dl_limit_kbps > 0, |d| d.px_2().gap_1().border_1().border_color(p.accent.opacity(0.6)).bg(p.accent.opacity(0.12)))
            .flex()
            .items_center()
            .justify_center()
            .rounded(theme::RADIUS_SM)
            .cursor_pointer()
            .text_xs()
            .text_color(if dl_limit_kbps > 0 { p.accent } else { p.text_secondary })
            .hover(move |s| s.bg(hover))
            .tooltip(move |_, cx| rf_ui::tooltip::text(&dl_tip, cx))
            .child(Icon::new(L::ArrowDown).size(px(15.)).text_color(if dl_limit_kbps > 0 { p.accent } else { p.text_secondary }))
            .when(dl_limit_kbps > 0, |d| d.child(fmt_lim(dl_limit_kbps)))
            .on_click(|_, window, cx| {
                let cur = crate::hyperdownload::limits().down;
                let initial = if cur == 0 { String::new() } else { cur.to_string() };
                crate::prompt::show(
                    t!("İndirme hız sınırı"),
                    Some(t!("Azami indirme hızı, KB/sn (0 veya boş = sınırsız):").to_string()),
                    Some((initial, t!("ör. 2 MB/sn için 2048").to_string())),
                    vec![
                        crate::prompt::Button::new(t!("Uygula"), crate::prompt::Kind::Primary, |text, _, cx| {
                            let raw = text.unwrap_or_default();
                            let trimmed = raw.trim();
                            let kbps = if trimmed.is_empty() {
                                0
                            } else {
                                trimmed.parse::<u64>().map_err(|_| t!("KB/sn cinsinden bir sayı girin (0 = sınırsız)").to_string())?
                            };
                            crate::hyperdownload::change_options(json!({ "max-overall-download-limit": crate::hyperdownload::rate_text(kbps) }), cx);
                            Ok(())
                        }),
                        crate::prompt::Button::cancel(),
                    ],
                    window,
                    cx,
                );
            });
        let has_active = self.live.as_ref().is_some_and(|l| l.iter().any(|d| d.status == "active" && !d.seeding));
        let has_paused = self.live.as_ref().is_some_and(|l| l.iter().any(|d| d.status == "paused" && !d.seeding && !d.awaiting_dir));
        let me_all = cx.entity().downgrade();
        let pause_or_resume_all = if has_active {
            let me = me_all.clone();
            Some(
                icon_button("dl-pause-all", L::Pause, t!("Tüm indirmeleri duraklat"), p).on_click(move |_, _, cx| {
                    let _ = me.update(cx, |v, cx| v.global_command("aria2.pauseAll", cx));
                }),
            )
        } else if has_paused {
            let me = me_all.clone();
            Some(
                icon_button("dl-resume-all", L::Play, t!("Tüm indirmeleri sürdür"), p).on_click(move |_, _, cx| {
                    let _ = me.update(cx, |v, cx| v.global_command("aria2.unpauseAll", cx));
                }),
            )
        } else {
            None
        };
        let ul_tip: SharedString = if ul_limit_kbps > 0 {
            t!("Özel yükleme hız sınırı: {limit}").replace("{limit}", &fmt_lim(ul_limit_kbps)).into()
        } else {
            t!("Torrent yükleme hız sınırı ayarla (KB/sn, 0 = sınırsız)").into()
        };
        let ul_limit = div()
            .id("dl-ul-limit")
            .h(px(28.))
            .min_w(px(28.))
            .when(ul_limit_kbps > 0, |d| d.px_2().gap_1().border_1().border_color(p.accent.opacity(0.6)).bg(p.accent.opacity(0.12)))
            .flex()
            .items_center()
            .justify_center()
            .rounded(theme::RADIUS_SM)
            .cursor_pointer()
            .text_xs()
            .text_color(if ul_limit_kbps > 0 { p.accent } else { p.text_secondary })
            .hover(move |s| s.bg(hover))
            .tooltip(move |_, cx| rf_ui::tooltip::text(&ul_tip, cx))
            .child(Icon::new(L::ArrowUp).size(px(15.)).text_color(if ul_limit_kbps > 0 { p.accent } else { p.text_secondary }))
            .when(ul_limit_kbps > 0, |d| d.child(fmt_lim(ul_limit_kbps)))
            .on_click(move |_, window, cx| {
                let cur = ul_limit_kbps;
                let initial = if cur == 0 { String::new() } else { cur.to_string() };
                crate::prompt::show(
                    t!("Torrent yükleme sınırı"),
                    Some(t!("Azami torrent yükleme hızı, KB/sn (0 veya boş = sınırsız):").to_string()),
                    Some((initial, t!("ör. 512 KB/sn için 512").to_string())),
                    vec![
                        crate::prompt::Button::new(t!("Uygula"), crate::prompt::Kind::Primary, move |text, _, cx| {
                            let raw = text.unwrap_or_default();
                            let trimmed = raw.trim();
                            let kbps = if trimmed.is_empty() {
                                0
                            } else {
                                trimmed.parse::<u64>().map_err(|_| t!("KB/sn cinsinden bir sayı girin (0 = sınırsız)").to_string())?
                            };
                            crate::hyperdownload::change_options(json!({ "max-overall-upload-limit": crate::hyperdownload::rate_text(kbps) }), cx);
                            Ok(())
                        }),
                        crate::prompt::Button::cancel(),
                    ],
                    window,
                    cx,
                );
            });
        let filter_btn = {
            let me = me_all.clone();
            let hover = p.hover;
            div()
                .id("dl-filter")
                .h(px(28.))
                .px_2p5()
                .flex()
                .items_center()
                .gap_1p5()
                .rounded(theme::RADIUS_SM)
                .border_1()
                .border_color(if self.filter == KindFilter::All { p.divider } else { p.accent.opacity(0.6) })
                .bg(if self.filter == KindFilter::All { gpui::transparent_black() } else { p.accent.opacity(0.12) })
                .cursor_pointer()
                .text_xs()
                .text_color(if self.filter == KindFilter::All { p.text_secondary } else { p.accent })
                .hover(move |s| s.bg(hover))
                .tooltip(|_, cx| rf_ui::tooltip::label(t!("Filtre: Tümü → Torrentler → İndirilenler"), cx))
                .child(Icon::new(self.filter.icon()).size(px(13.)))
                .child(self.filter.label())
                .on_click(move |_, _, cx| {
                    let _ = me.update(cx, |v, cx| v.cycle_filter(cx));
                })
        };
        let add = crate::settings_view::button("dl-add", p, t!("Bağlantı ekle"), |window, cx| {
            if let Some(dir) = crate::hyperdownload::download_folder(cx.global::<crate::settings::Settings>()) {
                crate::hyperdownload::ask_link(dir, window, cx);
            }
        });
        let power_btn = {
            let qp = self.queue_power;
            let active = qp != QueuePower::Off;
            let hover = p.hover;
            let m = cx.entity().downgrade();
            let hib_ok = self.hibernate_offered;
            div()
                .id("dl-queue-power")
                .h(px(28.))
                .px_2()
                .gap_1()
                .flex()
                .items_center()
                .rounded(theme::RADIUS_SM)
                .border_1()
                .border_color(if active { p.accent.opacity(0.65) } else { p.divider })
                .bg(if active { p.accent.opacity(0.14) } else { gpui::transparent_black() })
                .text_xs()
                .text_color(if active { p.accent } else { p.text_secondary })
                .cursor_pointer()
                .hover(move |s| s.bg(hover))
                .tooltip(|_, cx| rf_ui::tooltip::label(t!("Kuyruk bitince…"), cx))
                .child(Icon::new(L::Power).size(px(13.)).text_color(if active { p.accent } else { p.text_secondary }))
                .when(active, |el| el.child(qp.label()))
                .on_click(move |_, _, cx| {
                    let _ = m.update(cx, |v, cx| {
                        v.queue_power = v.queue_power.next(hib_ok);
                        v.queue_watch = QueueWatch::default();
                        v.power_countdown = None;
                        v.queue_waiting_extract = false;
                        cx.notify();
                    });
                })
        };
        v_flex()
            .gap_2()
            .px_5()
            .pt_4()
            .pb_3()
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(div().size(px(28.)).flex_shrink_0().flex().items_center().justify_center().rounded(px(7.)).bg(p.accent.opacity(0.14)).child(Icon::new(L::ArrowDownToLine).size(px(16.)).text_color(p.accent)))
                    .child(div().h(px(28.)).flex().items_center().text_xl().line_height(px(20.)).pb(px(1.)).font_weight(FontWeight::SEMIBOLD).child("hyperdownload"))
                    .child(div().flex_1())
                    .when(total > 0, |d| d.child(div().text_lg().font_weight(FontWeight::SEMIBOLD).text_color(p.accent).child(format!("↓ {}", crate::transfer_view::speed_text(total as f64)))))
                    .when(total_up > 0, |d| d.child(div().text_sm().font_weight(FontWeight::MEDIUM).text_color(p.text_secondary).child(format!("↑ {}", crate::transfer_view::speed_text(total_up as f64)))))
                    .child(filter_btn)
                    .children(pause_or_resume_all)
                    .child(turtle_btn)
                    .child(speed_custom)
                    .child(ul_limit)
                    .child(power_btn)
                    .child(add),
            )
            .child(self.render_skyline(p))
            .into_any_element()
    }
}

/// A section's title line: its name, a count or summary beside it, and at the right what it offers.
fn section_title(name: &'static str, beside: Option<String>, right: Option<(Option<String>, Option<AnyElement>)>, p: &Palette) -> AnyElement {
    let (note, action) = right.unwrap_or((None, None));
    h_flex()
        .px_2()
        .pt_3()
        .pb_1()
        .gap_2()
        .items_center()
        .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(name))
        .children(beside.map(|b| div().text_xs().text_color(p.text_tertiary).child(b)))
        .child(div().flex_1())
        .children(note.map(|n| div().text_xs().text_color(p.text_tertiary).child(n)))
        .children(action)
        .into_any_element()
}

/// The numbers' columns: fixed widths, right-aligned, so they do not dance while they change.
fn col(w: f32, text: impl Into<SharedString>, color: Hsla) -> Div {
    div().w(px(w)).flex_shrink_0().text_right().text_xs().text_color(color).whitespace_nowrap().child(text.into())
}

fn sort_header(sort: Option<(SortCol, bool)>, p: &Palette, me: WeakEntity<DownloadsView>) -> AnyElement {
    let header_btn = |id: &'static str, label: &'static str, col: SortCol, width: Option<f32>, align_right: bool| {
        let active = sort.filter(|(c, _)| *c == col).map(|(_, asc)| asc);
        let m = me.clone();
        let hover = p.hover;
        let mut el = h_flex()
            .id(id)
            .gap_1()
            .items_center()
            .cursor_pointer()
            .px_1()
            .py_0p5()
            .rounded(theme::RADIUS_SM)
            .text_xs()
            .text_color(if active.is_some() { p.accent } else { p.text_tertiary })
            .hover(move |s| s.bg(hover))
            .on_click(move |_, _, cx| {
                let _ = m.update(cx, |v, cx| v.toggle_sort(col, cx));
            });
        if align_right {
            el = el.justify_end();
        }
        if let Some(w) = width {
            el = el.w(px(w)).flex_shrink_0();
        } else {
            el = el.flex_1().min_w_0();
        }
        el.child(label).when_some(active, |d, asc| d.child(Icon::new(if asc { L::ChevronUp } else { L::ChevronDown }).size(px(12.))))
    };
    h_flex()
        .px_2()
        .py_1()
        .gap_3()
        .items_center()
        .child(div().w(px(32.)).flex_shrink_0())
        .child(header_btn("dl-sort-name", t!("Ad"), SortCol::Name, None, false))
        .child(header_btn("dl-sort-size", t!("Boyut"), SortCol::Size, Some(135.), true))
        .child(header_btn("dl-sort-state", t!("Durum"), SortCol::State, Some(92.), true))
        .child(header_btn("dl-sort-speed", t!("Hız"), SortCol::Speed, Some(88.), true))
        .child(div().w(px(72.)).flex_shrink_0().text_right().text_xs().text_color(p.text_tertiary).px_1().child(t!("Kalan süre")))
        .child(div().w(px(88.)).flex_shrink_0())
        .into_any_element()
}

fn category_badge(cat: &crate::hd_categories::Category) -> AnyElement {
    let c = crate::hd_categories::color_hsla(cat.color);
    h_flex()
        .flex_shrink_0()
        .px_1p5()
        .py_0p5()
        .gap_1()
        .items_center()
        .rounded_full()
        .border_1()
        .border_color(c.opacity(0.45))
        .bg(c.opacity(0.14))
        .text_xs()
        .text_color(c)
        .child(div().size(px(6.)).rounded_full().bg(c).flex_shrink_0())
        .child(cat.name.clone())
        .into_any_element()
}

fn live_row(d: &Live, cat: Option<&crate::hd_categories::Category>, expanded: bool, exp_trackers: bool, selected: bool, p: &Palette, me: WeakEntity<DownloadsView>) -> AnyElement {
    let paused = d.status == "paused";
    let failed = d.status == "error";
    let sizes = if d.searching {
        String::new()
    } else if d.total > 0 {
        format!("{} / {}", format::size(d.done), format::size(d.total))
    } else {
        format::size(d.done)
    };
    let state_label = if d.awaiting_dir {
        t!("Bekliyor…").to_string()
    } else if failed {
        t!("Hata").to_string()
    } else if paused {
        t!("Duraklatıldı").to_string()
    } else if d.reconnecting {
        t!("Yeniden bağlanıyor…").to_string()
    } else if d.searching {
        t!("Aranıyor…").to_string()
    } else if d.choosing {
        t!("Seçiliyor…").to_string()
    } else if d.seeding {
        t!("Seed ediliyor").to_string()
    } else if d.status == "waiting" {
        t!("Bekliyor").to_string()
    } else {
        t!("İndiriliyor").to_string()
    };
    let state_color = if failed {
        p.danger
    } else if paused || d.awaiting_dir {
        p.text_tertiary
    } else if d.reconnecting {
        p.accent
    } else {
        p.text_secondary
    };
    let speed = if !paused && !failed && !d.reconnecting && !d.awaiting_dir && d.speed > 0 {
        crate::transfer_view::speed_text(d.speed as f64)
    } else {
        String::new()
    };
    let eta = d.eta.filter(|_| !paused && !d.reconnecting && d.speed > 0).map(eta_text).unwrap_or_default();
    let caption = if d.awaiting_dir {
        t!("Kaydedileceği klasör bekleniyor (seçmek için Oynat'a basın)").to_string()
    } else if d.searching {
        t!("Eşler aranıyor…").to_string()
    } else if d.choosing {
        t!("Dosyaların seçilmesi bekleniyor").to_string()
    } else if d.reconnecting {
        if d.last_error.is_empty() {
            t!("Yeniden bağlanıyor…").to_string()
        } else {
            format!("{} · {}", t!("Yeniden bağlanıyor…"), d.last_error)
        }
    } else if d.seeding {
        seeding_caption(d)
    } else if failed || !d.error.is_empty() {
        d.error.clone()
    } else if d.torrent {
        format!("{} {}", d.links, t!("eş"))
    } else {
        format!("{} {}", d.links, t!("bağlantı"))
    };
    let bar = if d.searching {
        searching_bar(("dl-search", hash_of(&d.gid)), p)
    } else if d.torrent {
        map_bar(&d.map, d.total, d.done, p)
    } else {
        segment_bar(&d.segments, d.total, d.done, p)
    };
    let (g1, g2, g3, g_trk, g_sel, g_drag, g_ctx, d_dbl, m1, m2, m3, m_trk, m_sel, m_drag, m_ctx, m_dbl) = (
        d.gid.clone(),
        d.gid.clone(),
        d.gid.clone(),
        d.gid.clone(),
        d.gid.clone(),
        d.gid.clone(),
        d.gid.clone(),
        d.clone(),
        me.clone(),
        me.clone(),
        me.clone(),
        me.clone(),
        me.clone(),
        me.clone(),
        me.clone(),
        me,
    );
    let watch_btn = d.watch.clone().map(|(file_ix, _)| {
        let hover = p.hover;
        let gid_w = d.gid.clone();
        let path_w = d.files.get(file_ix.saturating_sub(1)).map(|f| PathBuf::from(&f.path)).unwrap_or_default();
        div()
            .id(("dl-watch", hash_of(&d.gid)))
            .size(px(28.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(theme::RADIUS_SM)
            .cursor_pointer()
            .hover(move |s| s.bg(hover))
            .tooltip(|_, cx| rf_ui::tooltip::label(t!("İzle"), cx))
            .child(Icon::new(L::Play).size(px(15.)).text_color(p.accent))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(move |_, _, cx| {
                crate::hyperdownload::watch(&gid_w, file_ix, path_w.clone(), cx);
            })
    });
    let trackers_btn = (d.torrent && !d.searching && !d.choosing).then(|| {
        let hover = p.hover;
        div()
            .id(("dl-trackers", hash_of(&d.gid)))
            .size(px(28.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(theme::RADIUS_SM)
            .cursor_pointer()
            .when(exp_trackers, |el| el.bg(p.accent.opacity(0.16)))
            .hover(move |s| s.bg(hover))
            .tooltip(|_, cx| rf_ui::tooltip::label(t!("İzleyiciler ve eşler"), cx))
            .child(Icon::new(L::Network).size(px(15.)).text_color(if exp_trackers { p.accent } else { p.text_secondary }))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(move |_, _, cx| {
                let _ = m_trk.update(cx, |v, cx| v.toggle_trackers_panel(g_trk.clone(), cx));
            })
    });
    let files_btn = (d.torrent && !d.searching && !d.choosing).then(|| {
        let hover = p.hover;
        div()
            .id(("dl-files", hash_of(&d.gid)))
            .size(px(28.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(theme::RADIUS_SM)
            .cursor_pointer()
            .when(expanded, |el| el.bg(p.accent.opacity(0.16)))
            .hover(move |s| s.bg(hover))
            .tooltip(|_, cx| rf_ui::tooltip::label(t!("Dosyaları ve önceliği yönet"), cx))
            .child(Icon::new(L::ListChecks).size(px(15.)).text_color(if expanded { p.accent } else { p.text_secondary }))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(move |_, _, cx| {
                let _ = m3.update(cx, |v, cx| v.toggle_torrent_files(g3.clone(), cx));
            })
    });
    let d_tgl = d.clone();
    let toggle = icon_button(("dl-toggle", hash_of(&d.gid)), if paused || failed { L::Play } else { L::Pause }, if paused || failed { t!("Sürdür") } else { t!("Duraklat") }, p)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, _, cx| {
            if d_tgl.awaiting_dir && !failed {
                let _ = m1.update(cx, |v, cx| v.double_click_live(d_tgl.clone(), cx));
                return;
            }
            let method = if paused || failed { "aria2.unpause" } else { "aria2.pause" };
            let _ = m1.update(cx, |v, cx| v.command_many(method, vec![g1.clone()], cx));
        });
    let cancel = icon_button(("dl-cancel", hash_of(&d.gid)), L::X, t!("İptal"), p)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, window, cx| {
            let _ = m2.update(cx, |v, cx| v.prompt_delete_selected(vec![g2.clone()], window, cx));
        });
    h_flex()
        .id(("dl-live", hash_of(&d.gid)))
        .px_2()
        .py_2()
        .gap_3()
        .items_center()
        .rounded(theme::RADIUS_SM)
        .cursor_pointer()
        .when(selected, |el| el.bg(p.accent.opacity(0.14)))
        .hover(|s| s.bg(if selected { p.accent.opacity(0.20) } else { p.hover }))
        .on_mouse_down(MouseButton::Left, move |ev: &MouseDownEvent, window, cx| {
            cx.stop_propagation();
            let _ = m_sel.update(cx, |v, cx| v.select_row(g_sel.clone(), ev.modifiers.control, ev.modifiers.shift, window, cx));
        })
        .on_mouse_move(move |ev: &MouseMoveEvent, _, cx| {
            if ev.pressed_button == Some(MouseButton::Left) {
                let _ = m_drag.update(cx, |v, cx| v.drag_select_to(g_drag.clone(), cx));
            }
        })
        .on_mouse_down(MouseButton::Right, move |ev: &MouseDownEvent, window, cx| {
            cx.stop_propagation();
            let _ = m_ctx.update(cx, |v, cx| v.show_row_menu(g_ctx.clone(), ev.position, window, cx));
        })
        .on_click(move |ev: &ClickEvent, _, cx| {
            if ev.click_count() >= 2 {
                let _ = m_dbl.update(cx, |v, cx| v.double_click_live(d_dbl.clone(), cx));
            }
        })
        .child(div().size(px(32.)).flex_shrink_0().flex().items_center().justify_center().rounded(px(8.)).bg(p.card_bg).child(Icon::new(if d.torrent { L::Magnet } else { L::FileDown }).size(px(16.)).text_color(p.text_secondary)))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1p5()
                .child(
                    h_flex()
                        .gap_3()
                        .items_center()
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_2()
                                .items_center()
                                .child(div().min_w_0().truncate().text_sm().font_weight(FontWeight::MEDIUM).child(d.name.clone()))
                                .children(cat.map(category_badge))
                                .when(d.limit_bps > 0, |el| {
                                    el.child(
                                        div()
                                            .flex_shrink_0()
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded_full()
                                            .border_1()
                                            .border_color(p.accent.opacity(0.45))
                                            .bg(p.accent.opacity(0.12))
                                            .text_xs()
                                            .text_color(p.accent)
                                            .child(format!("↓ {}", format_limit_kbps((d.limit_bps / 1024).max(1)))),
                                    )
                                }),
                        )
                        .child(col(135., sizes, p.text_secondary))
                        .child(col(92., state_label, state_color))
                        .child(col(88., speed, p.text))
                        .child(col(72., eta, p.text_secondary)),
                )
                .child(div().w_full().child(bar))
                // (own line: at the bar's side the longer texts ran over it)
                .child(div().w_full().truncate().text_xs().text_color(if failed || !d.error.is_empty() { p.danger } else { p.text_tertiary }).child(caption)),
        )
        .child(h_flex().flex_shrink_0().gap_1().justify_end().children(watch_btn).children(trackers_btn).children(files_btn).child(toggle).child(cancel))
        .into_any_element()
}

struct TfFilterState<'a> {
    search: Option<&'a Entity<rf_ui::input::InputState>>,
    search_val: &'a str,
    min_mb: Option<&'a Entity<rf_ui::input::InputState>>,
    min_mb_val: &'a str,
    size_unit: crate::torrent_choice::SizeUnit,
    ext: Option<&'a str>,
    sort: (crate::torrent_choice::SortCol, bool),
    open_folders: &'a std::collections::HashMap<String, bool>,
    filter_closed: &'a std::collections::HashSet<String>,
    tree_cache: &'a std::cell::RefCell<Option<TfTreeCache>>,
    scroll: &'a gpui::UniformListScrollHandle,
}

fn type_chip_btn(id: impl Into<ElementId>, label: String, on: bool, p: &Palette, on_click: impl Fn(&mut App) + 'static) -> AnyElement {
    let hover = p.hover;
    div()
        .id(id.into())
        .h(px(22.))
        .px_2()
        .flex()
        .items_center()
        .flex_shrink_0()
        .rounded_full()
        .border_1()
        .border_color(if on { p.accent.opacity(0.65) } else { p.divider })
        .bg(if on { p.accent.opacity(0.14) } else { gpui::transparent_black() })
        .text_xs()
        .text_color(if on { p.accent } else { p.text_secondary })
        .when(on, |d| d.font_weight(FontWeight::MEDIUM))
        .cursor_pointer()
        .hover(move |s| s.bg(hover))
        .on_click(move |_, _, cx| on_click(cx))
        .child(label)
        .into_any_element()
}

fn done_sort_header(sort: (DoneSortCol, bool), p: &Palette, me: WeakEntity<DownloadsView>) -> AnyElement {
    let header_btn = |id: &'static str, label: &'static str, col: DoneSortCol, width: Option<f32>, align_right: bool| {
        let active = (sort.0 == col).then_some(sort.1);
        let m = me.clone();
        let hover = p.hover;
        let mut el = h_flex()
            .id(id)
            .gap_1()
            .items_center()
            .cursor_pointer()
            .px_1()
            .py_0p5()
            .rounded(theme::RADIUS_SM)
            .text_xs()
            .text_color(if active.is_some() { p.accent } else { p.text_tertiary })
            .hover(move |s| s.bg(hover))
            .on_click(move |_, _, cx| {
                let _ = m.update(cx, |v, cx| v.toggle_done_sort(col, cx));
            });
        if align_right {
            el = el.justify_end();
        }
        if let Some(w) = width {
            el = el.w(px(w)).flex_shrink_0();
        } else {
            el = el.flex_1().min_w_0();
        }
        el.child(label).when_some(active, |d, asc| d.child(Icon::new(if asc { L::ChevronUp } else { L::ChevronDown }).size(px(12.))))
    };
    h_flex()
        .px_2()
        .py_1()
        .gap_3()
        .items_center()
        .child(div().w(px(32.)).flex_shrink_0())
        .child(header_btn("dl-done-sort-name", t!("Ad"), DoneSortCol::Name, None, false))
        .child(header_btn("dl-done-sort-type", t!("Tür"), DoneSortCol::FileType, Some(72.), true))
        .child(header_btn("dl-done-sort-size", t!("Boyut"), DoneSortCol::Size, Some(90.), true))
        .child(header_btn("dl-done-sort-date", t!("Tarih"), DoneSortCol::Date, Some(130.), true))
        .child(div().w(px(60.)).flex_shrink_0())
        .into_any_element()
}

/// Live file manager expanded under a torrent row: collapsible folder tree matching the torrent choice dialog,
/// filter/sort by name, file type, and size; toggle matching files on/off; and toggle High/Normal priority for selected files only.
fn torrent_files_panel(d: &Live, tf: &TfFilterState<'_>, p: &Palette, me: WeakEntity<DownloadsView>) -> AnyElement {
    use crate::torrent_choice::{Mark, SortCol, Tree};

    let mut panel = v_flex()
        .id(("dl-tf-panel", hash_of(&d.gid)))
        .ml(px(44.))
        .mr_2()
        .mb_2()
        .px_3()
        .py_2p5()
        .gap_2()
        .rounded(theme::RADIUS_SM)
        .bg(p.card_bg)
        .border_1()
        .border_color(p.divider)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
    if d.files.is_empty() {
        return panel.child(div().text_xs().text_color(p.text_tertiary).child(t!("Henüz dosya yok."))).into_any_element();
    }

    let gid_hash = hash_of(&d.gid);
    let min_bytes = crate::torrent_choice::parse_min_size(tf.min_mb_val, tf.size_unit);
    let is_filtered = !tf.search_val.trim().is_empty() || tf.ext.is_some() || min_bytes > 0;

    let (matched, rows, ext_chips, all_folder_paths) = {
        let mut slot = tf.tree_cache.borrow_mut();
        let hit = slot
            .as_ref()
            .is_some_and(|c| c.gid == d.gid && c.files_len == d.files.len() && c.sort == tf.sort);
        if hit {
            let c = slot.as_mut().unwrap();
            for (i, f) in d.files.iter().enumerate() {
                if let Some(chk) = c.tree.checked.get_mut(i) {
                    *chk = f.selected;
                }
            }
            c.tree.apply_open_map(tf.open_folders);
        } else {
            let raw_files: Vec<(String, u64)> = d
                .files
                .iter()
                .map(|f| {
                    let p_str = if f.path.trim().is_empty() { f.name.clone() } else { f.path.clone() };
                    (p_str, f.length)
                })
                .collect();
            let suggested: Vec<usize> = d.files.iter().enumerate().filter(|(_, f)| f.selected).map(|(i, _)| i).collect();
            let mut tree = Tree::new(&raw_files, &suggested);
            tree.sort_by(tf.sort.0, tf.sort.1);
            tree.apply_open_map(tf.open_folders);
            let ext_chips = top_type_chips(d.files.iter().filter_map(|f| crate::torrent_choice::file_ext(&f.name)), 12);
            let all_folder_paths = tree.all_folder_paths();
            *slot = Some(TfTreeCache {
                gid: d.gid.clone(),
                files_len: d.files.len(),
                sort: tf.sort,
                tree,
                ext_chips,
                all_folder_paths,
            });
        }
        let c = slot.as_ref().unwrap();
        let matched = c.tree.matching_files(tf.search_val, tf.ext, min_bytes);
        let rows = if is_filtered {
            c.tree.visible_rows_filtered(&matched, tf.filter_closed)
        } else {
            c.tree.rows()
        };
        (matched, rows, c.ext_chips.clone(), c.all_folder_paths.clone())
    };
    let has_folders = !all_folder_paths.is_empty();

    let total_files = d.files.len();
    let total_selected = d.files.iter().filter(|f| f.selected).count();
    let selected_bytes: u64 = d.files.iter().filter(|f| f.selected).map(|f| f.length).sum();

    // Matching files (0-based indices into `d.files`)
    let matching_indices: Vec<usize> = (0..total_files).filter(|&i| matched.get(i).copied().unwrap_or(false)).collect();
    let select_all_pairs: Vec<(usize, u8)> = matching_indices
        .iter()
        .copied()
        .filter(|&i| !d.files[i].selected)
        .map(|i| (d.files[i].index, 1u8))
        .collect();
    let mut none_pool: Vec<usize> = matching_indices
        .iter()
        .copied()
        .filter(|&i| d.files[i].selected)
        .collect();
    if none_pool.len() >= total_selected && !none_pool.is_empty() {
        none_pool.pop();
    }
    let select_none_pairs: Vec<(usize, u8)> = none_pool.into_iter().map(|i| (d.files[i].index, 0u8)).collect();

    // High <-> Normal button operates strictly on SELECTED matching files (never selects unselected files!).
    let selected_vis_indices: Vec<usize> = matching_indices
        .iter()
        .copied()
        .filter(|&i| d.files[i].selected)
        .collect();
    let all_sel_high = !selected_vis_indices.is_empty() && selected_vis_indices.iter().all(|&i| d.files[i].priority == 2);
    let pri_target: u8 = if all_sel_high { 1 } else { 2 };
    let pri_label: &'static str = if all_sel_high { t!("Normal") } else { t!("Yüksek") };
    let pri_pairs: Vec<(usize, u8)> = selected_vis_indices.iter().map(|&i| (d.files[i].index, pri_target)).collect();

    let hover = p.hover;
    let border = p.border;
    let make_toolbar_btn = |tag: &str, label: &'static str, pairs: Vec<(usize, u8)>, active_style: bool| {
        let disabled = pairs.is_empty();
        let gid_b = d.gid.clone();
        let m_b = me.clone();
        div()
            .id(("dl-tf-bulk", hash_of(&format!("{gid_hash}:{tag}"))))
            .h(px(26.))
            .px_2p5()
            .flex()
            .items_center()
            .flex_shrink_0()
            .rounded(theme::RADIUS_SM)
            .border_1()
            .border_color(if active_style && !disabled { p.accent.opacity(0.6) } else { border })
            .bg(if active_style && !disabled { p.accent.opacity(0.16) } else { p.hover.opacity(0.55) })
            .text_xs()
            .text_color(if disabled { p.text_tertiary.opacity(0.5) } else if active_style { p.accent } else { p.text })
            .when(!disabled, |el| el.cursor_pointer().hover(move |s| s.bg(hover)))
            .child(label)
            .when(!disabled, |el| {
                el.on_click(move |_, _, cx| {
                    let g = gid_b.clone();
                    let ps = pairs.clone();
                    let _ = m_b.update(cx, |v, cx| v.set_file_priorities(g, ps, cx));
                })
            })
    };

    // Row 1 (matches Photo 3): Select all / Select none / High↔Normal / Expand all / Collapse all ... {sel} / {total} · {bytes}
    let m_exp = me.clone();
    let m_col = me.clone();
    let exp_paths = all_folder_paths.clone();
    let col_paths = all_folder_paths;
    let mut top_bar = h_flex()
        .gap_1p5()
        .items_center()
        .flex_wrap()
        .child(make_toolbar_btn("all", t!("Tümünü seç"), select_all_pairs, false))
        .child(make_toolbar_btn("none", t!("Hiçbiri"), select_none_pairs, false))
        .child(make_toolbar_btn("pri", pri_label, pri_pairs, all_sel_high));
    if has_folders {
        top_bar = top_bar
            .child(
                div()
                    .id(("dl-tf-expand-all", gid_hash))
                    .h(px(26.))
                    .px_2()
                    .flex()
                    .items_center()
                    .flex_shrink_0()
                    .rounded(theme::RADIUS_SM)
                    .border_1()
                    .border_color(border)
                    .bg(p.hover.opacity(0.4))
                    .text_xs()
                    .text_color(p.text_secondary)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover))
                    .child(t!("Tümünü genişlet"))
                    .on_click(move |_, _, cx| {
                        let paths = exp_paths.clone();
                        let _ = m_exp.update(cx, |v, cx| {
                            if is_filtered {
                                v.tf_filter_closed.clear();
                            } else {
                                for fp in paths {
                                    v.tf_open_folders.insert(fp, true);
                                }
                            }
                            cx.notify();
                        });
                    }),
            )
            .child(
                div()
                    .id(("dl-tf-collapse-all", gid_hash))
                    .h(px(26.))
                    .px_2()
                    .flex()
                    .items_center()
                    .flex_shrink_0()
                    .rounded(theme::RADIUS_SM)
                    .border_1()
                    .border_color(border)
                    .bg(p.hover.opacity(0.4))
                    .text_xs()
                    .text_color(p.text_secondary)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover))
                    .child(t!("Tümünü daralt"))
                    .on_click(move |_, _, cx| {
                        let paths = col_paths.clone();
                        let _ = m_col.update(cx, |v, cx| {
                            if is_filtered {
                                v.tf_filter_closed = paths;
                            } else {
                                for fp in paths {
                                    v.tf_open_folders.insert(fp, false);
                                }
                            }
                            cx.notify();
                        });
                    }),
            );
    }
    top_bar = top_bar
        .child(div().flex_1())
        .child(
            div()
                .text_xs()
                .text_color(p.text_secondary)
                .flex_shrink_0()
                .child(format!("{total_selected} / {total_files} · {}", format::size(selected_bytes))),
        );
    panel = panel.child(top_bar);

    // Row 2: search input + ≥ Min [MB/GB/KB]
    let search_box = tf.search.map(|e| {
        h_flex()
            .id(("dl-tf-search", gid_hash))
            .flex_1()
            .min_w(px(220.))
            .h(px(28.))
            .px_2()
            .gap_1p5()
            .items_center()
            .rounded(theme::RADIUS_SM)
            .bg(p.hover.opacity(0.55))
            .border_1()
            .border_color(if !tf.search_val.trim().is_empty() { p.accent.opacity(0.65) } else { p.border })
            .child(Icon::new(L::Search).size(px(13.)).text_color(p.text_secondary))
            .child(crate::text_menu::input(e).appearance(false).flex_1())
    });
    let m_unit = me.clone();
    let unit_border = p.border;
    let min_mb_box = tf.min_mb.map(|e| {
        h_flex()
            .id(("dl-tf-minmb", gid_hash))
            .h(px(28.))
            .w(px(164.))
            .pl_2()
            .pr_1()
            .gap_1p5()
            .flex_shrink_0()
            .items_center()
            .rounded(theme::RADIUS_SM)
            .bg(p.hover.opacity(0.55))
            .border_1()
            .border_color(if min_bytes > 0 { p.accent.opacity(0.65) } else { p.border })
            .child(div().text_xs().text_color(p.text_tertiary).flex_shrink_0().child("≥"))
            .child(crate::text_menu::input(e).appearance(false).flex_1())
            .child(
                div()
                    .id(("dl-tf-size-unit", gid_hash))
                    .h(px(20.))
                    .px_2()
                    .flex()
                    .items_center()
                    .flex_shrink_0()
                    .rounded(px(4.))
                    .border_1()
                    .border_color(p.border)
                    .bg(p.hover)
                    .text_xs()
                    .text_color(p.text_secondary)
                    .cursor_pointer()
                    .hover(move |s| s.bg(unit_border))
                    .tooltip(|_, cx| rf_ui::tooltip::label(t!("Birim değiştir (MB → GB → KB)"), cx))
                    .child(tf.size_unit.label())
                    .on_click(move |_, _, cx| {
                        let _ = m_unit.update(cx, |v, cx| {
                            v.tf_size_unit = v.tf_size_unit.next();
                            cx.notify();
                        });
                    }),
            )
    });
    panel = panel.child(h_flex().gap_2().items_center().flex_wrap().children(search_box).children(min_mb_box));

    if ext_chips.len() >= 2 {
        let mut chip_row = h_flex().gap_1p5().items_center().flex_wrap();
        let m_all = me.clone();
        chip_row = chip_row.child(type_chip_btn(("dl-tf-ext-all", gid_hash), t!("Tümü").to_string(), tf.ext.is_none(), p, move |cx| {
            let _ = m_all.update(cx, |v, cx| {
                v.tf_ext = None;
                cx.notify();
            });
        }));
        for (ix, (ext, count)) in ext_chips.iter().enumerate() {
            let on = tf.ext == Some(ext.as_str());
            let ext_click = ext.clone();
            let m_e = me.clone();
            let cid = hash_of(&format!("{gid_hash}:{ix}:{ext}"));
            chip_row = chip_row.child(type_chip_btn(("dl-tf-ext", cid), format!("{ext} ({count})"), on, p, move |cx| {
                let _ = m_e.update(cx, |v, cx| {
                    v.tf_ext = if v.tf_ext.as_deref() == Some(ext_click.as_str()) { None } else { Some(ext_click.clone()) };
                    cx.notify();
                });
            }));
        }
        panel = panel.child(chip_row);
    }

    // Sortable column header matching Photo 3: Name ↑ | Type | Size
    let tf_header_btn = |tag: &str, label: &'static str, col: SortCol, width: Option<f32>, align_right: bool| {
        let active = (tf.sort.0 == col).then_some(tf.sort.1);
        let m = me.clone();
        let id = hash_of(&format!("{gid_hash}:{tag}"));
        let mut el = h_flex()
            .id(("dl-tf-sort", id))
            .gap_1()
            .items_center()
            .cursor_pointer()
            .px_1()
            .py_0p5()
            .rounded(theme::RADIUS_SM)
            .text_xs()
            .text_color(if active.is_some() { p.accent } else { p.text_tertiary })
            .hover(move |s| s.bg(hover))
            .on_click(move |_, _, cx| {
                let _ = m.update(cx, |v, cx| v.toggle_tf_sort(col, cx));
            });
        if align_right {
            el = el.justify_end();
        }
        if let Some(w) = width {
            el = el.w(px(w)).flex_shrink_0();
        } else {
            el = el.flex_1().min_w_0();
        }
        el.child(label).when_some(active, |d, asc| d.child(Icon::new(if asc { L::ChevronUp } else { L::ChevronDown }).size(px(11.))))
    };
    panel = panel.child(
        h_flex()
            .px_2()
            .pb_1()
            .gap_2()
            .items_center()
            .border_b_1()
            .border_color(p.divider)
            .child(div().w(px(18. + 8. + 16. + 8. + 15.)).flex_shrink_0())
            .child(tf_header_btn("name", t!("Ad"), SortCol::Name, None, false))
            .child(tf_header_btn("type", t!("Tür"), SortCol::FileType, Some(72.), false))
            .child(tf_header_btn("size", t!("Boyut"), SortCol::Size, Some(88.), true)),
    );

    if rows.is_empty() {
        return panel.child(div().py_2().text_xs().text_color(p.text_tertiary).child(t!("Eşleşen dosya yok."))).into_any_element();
    }

    let row_count = rows.len();
    let rows_rc = std::rc::Rc::new(rows);
    let matched_rc = std::rc::Rc::new(matched);
    let gid_ul = d.gid.clone();
    let me_ul = me.clone();
    let p_ul = p.clone();
    let list_h = px((row_count.min(14) as f32 * 30.0).max(30.0));
    let tree_list = div()
        .w_full()
        .h(list_h)
        .when(row_count > 14, |el| el.on_scroll(|_, _, cx| cx.stop_propagation()))
        .child(
        gpui::uniform_list(("dl-tf-tree", gid_hash), row_count, move |range: std::ops::Range<usize>, _window, cx| {
            let mut out = Vec::with_capacity(range.len());
            let _ = me_ul.update(cx, |v, _| {
                let Some(live_row) = v.live.as_deref().and_then(|arr| arr.iter().find(|x| x.gid == gid_ul)) else {
                    return;
                };
                let cache_ref = v.tf_tree_cache.borrow();
                let Some(cache) = cache_ref.as_ref().filter(|c| c.gid == gid_ul) else {
                    return;
                };
                let tree = &cache.tree;
                for pos in range {
                    let Some(&node_ix) = rows_rc.get(pos) else { continue };
                    let Some(node) = tree.nodes.get(node_ix) else { continue };
                    let is_folder = node.is_folder();
                    let fpath = tree.folder_path(node_ix).to_string();
                    let mark = if is_filtered {
                        tree.mark_filtered(node_ix, &matched_rc)
                    } else {
                        tree.mark(node_ix)
                    };
                    let open = if is_filtered {
                        !v.tf_filter_closed.contains(&fpath)
                    } else {
                        tree.open.get(node_ix).copied().unwrap_or(false)
                    };
                    let on = mark != Mark::None;
                    let ftype = crate::torrent_choice::file_type_label(&node.name, is_folder);
                    let row_key = hash_of(&format!("{}:{}:{node_ix}", gid_ul, fpath));

                    let sub_files: Vec<usize> = if is_filtered {
                        tree.matched_files_under(node_ix, &matched_rc)
                    } else {
                        tree.order[node.files.clone()].to_vec()
                    };
                    let want_on = mark != Mark::All;
                    let toggle_pairs: Vec<(usize, u8)> = if want_on {
                        sub_files
                            .iter()
                            .copied()
                            .filter_map(|i| live_row.files.get(i).filter(|f| !f.selected).map(|f| (f.index, 1u8)))
                            .collect()
                    } else {
                        let mut off: Vec<usize> = sub_files
                            .iter()
                            .copied()
                            .filter(|&i| live_row.files.get(i).is_some_and(|f| f.selected))
                            .collect();
                        if off.len() >= total_selected && !off.is_empty() {
                            off.pop();
                        }
                        off.into_iter()
                            .filter_map(|i| live_row.files.get(i).map(|f| (f.index, 0u8)))
                            .collect()
                    };

                    let box_el = div()
                        .size(px(16.))
                        .flex_shrink_0()
                        .rounded(px(4.))
                        .border_1()
                        .border_color(if on { p_ul.accent } else { p_ul.border })
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(on, |el| el.bg(p_ul.accent))
                        .when(mark == Mark::All, |el| el.child(Icon::new(L::Check).size(px(12.)).text_color(p_ul.accent_text)))
                        .when(mark == Mark::Some, |el| el.child(Icon::new(L::Minus).size(px(12.)).text_color(p_ul.accent_text)));

                    let fpath_chev = fpath.clone();
                    let m_chev = me_ul.clone();
                    let chevron = div()
                        .id(("dl-tf-chev", row_key))
                        .size(px(18.))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(4.))
                        .when(is_folder, |el| {
                            el.cursor_pointer()
                                .hover(move |s| s.bg(hover))
                                .child(Icon::new(if open { L::ChevronDown } else { L::ChevronRight }).size(px(14.)).text_color(p_ul.text_secondary))
                                .on_click(move |_, _, cx| {
                                    cx.stop_propagation();
                                    let fp = fpath_chev.clone();
                                    let _ = m_chev.update(cx, |v, cx| {
                                        if is_filtered {
                                            if !v.tf_filter_closed.remove(&fp) {
                                                v.tf_filter_closed.insert(fp);
                                            }
                                        } else {
                                            let cur = v.tf_open_folders.get(&fp).copied().unwrap_or(open);
                                            v.tf_open_folders.insert(fp, !cur);
                                        }
                                        cx.notify();
                                    });
                                })
                        });

                    let file_info = (!is_folder)
                        .then(|| tree.order.get(node.files.start).copied())
                        .flatten()
                        .and_then(|fi| live_row.files.get(fi));

                    let pri_pill = file_info.and_then(|f| {
                        if !f.selected {
                            return None;
                        }
                        let is_high = f.priority == 2;
                        let (gid_pri, idx_pri, next_pri, me_pri) = (gid_ul.clone(), f.index, if is_high { 1u8 } else { 2u8 }, me_ul.clone());
                        Some(
                            div()
                                .id(("dl-tf-pri", row_key))
                                .px_1p5()
                                .py_0p5()
                                .flex_shrink_0()
                                .rounded(px(4.))
                                .cursor_pointer()
                                .text_xs()
                                .bg(if is_high { p_ul.accent.opacity(0.2) } else { gpui::transparent_black() })
                                .text_color(if is_high { p_ul.accent } else { p_ul.text_tertiary })
                                .hover(move |s| s.bg(hover))
                                .on_click(move |_, _, cx| {
                                    cx.stop_propagation();
                                    let _ = me_pri.update(cx, |v, cx| v.set_file_priority(gid_pri.clone(), idx_pri, next_pri, cx));
                                })
                                .child(h_flex().gap_1().items_center().child(Icon::new(L::Star).size(px(10.))).child(if is_high { t!("Yüksek") } else { t!("Normal") })),
                        )
                    });

                    let size_cell = if let Some(f) = file_info {
                        let frac = if f.length > 0 { (f.completed.min(f.length) as f32 / f.length as f32).clamp(0.0, 1.0) } else { 0.0 };
                        let pct = (frac * 100.0) as u32;
                        let show_pct = f.selected && pct > 0 && pct < 100;
                        v_flex()
                            .w(px(88.))
                            .flex_shrink_0()
                            .items_end()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p_ul.text_secondary)
                                    .child(if show_pct { format!("{pct}% · {}", format::size(f.length)) } else { format::size(node.bytes) }),
                            )
                            .when(show_pct, |el| {
                                el.child(
                                    div()
                                        .h(px(2.))
                                        .w(px(64.))
                                        .rounded_full()
                                        .bg(p_ul.divider)
                                        .child(div().h_full().w(relative(frac)).rounded_full().bg(if f.priority == 2 { p_ul.accent } else { p_ul.accent.opacity(0.7) })),
                                )
                            })
                            .into_any_element()
                    } else {
                        div().w(px(88.)).flex_shrink_0().text_right().text_xs().text_color(p_ul.text_secondary).child(format::size(node.bytes)).into_any_element()
                    };

                    let gid_row = gid_ul.clone();
                    let m_row = me_ul.clone();
                    let can_toggle = !toggle_pairs.is_empty();
                    out.push(
                        h_flex()
                            .id(("dl-tf-row", row_key))
                            .w_full()
                            .h(px(30.))
                            .pl(px(8. + 18. * node.depth as f32))
                            .pr_2()
                            .gap_2()
                            .items_center()
                            .when(can_toggle, |el| el.cursor_pointer())
                            .rounded(theme::RADIUS_SM)
                            .hover(move |s| s.bg(hover))
                            .child(chevron)
                            .child(box_el)
                            .child(Icon::new(if is_folder { L::Folder } else { L::File }).size(px(15.)).text_color(if is_folder { p_ul.accent } else { p_ul.text_secondary }))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_sm()
                                    .text_color(if on || is_folder { p_ul.text } else { p_ul.text_tertiary })
                                    .child(node.name.clone()),
                            )
                            .children(pri_pill)
                            .child(div().w(px(72.)).flex_shrink_0().truncate().text_xs().text_color(p_ul.text_secondary).child(ftype))
                            .child(size_cell)
                            .when(can_toggle, |el| {
                                el.on_click(move |_, _, cx| {
                                    let g = gid_row.clone();
                                    let ps = toggle_pairs.clone();
                                    let _ = m_row.update(cx, |v, cx| v.set_file_priorities(g, ps, cx));
                                })
                            }),
                    );
                }
            });
            out
        })
        .track_scroll(tf.scroll)
        .size_full(),
    );

    panel.child(tree_list).into_any_element()
}

/// The line under a seeding torrent: its peers, its share ratio and what it has sent. Pure.
fn seeding_caption(d: &Live) -> String {
    let ratio = if d.total > 0 { d.uploaded as f64 / d.total as f64 } else { 0.0 };
    format!("{} {} · {} {:.2} · {} {}", d.links, t!("eş"), t!("oran"), ratio, format::size(d.uploaded), t!("gönderildi"))
}

/// A finished torrent in the Seeding list: stays here when paused (like Downloading) until the original files are deleted
/// or the user explicitly removes it.
fn seeding_row(d: &Live, cat: Option<&crate::hd_categories::Category>, expanded: bool, exp_trackers: bool, selected: bool, p: &Palette, me: WeakEntity<DownloadsView>) -> AnyElement {
    let (gid, g_files, g_trk, g_sel, g_drag, g_ctx, d_dbl, d_tog) = (d.gid.clone(), d.gid.clone(), d.gid.clone(), d.gid.clone(), d.gid.clone(), d.gid.clone(), d.clone(), d.clone());
    let (m_files, m_trk, m_tog, m_del, m_sel, m_drag, m_ctx, m_dbl) = (me.clone(), me.clone(), me.clone(), me.clone(), me.clone(), me.clone(), me.clone(), me);
    let paused = d.seed_paused;
    let hover = p.hover;
    let trackers_btn = (!d.searching && !d.choosing).then(|| {
        div()
            .id(("dl-seed-trackers", hash_of(&d.gid)))
            .size(px(28.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(theme::RADIUS_SM)
            .cursor_pointer()
            .when(exp_trackers, |el| el.bg(p.accent.opacity(0.16)))
            .hover(move |s| s.bg(hover))
            .tooltip(|_, cx| rf_ui::tooltip::label(t!("İzleyiciler ve eşler"), cx))
            .child(Icon::new(L::Network).size(px(15.)).text_color(if exp_trackers { p.accent } else { p.text_secondary }))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(move |_, _, cx| {
                let _ = m_trk.update(cx, |v, cx| v.toggle_trackers_panel(g_trk.clone(), cx));
            })
    });
    let files_btn = (!d.searching && !d.choosing).then(|| {
        div()
            .id(("dl-seed-files", hash_of(&d.gid)))
            .size(px(28.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(theme::RADIUS_SM)
            .cursor_pointer()
            .when(expanded, |el| el.bg(p.accent.opacity(0.16)))
            .hover(move |s| s.bg(hover))
            .tooltip(|_, cx| rf_ui::tooltip::label(t!("Dosyaları ve önceliği yönet"), cx))
            .child(Icon::new(L::ListChecks).size(px(15.)).text_color(if expanded { p.accent } else { p.text_secondary }))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(move |_, _, cx| {
                let _ = m_files.update(cx, |v, cx| v.toggle_torrent_files(g_files.clone(), cx));
            })
    });
    let toggle_btn = icon_button(
        ("dl-seed-toggle", hash_of(&d.gid)),
        if paused { L::Play } else { L::Pause },
        if paused { t!("Sürdür") } else { t!("Duraklat") },
        p,
    )
    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
    .on_click(move |_, _, cx| {
        let _ = m_tog.update(cx, |v, cx| v.toggle_seeding_pause(d_tog.clone(), cx));
    });
    let stop = icon_button(("dl-seed-stop", hash_of(&d.gid)), L::X, t!("Sil"), p)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, window, cx| {
            let _ = m_del.update(cx, |v, cx| v.prompt_delete_selected(vec![gid.clone()], window, cx));
        });
    let bar = if paused {
        div().h(px(6.)).w_full().rounded_full().bg(p.text_tertiary.opacity(0.45)).into_any_element()
    } else {
        map_bar("", d.total.max(1), d.total.max(1), p)
    };
    h_flex()
        .id(("dl-seed", hash_of(&d.gid)))
        .px_2()
        .py_2()
        .gap_3()
        .items_center()
        .rounded(theme::RADIUS_SM)
        .cursor_pointer()
        .when(selected, |el| el.bg(p.accent.opacity(0.14)))
        .hover(|s| s.bg(if selected { p.accent.opacity(0.20) } else { p.hover }))
        .on_mouse_down(MouseButton::Left, move |ev: &MouseDownEvent, window, cx| {
            cx.stop_propagation();
            let _ = m_sel.update(cx, |v, cx| v.select_row(g_sel.clone(), ev.modifiers.control, ev.modifiers.shift, window, cx));
        })
        .on_mouse_move(move |ev: &MouseMoveEvent, _, cx| {
            if ev.pressed_button == Some(MouseButton::Left) {
                let _ = m_drag.update(cx, |v, cx| v.drag_select_to(g_drag.clone(), cx));
            }
        })
        .on_mouse_down(MouseButton::Right, move |ev: &MouseDownEvent, window, cx| {
            cx.stop_propagation();
            let _ = m_ctx.update(cx, |v, cx| v.show_row_menu(g_ctx.clone(), ev.position, window, cx));
        })
        .on_click(move |ev: &ClickEvent, _, cx| {
            if ev.click_count() >= 2 {
                let _ = m_dbl.update(cx, |v, cx| v.toggle_seeding_pause(d_dbl.clone(), cx));
            }
        })
        .child(div().size(px(32.)).flex_shrink_0().flex().items_center().justify_center().rounded(px(8.)).bg(p.card_bg).child(Icon::new(L::FolderDown).size(px(16.)).text_color(if paused { p.text_tertiary } else { p.accent })))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1p5()
                .child(
                    h_flex()
                        .gap_3()
                        .items_center()
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_2()
                                .items_center()
                                .child(div().min_w_0().truncate().text_sm().font_weight(FontWeight::MEDIUM).child(d.name.clone()))
                                .children(cat.map(category_badge))
                                .when(d.limit_bps > 0, |el| {
                                    el.child(
                                        div()
                                            .flex_shrink_0()
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded_full()
                                            .border_1()
                                            .border_color(p.accent.opacity(0.45))
                                            .bg(p.accent.opacity(0.12))
                                            .text_xs()
                                            .text_color(p.accent)
                                            .child(format!("↓ {}", format_limit_kbps((d.limit_bps / 1024).max(1)))),
                                    )
                                }),
                        )
                        .child(col(135., format::size(d.total), p.text_secondary))
                        .child(col(92., if paused { t!("Duraklatıldı") } else { t!("Seed ediliyor") }, if paused { p.text_secondary } else { p.accent }))
                        .child(col(88., if !paused && d.up_speed > 0 { format!("↑ {}", crate::transfer_view::speed_text(d.up_speed as f64)) } else { String::new() }, p.text_secondary))
                        .child(col(72., String::new(), p.text_tertiary)),
                )
                .child(div().w_full().child(bar))
                .child(div().w_full().truncate().text_xs().text_color(p.text_tertiary).child(seeding_caption(d))),
        )
        .child(h_flex().flex_shrink_0().justify_end().gap_1().children(trackers_btn).children(files_btn).child(toggle_btn).child(stop))
        .into_any_element()
}

#[derive(Debug, PartialEq)]
struct PeerRow {
    address: String,
    client: String,
    /// Bytes in all.
    downloaded: u64,
    uploaded: u64,
}

/// One entry of `hd.peers`. Pure.
fn peer_row(v: &Value) -> Option<PeerRow> {
    let bytes = |k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
    Some(PeerRow {
        address: v.get("address").and_then(Value::as_str)?.to_string(),
        client: v.get("client").and_then(Value::as_str).unwrap_or_default().to_string(),
        downloaded: bytes("downloaded"),
        uploaded: bytes("uploaded"),
    })
}

/// The Trackers & peers panel shown under a torrent row (scroll-isolated like `torrent_files_panel`).
fn trackers_peers_panel(d: &Live, trackers: Option<&Value>, peers: Option<&Value>, p: &Palette, me: WeakEntity<DownloadsView>) -> AnyElement {
    let gid_reann = d.gid.clone();
    let gid_add = d.gid.clone();
    let m_reann = me.clone();
    let m_add = me;
    let trackers: Vec<String> = trackers.and_then(Value::as_array).into_iter().flatten().filter_map(|t| t.as_str().map(str::to_string)).collect();
    let peer_rows: Vec<PeerRow> = peers.and_then(Value::as_array).into_iter().flatten().filter_map(peer_row).take(40).collect();
    let hover = p.hover;
    v_flex()
        .id(("dl-tp-panel", hash_of(&d.gid)))
        .mx_2()
        .mb_2()
        .p_3()
        .gap_2()
        .rounded(theme::RADIUS_SM)
        .border_1()
        .border_color(p.border)
        .bg(p.card_bg.opacity(0.9))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_scroll(|_, _, cx| cx.stop_propagation())
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .child(div().text_xs().font_weight(FontWeight::SEMIBOLD).child(t!("İzleyiciler ve eşler")))
                .child(div().flex_1())
                .child(
                    div()
                        .id(("dl-tp-reann", hash_of(&d.gid)))
                        .px_2()
                        .py_1()
                        .rounded(theme::RADIUS_SM)
                        .border_1()
                        .border_color(p.border)
                        .bg(p.hover)
                        .text_xs()
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover))
                        .child(t!("Yeniden duyur"))
                        .on_click(move |_, _, cx| {
                            let g = gid_reann.clone();
                            let m = m_reann.clone();
                            cx.spawn(async move |cx| {
                                let _ = cx.background_executor().spawn(async move { crate::hyperdownload::reannounce(&g) }).await;
                                let _ = cx.update(|cx| {
                                    let _ = m.update(cx, |v, cx| v.refresh_now(cx));
                                });
                            })
                            .detach();
                        }),
                )
                .child(
                    div()
                        .id(("dl-tp-add", hash_of(&d.gid)))
                        .px_2()
                        .py_1()
                        .rounded(theme::RADIUS_SM)
                        .border_1()
                        .border_color(p.border)
                        .bg(p.hover)
                        .text_xs()
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover))
                        .child(t!("İzleyici ekle…"))
                        .on_click(move |_, window, cx| {
                            let g = gid_add.clone();
                            let m = m_add.clone();
                            crate::prompt::show_multiline(
                                t!("İzleyici ekle…"),
                                Some(t!("Her satıra bir izleyici URL'si (http/https/udp):").to_string()),
                                Some((String::new(), "udp://tracker.example.org:6969/announce".to_string())),
                                vec![
                                    crate::prompt::Button::new(t!("Uygula"), crate::prompt::Kind::Primary, move |text, _, cx| {
                                        let urls: Vec<String> = text
                                            .unwrap_or_default()
                                            .lines()
                                            .map(str::trim)
                                            .filter(|l| l.starts_with("http://") || l.starts_with("https://") || l.starts_with("udp://"))
                                            .map(str::to_string)
                                            .collect();
                                        if urls.is_empty() {
                                            return Ok(());
                                        }
                                        let g2 = g.clone();
                                        let m2 = m.clone();
                                        cx.spawn(async move |cx| {
                                            let _ = cx.background_executor().spawn(async move { crate::hyperdownload::add_trackers(&g2, urls) }).await;
                                            let _ = cx.update(|cx| {
                                                let _ = m2.update(cx, |v, cx| v.refresh_now(cx));
                                            });
                                        })
                                        .detach();
                                        Ok(())
                                    }),
                                    crate::prompt::Button::cancel(),
                                ],
                                window,
                                cx,
                            );
                        }),
                ),
        )
        .child(
            v_flex()
                .id(("dl-tp-list", hash_of(&d.gid)))
                .max_h(px(160.))
                .overflow_y_scroll()
                .gap_0p5()
                .when(trackers.is_empty(), |el| el.child(div().text_xs().text_color(p.text_tertiary).child(t!("İzleyici yok."))))
                .children(trackers.into_iter().map(|url| div().text_xs().truncate().text_color(p.text).child(url))),
        )
        .child(div().h(px(1.)).bg(p.divider))
        .child(
            v_flex()
                .id(("dl-tp-peers", hash_of(&d.gid)))
                .max_h(px(140.))
                .overflow_y_scroll()
                .gap_0p5()
                .when(peer_rows.is_empty(), |el| el.child(div().text_xs().text_color(p.text_tertiary).child(t!("Bağlı eş yok."))))
                .children(peer_rows.into_iter().map(|peer| {
                    let amount = |arrow: &str, n: u64| format!("{arrow} {}", rf_core::format::size(n));
                    h_flex()
                        .gap_2()
                        .text_xs()
                        .child(div().w(px(160.)).flex_shrink_0().truncate().text_color(p.text).child(peer.address))
                        .child(div().flex_1().min_w_0().truncate().text_color(p.text_secondary).child(peer.client))
                        .when(peer.downloaded > 0, |el| el.child(div().flex_shrink_0().text_color(p.accent).child(amount("↓", peer.downloaded))))
                        .when(peer.uploaded > 0, |el| el.child(div().flex_shrink_0().text_color(p.text_secondary).child(amount("↑", peer.uploaded))))
                })),
        )
        .into_any_element()
}

/// The tooltip of a finished download's row: where it came from, as the site and a short path. The whole address was shown before,
/// and a signed link (a cloud drive's, a CDN's) is hundreds of characters of numbers and tokens (hyperdownload issue 8).
fn source_tip(source: &str) -> String {
    const MAX: usize = 60;
    let rest = source.split_once("://").map_or(source, |(_, r)| r);
    let rest = rest.split(['?', '#']).next().unwrap_or(rest);
    let (host, path) = rest.split_once('/').map_or((rest, ""), |(h, p)| (h, p));
    let host = host.rsplit('@').next().unwrap_or(host);
    if path.is_empty() {
        return host.to_string();
    }
    let tip = format!("{host}/{path}");
    if tip.chars().count() <= MAX {
        return tip;
    }
    // the site, then the end of the path (the file's own name is there)
    let tail: String = path.chars().rev().take(MAX.saturating_sub(host.chars().count() + 3)).collect::<Vec<_>>().into_iter().rev().collect();
    format!("{host}/…{tail}")
}

/// A download's id in HyperDownload (16 hex digits): what a download taken from the browser kept as its source before it kept the
/// address. Such a row has no tooltip. Pure.
fn is_gid(source: &str) -> bool {
    source.len() == 16 && source.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_same_or_inside(src: &std::path::Path, dest: &std::path::Path) -> bool {
    let norm = |p: &std::path::Path| {
        let s = p.to_string_lossy();
        let s = s.strip_prefix(r"\\?\").unwrap_or(&s);
        s.replace('/', "\\").trim_end_matches('\\').to_ascii_lowercase()
    };
    let s_canon = std::fs::canonicalize(src).unwrap_or_else(|_| src.to_path_buf());
    let d_canon = std::fs::canonicalize(dest).or_else(|_| {
        dest.parent()
            .and_then(|p| std::fs::canonicalize(p).ok())
            .map(|mut p| {
                if let Some(n) = dest.file_name() {
                    p.push(n);
                }
                p
            })
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no parent"))
    }).unwrap_or_else(|_| dest.to_path_buf());
    let s = norm(&s_canon);
    let d = norm(&d_canon);
    d == s || d.starts_with(&format!("{s}\\"))
}

/// Moves one item, keeping its name. The rename is tried a few times first: right after a torrent was taken off, Windows may still
/// hold its files. Another drive goes through the app's own copy, with its progress and Cancel.
fn move_one_item(src: &std::path::Path, dest: &std::path::Path, t: &Arc<rf_win::fileops::Tracker>) -> anyhow::Result<()> {
    anyhow::ensure!(!is_same_or_inside(src, dest), "cannot move a folder into itself");
    anyhow::ensure!(std::fs::symlink_metadata(dest).is_err(), "{}: {}", dest.display(), t!("zaten var"));
    let folder = dest.parent().ok_or_else(|| anyhow::anyhow!("no folder"))?;
    std::fs::create_dir_all(folder)?;
    for attempt in 0..4u64 {
        match std::fs::rename(src, dest) {
            Ok(()) => return Ok(()),
            Err(e) if attempt < 3 && matches!(e.raw_os_error(), Some(5 | 32)) => std::thread::sleep(Duration::from_millis(50 * (attempt + 1))),
            Err(_) => break,
        }
    }
    let whole = rf_win::fileops::transfer_tracked(rf_win::fileops::Transfer::Move, &[src.to_path_buf()], folder, t.clone())?;
    anyhow::ensure!(whole && std::fs::symlink_metadata(src).is_err(), "{}: {}", src.display(), t!("taşınamadı"));
    Ok(())
}

/// What it takes to go on seeding a torrent after it was taken off hyperdownload's list.
struct Reseed {
    /// The `.torrent` hyperdownload kept: with it nothing has to be asked of other peers first, as a magnet link would.
    torrent: Option<Vec<u8>>,
    trackers: Option<Value>,
}

impl Reseed {
    fn of(ss: &StopSeedInfo) -> Reseed {
        let kept = crate::hyperdownload::data_dir().filter(|_| !ss.hash.is_empty()).map(|d| d.join("torrent").join("session").join(format!("{}.torrent", ss.hash)));
        let own = (!crate::hyperdownload::is_link(&ss.source) && !ss.source.is_empty()).then(|| PathBuf::from(&ss.source));
        Reseed {
            torrent: [kept, own].into_iter().flatten().find_map(|p| std::fs::read(p).ok()),
            trackers: ss.rpc.call("hd.trackers", vec![json!(ss.gid)]).ok().filter(|t| t.as_array().is_some_and(|a| !a.is_empty())),
        }
    }

    /// Adds it again for the files in `dir`: they are checked, and it seeds from there. Its new GID.
    fn start(&self, ss: &StopSeedInfo, dir: &std::path::Path) -> Result<String, String> {
        let mut options = crate::hyperdownload::torrent_dir_options(dir, &ss.torrent_name, ss.file_count);
        options["hd-ask-files"] = json!("false");
        if let Some(files) = ss.selected_files.as_ref().filter(|f| !f.is_empty()) {
            options["select-file"] = json!(files.iter().map(|i| (i + 1).to_string()).collect::<Vec<_>>().join(","));
        }
        let added = match &self.torrent {
            Some(bytes) => ss.rpc.call("aria2.addTorrent", vec![json!(crate::hyperdownload::base64(bytes)), json!([]), options])?,
            None if crate::hyperdownload::is_link(&ss.source) => ss.rpc.call("aria2.addUri", vec![json!([ss.source]), options])?,
            None => return Err("its .torrent is gone".into()),
        };
        let gid = added.as_str().unwrap_or_default().to_string();
        if let Some(trackers) = &self.trackers {
            // (they can be added once it has become a torrent)
            for _ in 0..50 {
                if ss.rpc.call("hd.addTrackers", vec![json!(gid), trackers.clone()]).is_ok() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }
        Ok(gid)
    }
}

struct StopSeedInfo {
    rpc: Rpc,
    gid: String,
    hash: String,
    name: String,
    size: u64,
    source: String,
    selected_files: Option<Vec<usize>>,
    /// Where its files lie now, by their paths in the torrent.
    dir: PathBuf,
    torrent_name: String,
    /// Files in the torrent, those that were not chosen included.
    file_count: usize,
}

/// Where the files `srcs` of the torrent `name` (it has `count`, and lies in `dir`) go when it is moved to `dest`: each move, and the folder the torrent then lies in. Every file
/// keeps its place in the torrent, and a folder with the torrent's name goes along: hyperdownload looks for the files there, and
/// downloads again what it does not find.
fn torrent_moves(srcs: &[PathBuf], dir: &std::path::Path, name: &str, count: usize, dest: &std::path::Path) -> Option<(Vec<(PathBuf, PathBuf)>, PathBuf)> {
    if let [whole] = srcs
        && whole == dir
    {
        let to = dest.join(whole.file_name()?);
        return Some((vec![(whole.clone(), to.clone())], to));
    }
    let own_folder = count > 1 && dir.file_name().is_some_and(|n| n == name);
    let root = if own_folder { dest.join(name) } else { dest.to_path_buf() };
    let moves = srcs.iter().map(|s| Some((s.clone(), root.join(s.strip_prefix(dir).ok()?)))).collect::<Option<Vec<_>>>()?;
    Some((moves, root))
}

/// Moves one or more files/folders to a user-picked destination folder through the Status Center.
/// When `stop_seed` is provided, stops seeding and waits until handles release, preserves relative subpaths
/// for flat multi-file torrents, relocates/records history & category once, and resumes seeding from the new folder.
fn move_paths_to_folder(srcs: Vec<PathBuf>, stop_seed: Option<StopSeedInfo>, cx: &mut App) {
    let (tx, rx) = futures::channel::oneshot::channel::<Option<PathBuf>>();
    rf_win::sta::run(move |owner| {
        let _ = tx.send(rf_win::dialogs::pick(owner, t!("Şuraya taşı…"), rf_win::dialogs::Pick::Folder));
    });
    cx.spawn(async move |cx| {
        let Ok(Some(dest_dir)) = rx.await else { return };
        let title = format!(
            "{} {}",
            t!("Taşınıyor:"),
            stop_seed
                .as_ref()
                .map(|s| s.name.clone())
                .or_else(|| srcs.first().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()))
                .unwrap_or_default()
        );
        let _ = cx.update(|cx| {
            crate::status_center::start_with_id(
                cx,
                title,
                move |t: Arc<rf_win::fileops::Tracker>| {
                    let srcs: Vec<PathBuf> = srcs.into_iter().filter(|src| src.exists()).collect();
                    let plain = || srcs.iter().map(|s| Some((s.clone(), dest_dir.join(s.file_name()?)))).collect::<Option<Vec<_>>>();
                    let (candidates, new_dir) = match &stop_seed {
                        Some(ss) => torrent_moves(&srcs, &ss.dir, &ss.torrent_name, ss.file_count, &dest_dir),
                        None => plain().map(|moves| (moves, dest_dir.clone())),
                    }
                    .unwrap_or_default();
                    if candidates.is_empty() {
                        return Ok(false);
                    }
                    // Looked at before anything is moved. (A torrent went on without the file whose name was taken, and then wrote over
                    // the other file of that name.)
                    if let Some((_, taken)) = candidates.iter().find(|(_, dest)| std::fs::symlink_metadata(dest).is_ok()) {
                        anyhow::bail!("{}: {}", taken.display(), t!("zaten var"));
                    }
                    let cat_store = crate::hd_categories::load();
                    let total_items = candidates.len() as u32;
                    let Some(ss) = stop_seed else {
                        for (idx, (src, dest)) in candidates.into_iter().enumerate() {
                            if t.cancel.load(std::sync::atomic::Ordering::Relaxed) {
                                return Ok(false);
                            }
                            move_one_item(&src, &dest, &t)?;
                            let prev_cat = cat_store.for_path(&src).map(|c| c.id.clone());
                            if let Some(ref cid) = prev_cat {
                                crate::hd_categories::assign_path(&dest, Some(cid));
                                crate::hd_categories::assign_path(&src, None);
                            }
                            hd_history::relocate(&src, dest);
                            (t.on_progress)(total_items, idx as u32 + 1, None);
                        }
                        return Ok(true);
                    };
                    let seed_cat = crate::hd_categories::for_gid(&ss.gid)
                        .or_else(|| candidates.first().and_then(|(s, _)| cat_store.for_path(s).map(|c| c.id.clone())));
                    let reseed = Reseed::of(&ss);
                    ss.rpc.call("aria2.remove", vec![json!(&ss.gid)]).map_err(anyhow::Error::msg)?;
                    // (until it is off the list it holds its files)
                    let until = std::time::Instant::now() + Duration::from_millis(1500);
                    while std::time::Instant::now() < until && ss.rpc.call("aria2.tellStatus", vec![json!(&ss.gid)]).is_ok() {
                        std::thread::sleep(Duration::from_millis(60));
                    }
                    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
                    let mut trouble = None;
                    for (idx, (src, dest)) in candidates.into_iter().enumerate() {
                        if t.cancel.load(std::sync::atomic::Ordering::Relaxed) {
                            trouble = Some(None);
                            break;
                        }
                        if let Err(e) = move_one_item(&src, &dest, &t) {
                            trouble = Some((!t.cancel.load(std::sync::atomic::Ordering::Relaxed)).then_some(e));
                            break;
                        }
                        moved.push((src, dest));
                        (t.on_progress)(total_items, idx as u32 + 1, None);
                    }
                    let assign = |gid: Result<String, String>| match gid {
                        Ok(gid) if !gid.is_empty() => {
                            if let Some(ref cid) = seed_cat {
                                crate::hd_categories::assign_gid(&gid, Some(cid));
                            }
                        }
                        Ok(_) => {}
                        Err(e) => log::warn!("the moved torrent does not seed again: {e}"),
                    };
                    // Cancelled, or a file could not be moved: everything goes back to where it was, and it seeds from there again.
                    // It was off hyperdownload's list for good before.
                    if let Some(error) = trouble {
                        let back = Arc::new(rf_win::fileops::Tracker::new(Box::new(|_, _, _| {}), Arc::new(std::sync::atomic::AtomicBool::new(false))));
                        for (src, dest) in moved.into_iter().rev() {
                            if let Err(e) = move_one_item(&dest, &src, &back) {
                                log::warn!("{}: {e:#}", dest.display());
                            }
                        }
                        assign(reseed.start(&ss, &ss.dir));
                        return match error {
                            Some(e) => Err(e),
                            None => Ok(false),
                        };
                    }
                    let Some((primary_src, primary_dest)) = moved.into_iter().next() else { return Ok(false) };
                    let _ = crate::hd_categories::carry_gid_to_path(&ss.gid, &primary_dest);
                    if primary_src != primary_dest {
                        crate::hd_categories::assign_path(&primary_src, None);
                    }
                    hd_history::relocate(&primary_src, primary_dest.clone());
                    hd_history::record_if_absent(Entry {
                        name: ss.name.clone(),
                        path: primary_dest.clone(),
                        size: ss.size,
                        source: ss.source.clone(),
                        torrent: true,
                        finished_ms: hd_history::now_ms(),
                        category: seed_cat.clone(),
                    });
                    // (its own folder is empty now, unless something else lies in it: that is not removed)
                    if new_dir != dest_dir {
                        let _ = std::fs::remove_dir(&ss.dir);
                    }
                    assign(reseed.start(&ss, &new_dir));
                    Ok(true)
                },
                None,
            );
        });
    })
    .detach();
}

/// `there`: any of the selected files is still on the disk, as last looked at in the background (a sleeping drive held the window up).
fn show_done_menu(
    e: Entry,
    selected_paths: Vec<PathBuf>,
    there: bool,
    categories: Vec<crate::hd_categories::Category>,
    cached_cat: Option<String>,
    me_ctx: WeakEntity<DownloadsView>,
    pos: Point<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    use crate::fluent_menu::{Item, Menu, MenuIcon};
    let icon = |l: L| MenuIcon::Lucide(l);
    let mut items: Vec<Item> = Vec::new();
    let multi = selected_paths.len() > 1;
    let target_paths = if selected_paths.is_empty() { vec![e.path.clone()] } else { selected_paths };
    if !multi && there {
        let (p_open, web) = (e.path.clone(), !e.torrent);
        items.push(Item::action(t!("Dosyayı aç"), icon(L::ExternalLink), move |_, cx| {
            open_finished(p_open.clone(), web, cx);
        }));
        let p_show = e.path.clone();
        items.push(Item::action(t!("Klasörde göster"), icon(L::FolderOpen), move |window, cx| {
            let (from, file) = (window.window_handle(), p_show.clone());
            cx.defer(move |cx| crate::workspace::show_in_folder_from(from, &file, cx));
        }));
    }
    if there {
        let move_list = target_paths.clone();
        let entry_for_seed = e.clone();
        let me_mv = me_ctx.clone();
        items.push(Item::action(t!("Şuraya taşı…"), icon(L::FolderInput), move |_, cx| {
            // If moving a single torrent item from Downloaded that is actively seeding, delegate to `move_seeding_to_folder`
            // so selected files, base_dir, and wrapped-root handling are preserved accurately.
            if move_list.len() == 1
                && entry_for_seed.torrent
                && let Ok(Some(d)) = me_mv.update(cx, |v, cx| {
                    let found = v
                        .live
                        .as_deref()?
                        .iter()
                        .find(|d| d.seeding && ((!entry_for_seed.source.is_empty() && d.url == entry_for_seed.source) || d.name == entry_for_seed.name))?
                        .clone();
                    v.move_seeding_to_folder(found.clone(), cx);
                    Some(found)
                })
            {
                let _ = d;
            } else {
                move_paths_to_folder(move_list.clone(), None, cx);
            }
        }));
    }
    if !multi && there && !e.torrent {
        let p_hash = e.path.clone();
        let h_name = e.name.clone();
        items.push(Item::action(t!("SHA-256 kopyala"), icon(L::Copy), move |_, cx| {
            let path = p_hash.clone();
            let digest_slot = Arc::new(std::sync::Mutex::new(None::<String>));
            let digest_done = digest_slot.clone();
            crate::status_center::start_with_id(
                cx,
                format!("SHA-256: {h_name}"),
                move |t: Arc<rf_win::fileops::Tracker>| {
                    use sha2::{Digest, Sha256};
                    use std::io::Read;
                    let meta = std::fs::metadata(&path)?;
                    if !meta.is_file() {
                        return Ok(false);
                    }
                    let total = meta.len();
                    let mut f = std::fs::File::open(&path)?;
                    let mut hasher = Sha256::new();
                    let mut buf = vec![0u8; 256 * 1024];
                    let mut done = 0u64;
                    let mut last_prog = std::time::Instant::now();
                    loop {
                        if t.cancel.load(std::sync::atomic::Ordering::Relaxed) {
                            return Ok(false);
                        }
                        let n = f.read(&mut buf)?;
                        if n == 0 {
                            break;
                        }
                        hasher.update(&buf[..n]);
                        done += n as u64;
                        t.bytes.set(done, total);
                        if total > 0 && last_prog.elapsed() >= Duration::from_millis(100) {
                            let pct = ((u128::from(done.min(total)) * 1000) / u128::from(total)) as u32;
                            (t.on_progress)(1000, pct, None);
                            last_prog = std::time::Instant::now();
                        }
                    }
                    (t.on_progress)(1000, 1000, None);
                    let digest = hasher.finalize();
                    let mut out = String::with_capacity(64);
                    for b in digest {
                        use std::fmt::Write;
                        let _ = write!(&mut out, "{b:02x}");
                    }
                    *digest_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(out);
                    Ok(true)
                },
                Some(Box::new(move |ok, cx| {
                    if ok && let Some(hex) = digest_done.lock().unwrap_or_else(|e| e.into_inner()).take() {
                        cx.write_to_clipboard(ClipboardItem::new_string(hex));
                    }
                })),
            );
        }));
    }
    if !multi && e.torrent && there && !e.source.is_empty() {
        let src = e.source.clone();
        // Always use the parent directory so wrapped folder torrents (`Downloads\Show`) resume in `Downloads`
        // instead of re-downloading into `Downloads\Show\Show`.
        let dir = e.path.parent().map(PathBuf::from).unwrap_or_default();
        let kept = e.path.clone();
        let cat = cached_cat.clone();
        items.push(Item::action(t!("Paylaşımı sürdür"), icon(L::Upload), move |_, cx| {
            let d = if dir.as_os_str().is_empty() {
                crate::hyperdownload::download_folder(cx.global::<crate::settings::Settings>()).unwrap_or_default()
            } else {
                dir.clone()
            };
            crate::hyperdownload::resume_seeding(src.clone(), kept.clone(), d, cat.clone(), cx);
        }));
    }
    let has_url = !multi && !e.source.is_empty() && !is_gid(&e.source) && crate::hyperdownload::is_link(&e.source);
    if has_url {
        let u_copy = e.source.clone();
        items.push(Item::action(t!("Bağlantıyı kopyala"), icon(L::Copy), move |_, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(u_copy.clone()));
        }));
        let u_dl = e.source.clone();
        let fallback_dir = e.path.parent().map(PathBuf::from);
        let cat_dl = cached_cat.clone();
        items.push(Item::action(t!("Tekrar indir"), icon(L::Download), move |_, cx| {
            let dir = fallback_dir.clone().or_else(|| crate::hyperdownload::download_folder(cx.global::<crate::settings::Settings>())).unwrap_or_default();
            crate::hyperdownload::download_checked_with_category(u_dl.clone(), None, cat_dl.clone(), dir, cx);
        }));
    }
    if !categories.is_empty() {
        items.push(Item::Separator);
        let mut cat_items: Vec<Item> = Vec::new();
        for cat in &categories {
            let paths_cat = target_paths.clone();
            let cid = cat.id.clone();
            let dot = MenuIcon::Dot(crate::hd_categories::color_hsla(cat.color));
            cat_items.push(Item::action(cat.name.clone(), dot, move |_, cx| {
                let paths = paths_cat.clone();
                let cid = cid.clone();
                cx.background_executor()
                    .spawn(async move {
                        crate::hd_categories::assign_paths(&paths, Some(&cid));
                        hd_history::set_category_many(&paths, Some(cid));
                    })
                    .detach();
            }));
        }
        if multi || cached_cat.is_some() {
            cat_items.push(Item::Separator);
            let paths_clear = target_paths.clone();
            cat_items.push(Item::action(t!("Kategoriyi kaldır"), icon(L::X), move |_, cx| {
                let paths = paths_clear.clone();
                cx.background_executor()
                    .spawn(async move {
                        crate::hd_categories::assign_paths(&paths, None);
                        hd_history::set_category_many(&paths, None);
                    })
                    .detach();
            }));
        }
        items.push(Item::sub(t!("Kategori"), icon(L::Tag), cat_items));
        if !multi
            && let Some(domain) = crate::hd_categories::extract_site_domain(&e.source)
        {
            let mut site_items: Vec<Item> = Vec::new();
            for cat in &categories {
                let cid = cat.id.clone();
                let dom = domain.clone();
                let dot = MenuIcon::Dot(crate::hd_categories::color_hsla(cat.color));
                site_items.push(Item::action(cat.name.clone(), dot, move |_, cx| {
                    let cid = cid.clone();
                    let dom = dom.clone();
                    cx.background_executor()
                        .spawn(async move {
                            crate::hd_categories::add_url_rule(&cid, &dom);
                        })
                        .detach();
                }));
            }
            let label = t!("Siteyi kategoriye ekle ({domain})").replace("{domain}", &domain);
            items.push(Item::sub(label, icon(L::Globe), site_items));
        }
    }
    if !items.is_empty() {
        items.push(Item::Separator);
    }
    if there {
        let del_list = target_paths.clone();
        let me_del = me_ctx.clone();
        items.push(Item::action(t!("Geri dönüşüm kutusuna taşı"), icon(L::Trash), move |window, cx| {
            let _ = me_del.update(cx, |v, cx| v.delete_done(del_list.clone(), false, window, cx));
        }));
    }
    let forget_list = target_paths;
    items.push(Item::action(t!("Listeden kaldır"), icon(L::X), move |_, cx| {
        let list = forget_list.clone();
        cx.background_executor().spawn(async move { hd_history::forget_many(&list) }).detach();
    }));
    crate::fluent_menu::show(Menu { quick: Vec::new(), items }, pos, window, cx);
}

#[allow(clippy::too_many_arguments)]
fn done_row(
    i: usize,
    e: &Entry,
    there: bool,
    selected: bool,
    cat: Option<&crate::hd_categories::Category>,
    p: &Palette,
    me: WeakEntity<DownloadsView>,
) -> AnyElement {
    let (open, web, show, forget, ctx_entry) = (e.path.clone(), !e.torrent, e.path.clone(), e.path.clone(), e.clone());
    let (p_sel, p_drag, p_ctx) = (e.path.clone(), e.path.clone(), e.path.clone());
    let (m_sel, m_drag, m_ctx) = (me.clone(), me.clone(), me);
    let when = format::datetime(e.finished_ms);
    h_flex()
        .id(("dl-done", i))
        .h(px(44.))
        .px_2()
        .gap_3()
        .items_center()
        .rounded(theme::RADIUS_SM)
        .cursor_pointer()
        .when(selected, |el| el.bg(p.accent.opacity(0.14)))
        .hover(|s| s.bg(if selected { p.accent.opacity(0.20) } else { p.hover }))
        .on_mouse_down(MouseButton::Left, move |ev: &MouseDownEvent, window, cx| {
            cx.stop_propagation();
            let _ = m_sel.update(cx, |v, cx| v.select_done_row(p_sel.clone(), ev.modifiers.control, ev.modifiers.shift, window, cx));
        })
        .on_mouse_move(move |ev: &MouseMoveEvent, _, cx| {
            if ev.pressed_button == Some(MouseButton::Left) {
                let _ = m_drag.update(cx, |v, cx| v.drag_select_done_to(p_drag.clone(), cx));
            }
        })
        .on_mouse_down(MouseButton::Right, move |ev: &MouseDownEvent, window, cx| {
            cx.stop_propagation();
            let (sel_paths, any_there, cats_menu, cached_cat) = m_ctx
                .update(cx, |v, cx| {
                    if !v.selected_done.contains(&p_ctx) {
                        v.selected.clear();
                        v.anchor = None;
                        v.selected_done.clear();
                        v.selected_done.insert(p_ctx.clone());
                        v.anchor_done = Some(p_ctx.clone());
                        cx.notify();
                    }
                    let paths = v.visible_done_paths().into_iter().filter(|p| v.selected_done.contains(p)).collect::<Vec<_>>();
                    let cat = ctx_entry.category.clone().or_else(|| v.cat_store.for_path(&p_ctx).map(|c| c.id.clone()));
                    let any_there = paths.iter().any(|p| v.is_there(p));
                    (paths, any_there, v.cat_store.categories.clone(), cat)
                })
                .unwrap_or_else(|_| (vec![p_ctx.clone()], there, Vec::new(), None));
            show_done_menu(ctx_entry.clone(), sel_paths, any_there, cats_menu, cached_cat, m_ctx.clone(), ev.position, window, cx);
        })
        .when(there, |d| d.on_click(move |ev, _, cx| {
            if ev.click_count() >= 2 {
                open_finished(open.clone(), web, cx);
            }
        }))
        .child(div().size(px(32.)).flex_shrink_0().flex().items_center().justify_center().rounded(px(8.)).bg(p.card_bg).child(Icon::new(if e.torrent { L::FolderDown } else { L::FileCheck }).size(px(16.)).text_color(if there { p.accent } else { p.text_tertiary })))
        // where it came from is the name's tooltip, not the row's: the row stays hovered over its buttons, and its tooltip came up
        // there before theirs (hyperdownload issue 8)
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .gap_2()
                .items_center()
                .child(
                    div()
                        .id(("dl-name", i))
                        .min_w_0()
                        .truncate()
                        .text_sm()
                        .when(!there, |d| d.text_color(p.text_tertiary).line_through())
                        .when(!e.source.is_empty() && !is_gid(&e.source), |d| {
                            let src: SharedString = source_tip(&e.source).into();
                            d.tooltip(move |_, cx| rf_ui::tooltip::text(&src, cx))
                        })
                        .child(e.name.clone()),
                )
                .children(cat.map(category_badge))
                .when(!there, |d| d.child(div().flex_shrink_0().text_xs().text_color(p.text_tertiary).child(t!("Silinmiş")))),
        )
        .child(col(72., entry_file_type(e), p.text_tertiary))
        .child(col(90., format::size(e.size), p.text_secondary))
        .child(col(130., when, p.text_tertiary))
        .child(
            h_flex()
                .w(px(60.))
                .flex_shrink_0()
                .justify_end()
                .gap_1()
                .when(there, |d| {
                    d.child(icon_button(("dl-show", i), L::FolderOpen, t!("Klasörde göster"), p).on_click(move |_, window, cx| {
                        // (after this window's own update is over: see `show_in_folder_from`)
                        let (from, file) = (window.window_handle(), show.clone());
                        cx.defer(move |cx| crate::workspace::show_in_folder_from(from, &file, cx));
                    }))
                })
                .child(icon_button(("dl-forget", i), L::X, t!("Listeden kaldır"), p).on_click(move |_, _, cx| {
                    let f = forget.clone();
                    cx.background_executor().spawn(async move { hd_history::forget(&f) }).detach();
                })),
        )
        .into_any_element()
}

fn hash_of(s: &str) -> usize {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish() as usize
}

// ---------------------------------------------------------------------------------------------
// The window of its own
// ---------------------------------------------------------------------------------------------

static DOWNLOADS_WINDOW_OPEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

struct DownloadsWindow {
    view: Entity<DownloadsView>,
    /// The window's material and HyperGlass (it opens on Mica and turns see-through once the engine runs), in the look chosen for it.
    frame: crate::hd_look::Frame,
}

impl Drop for DownloadsWindow {
    fn drop(&mut self) {
        DOWNLOADS_WINDOW_OPEN.store(false, std::sync::atomic::Ordering::Release);
    }
}

impl Render for DownloadsWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // (follows the setting both ways: glass when it is Glass, its Mica back when it is not or the engine gives up)
        let p = self.frame.follow(window, cx, |w: &mut DownloadsWindow| &mut w.frame.glass);
        v_flex()
            .relative()
            .size_full()
            .children(rf_ui::wheel_pan::in_window(window, cx))
            // (without a material behind it the content's thin wash lies on the window's own ground, issue 6397)
            .bg(if p.window_bg.a >= 1.0 { p.window_bg.blend(p.content_bg) } else { p.content_bg })
            .child(
                p.title_bar(
                    theme::TITLEBAR_H,
                    h_flex().gap_2().items_center().text_xs().text_color(p.text_secondary).child("hyperdownload").into_any_element(),
                ),
            )
            .child(div().flex_1().min_h_0().child(self.view.clone()))
            // (issue 2371: Add link asks through the prompt dialog and this window must paint it or the click shows nothing)
            .children(crate::prompt::current(window, cx))
    }
}

/// Opens a finished download: a web video in DirectLook when hyperdownload is told so ("hd-directlook"), else with its program.
fn open_finished(file: PathBuf, web: bool, cx: &mut App) {
    if !web || !rf_convert::is_video(&rf_convert::ext_of(&file)) {
        return crate::folder_view::open_in_background(file, cx);
    }
    cx.spawn(async move |cx| {
        let look = cx
            .background_executor()
            .spawn(async {
                crate::hyperdownload::look_at_watching(crate::hyperdownload::running().as_ref());
                crate::hyperdownload::watching().directlook
            })
            .await;
        cx.update(|cx| {
            if look {
                crate::look::ipc::send(crate::look::ipc::Msg::Show(file, crate::look::ShowOpts::default()), true);
            } else {
                crate::folder_view::open_in_background(file, cx);
            }
        });
    })
    .detach();
}

/// This page is the downloads window from now on, and it opens.
pub fn switch_to_page(cx: &mut App) {
    if !cx.global::<crate::settings::Settings>().hd_downloads_in_tab {
        crate::settings::update(cx, |s| s.hd_downloads_in_tab = true);
    }
    open_window(cx);
}

/// Opens hyperdownload's own window, the one with the sidebar, in place of this one. Whether it is there to open.
pub fn open_sidebar_window(cx: &mut App) -> bool {
    if !crate::hyperdownload::open_window(Vec::new(), cx) {
        return false;
    }
    if let Some(h) = cx.try_global::<OpenWindow>().and_then(|w| w.0) {
        cx.set_global(OpenWindow(None));
        let _ = h.update(cx, |_, window, _| window.remove_window());
    }
    true
}

/// HyperDownload's own window (the page's button); one at a time: a second ask brings the first forward.
pub fn open_window(cx: &mut App) {
    if let Some(h) = cx.try_global::<OpenWindow>().and_then(|w| w.0)
        && h.update(cx, |w, window, _| {
            let hwnd = crate::look::window::hwnd_of(window);
            rf_win::window::reveal_workspace(hwnd);
            if hwnd == 0 || rf_win::switcher::activate::activate(&mut rf_win::switcher::activate::Win32Ops, hwnd) == rf_win::switcher::activate::Outcome::Gone {
                window.activate_window();
            }
            w.frame.glass.notify_shown();
        })
        .is_ok()
    {
        return;
    }
    let bounds = WindowBounds::centered(None, size(px(820.), px(600.)), cx);
    let options = WindowOptions {
        window_bounds: Some(bounds),
        window_min_size: Some(size(px(560.), px(360.))),
        window_background: crate::theme::cleartype_material(WindowBackgroundAppearance::MicaBackdrop),
        ..rf_ui::title_bar::window_options()
    };
    // (the window opens through a task, a tick later: a second ask in between must not make a second window)
    static OPENING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if OPENING.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return;
    }
    let opened = cx.open_window(options, |window, cx| {
        window.set_window_title("hyperdownload");
        // it often lies over a main window: with glass behind it, the glass must not bend its picture
        crate::glass::keep_out_of_capture(crate::look::window::hwnd_of(window));
        window.on_window_should_close(cx, |_, cx| {
            cx.set_global(OpenWindow(None));
            cx.defer(|cx| crate::last_window::settle(cx, false));
            true
        });
        let view = cx.new(|cx| DownloadsView::new(true, cx));
        DOWNLOADS_WINDOW_OPEN.store(true, std::sync::atomic::Ordering::Release);
        let frame = crate::hd_look::Frame::new(window, cx);
        cx.new(|_| DownloadsWindow { view, frame })
    });
    cx.spawn(async move |cx| {
        let result = opened.await;
        OPENING.store(false, std::sync::atomic::Ordering::Release);
        match result {
            Ok(h) => {
                let _ = cx.update(|cx| {
                    let _ = h.update(cx, |_, window, _| {
                        let hwnd = crate::look::window::hwnd_of(window);
                        rf_win::window::reveal_workspace(hwnd);
                        if hwnd == 0 || rf_win::switcher::activate::activate(&mut rf_win::switcher::activate::Win32Ops, hwnd) == rf_win::switcher::activate::Outcome::Gone {
                            window.activate_window();
                        }
                    });
                    cx.set_global(OpenWindow(Some(h)));
                });
            }
            Err(e) => log::warn!("downloads window: {e:#}"),
        }
    })
    .detach();
}

/// Formats a speed limit (KB/s) for the header badge: switches to MB/s at `>= 1000 KB/s`
/// with one decimal place when fractional (e.g. `1100` -> `"1.1 MB/s"`, `4200` -> `"4.2 MB/s"`, `1000` -> `"1 MB/s"`).
pub(crate) fn format_limit_kbps(kbps: u64) -> String {
    if kbps >= 1000 {
        let rounded = ((kbps as f64 / 1000.0) * 10.0).round() / 10.0;
        if (rounded - rounded.trunc()).abs() < 1e-9 {
            format!("{} MB/s", rounded as u64)
        } else {
            format!("{rounded:.1} MB/s")
        }
    } else {
        format!("{kbps} KB/s")
    }
}

pub(crate) fn window_open(cx: &App) -> bool {
    if !DOWNLOADS_WINDOW_OPEN.load(std::sync::atomic::Ordering::Acquire) {
        return false;
    }
    cx.try_global::<OpenWindow>()
        .and_then(|w| w.0)
        .is_some_and(|h| cx.windows().iter().any(|w| *w == AnyWindowHandle::from(h)))
}

struct OpenWindow(Option<WindowHandle<DownloadsWindow>>);
impl Global for OpenWindow {}

#[cfg(test)]
mod tests {
    // (not `super::*`: the toolkit's glob import brings a `test` attribute of its own)
    use super::{Live, PeerRow, QueueState, QueueWatch, live_of, peer_row, source_tip, torrent_moves};
    use serde_json::json;
    use std::path::{Path, PathBuf};

    #[test]
    fn a_moved_torrent_is_found_where_it_was_moved_to() {
        let dest = Path::new(r"E:\New");
        let moved = |srcs: &[&str], dir: &str, count| {
            let srcs: Vec<PathBuf> = srcs.iter().map(PathBuf::from).collect();
            let (moves, root) = torrent_moves(&srcs, Path::new(dir), "Show", count, dest).unwrap();
            // hyperdownload looks for each file at its old place in the torrent, below the new folder
            for (src, to) in &moves {
                assert_eq!(src.strip_prefix(dir).ok().filter(|r| !r.as_os_str().is_empty()).map_or(root.clone(), |r| root.join(r)), *to);
            }
            (moves[0].1.display().to_string(), crate::hyperdownload::torrent_dir_options(&root, "Show", count))
        };
        let adds_name = json!({ "dir": r"E:\New" });
        let itself = |dir: &str| json!({ "dir": dir, "hd-own-folder": "false" });
        // its own folder, and one file chosen of several in it
        assert_eq!(moved(&[r"D:\Show"], r"D:\Show", 3), (r"E:\New\Show".into(), adds_name.clone()));
        assert_eq!(moved(&[r"D:\Show\s1\a.mkv"], r"D:\Show", 3), (r"E:\New\Show\s1\a.mkv".into(), adds_name.clone()));
        // a folder the user named, files that lie loose, and a torrent of one file
        assert_eq!(moved(&[r"D:\Mine"], r"D:\Mine", 3), (r"E:\New\Mine".into(), itself(r"E:\New\Mine")));
        assert_eq!(moved(&[r"D:\a.mkv", r"D:\b\c.mkv"], r"D:\", 3), (r"E:\New\a.mkv".into(), itself(r"E:\New")));
        assert_eq!(moved(&[r"D:\a.mkv"], r"D:\", 1), (r"E:\New\a.mkv".into(), adds_name));
    }

    #[test]
    fn a_paused_or_failed_queue_has_not_finished() {
        let row = |gid: &str, status: &str, seeding: bool| Live { gid: gid.into(), status: status.into(), seeding, ..Default::default() };
        let none = std::collections::HashSet::new();
        let mut q = QueueWatch::default();
        assert_eq!(q.look(&[row("old", "paused", false)], &none), QueueState::Idle, "nothing ran");
        assert_eq!(q.look(&[row("a", "active", false), row("b", "waiting", false), row("old", "paused", false)], &none), QueueState::Running);
        assert_eq!(q.look(&[row("a", "paused", false), row("b", "paused", false)], &none), QueueState::Held, "all paused by hand");
        assert_eq!(q.look(&[row("a", "active", false), row("b", "paused", false)], &none), QueueState::Running);
        assert_eq!(q.look(&[row("b", "paused", false)], &none), QueueState::Held);
        assert_eq!(q.look(&[row("b", "active", false)], &none), QueueState::Running);
        assert_eq!(q.look(&[row("b", "active", true), row("old", "paused", false)], &none), QueueState::Finished, "it seeds; the old one never ran");

        // all of them failed: no reason to turn the computer off; some did: the rest is done
        let mut q = QueueWatch::default();
        q.look(&[row("a", "active", false), row("b", "active", false)], &none);
        let mut left = q.left(&[]);
        left.sort();
        assert_eq!(left, ["a", "b"]);
        assert_eq!(q.look(&[], &left.iter().cloned().collect()), QueueState::Held);
        assert_eq!(q.look(&[], &["a".to_string()].into()), QueueState::Finished);

        // paused, then taken off the list: given up
        let mut q = QueueWatch::default();
        q.look(&[row("a", "active", false)], &none);
        q.look(&[row("a", "paused", false)], &none);
        assert_eq!(q.look(&[], &none), QueueState::Idle);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn the_free_space_is_that_of_the_folders_disk() {
        let root = super::volume_root(&std::env::temp_dir());
        assert!(rf_win::volume::volume_info(&root).unwrap().free > 0);
    }

    #[test]
    fn format_limit_kbps_switches_to_mb_with_one_decimal() {
        assert_eq!(super::format_limit_kbps(500), "500 KB/s");
        assert_eq!(super::format_limit_kbps(999), "999 KB/s");
        assert_eq!(super::format_limit_kbps(1000), "1 MB/s");
        assert_eq!(super::format_limit_kbps(1100), "1.1 MB/s");
        assert_eq!(super::format_limit_kbps(2000), "2 MB/s");
        assert_eq!(super::format_limit_kbps(4200), "4.2 MB/s");
        assert_eq!(super::format_limit_kbps(7400), "7.4 MB/s");
    }

    #[test]
    fn a_status_becomes_a_row() {
        let v = json!({ "gid": "00000000000000a1", "status": "active", "totalLength": "1000", "completedLength": "400", "downloadSpeed": "100",
                        "connections": "8", "files": [{ "path": "C:\\d\\ubuntu.iso" }], "hdKind": "http",
                        "hdSegments": [[0, 500, 300, true], [500, 1000, 100, false]] });
        let l = live_of(&v);
        assert_eq!(l.name, "ubuntu.iso");
        assert_eq!((l.total, l.done, l.speed, l.links), (1000, 400, 100, 8));
        assert_eq!(l.segments, vec![(0, 500, 300, true), (500, 1000, 100, false)]);
        assert_eq!(l.eta, Some(6));
        let t = live_of(&json!({ "gid": "x", "status": "paused", "hdKind": "torrent", "hdTitle": "Film (2026)", "bittorrent": { "info": { "name": "Film.2026.1080p" } }, "hdEta": 40 }));
        assert!(t.torrent);
        assert!(!t.searching);
        assert_eq!(t.name, "Film (2026)");
        assert_eq!(t.eta, Some(40));
    }

    /// A magnet still asking its peers for the file list is shown as searching; one waiting for the user's choice, or failed, is not.
    /// A finished torrent that seeds is told apart by its flag, so the list can move it to Finished.
    #[test]
    fn a_seeding_torrent_is_marked_and_counts_its_upload() {
        let v = json!({ "gid": "x", "status": "active", "totalLength": "140", "completedLength": "140", "uploadLength": "70", "hdKind": "torrent", "hdSeeding": true, "connections": "0" });
        let l = live_of(&v);
        assert!(l.seeding && l.torrent && !l.seed_paused);
        assert_eq!((l.total, l.done, l.uploaded), (140, 140, 70));
        let vp = json!({ "gid": "x", "status": "complete", "totalLength": "140", "completedLength": "140", "hdKind": "torrent", "hdSeeding": true, "hdSeedPaused": true });
        let lp = live_of(&vp);
        assert!(lp.seeding && lp.seed_paused);
        assert!(!live_of(&json!({ "gid": "y", "status": "active", "hdKind": "torrent" })).seeding);
    }

    #[test]
    fn a_magnet_without_its_file_list_is_searching() {
        let adding = json!({ "gid": "x", "status": "waiting", "totalLength": "0", "completedLength": "0", "hdKind": "torrent", "hdChoice": false, "errorMessage": "" });
        assert!(live_of(&adding).searching);
        let choosing = json!({ "gid": "x", "status": "waiting", "totalLength": "0", "hdKind": "torrent", "hdChoice": true });
        assert!(!live_of(&choosing).searching);
        let failed = json!({ "gid": "x", "status": "error", "totalLength": "0", "hdKind": "torrent", "errorMessage": "no peers" });
        assert!(!live_of(&failed).searching);
        let http = json!({ "gid": "x", "status": "waiting", "totalLength": "0", "hdKind": "http" });
        assert!(!live_of(&http).searching);
    }

    #[test]
    fn a_peer_is_drawn_from_what_the_add_on_sends() {
        let row = peer_row(&json!({ "address": "192.0.2.7:6881", "client": "Some client 1.0", "downloaded": 2048, "uploaded": 0 }));
        assert_eq!(row, Some(PeerRow { address: "192.0.2.7:6881".into(), client: "Some client 1.0".into(), downloaded: 2048, uploaded: 0 }));
        assert_eq!(peer_row(&json!({ "client": "no address" })), None);
    }

    #[test]
    fn a_reconnecting_http_download_carries_its_retry_state() {
        let v = json!({
            "gid": "00000000000000b2",
            "status": "active",
            "totalLength": "5000",
            "completedLength": "2000",
            "downloadSpeed": "0",
            "hdKind": "http",
            "hdReconnecting": true,
            "hdLastError": "connection reset"
        });
        let l = live_of(&v);
        assert!(l.reconnecting);
        assert_eq!(l.last_error, "connection reset");
    }

    #[test]
    fn torrent_files_parse_selection_and_priority() {
        let v = json!({
            "gid": "7470000000000001",
            "status": "active",
            "hdKind": "torrent",
            "files": [
                { "index": "1", "path": "pack/ep1.mkv", "length": "1000", "completedLength": "500", "selected": "true", "hdPriority": 2 },
                { "index": "2", "path": "pack/ep2.mkv", "length": "1000", "completedLength": "0", "selected": "false", "hdPriority": 0 }
            ]
        });
        let l = live_of(&v);
        assert_eq!(l.files.len(), 2);
        assert_eq!(l.files[0].name, "ep1.mkv");
        assert!(l.files[0].selected);
        assert_eq!(l.files[0].priority, 2);
        assert!(!l.files[1].selected);
        assert_eq!(l.files[1].priority, 0);
    }

    #[test]
    fn awaiting_dir_flag_is_parsed_for_http_downloads() {
        let v = json!({ "gid": "00000000000000c3", "status": "paused", "hdKind": "http", "hdAwaitingDir": true });
        assert!(live_of(&v).awaiting_dir);
        let v2 = json!({ "gid": "00000000000000c4", "status": "paused", "hdKind": "http", "hdAwaitingDir": false });
        assert!(!live_of(&v2).awaiting_dir);
    }

    #[test]
    fn view_tab_cycles_all_downloading_seeding_downloaded() {
        use super::ViewTab;
        let v = ViewTab::default();
        assert_eq!(v, ViewTab::All);
        assert_eq!(v.next(), ViewTab::Downloading);
        assert_eq!(v.next().next(), ViewTab::Seeding);
        assert_eq!(v.next().next().next(), ViewTab::Downloaded);
        assert_eq!(v.next().next().next().next(), ViewTab::All);
    }

    #[test]
    fn kind_filter_cycles_all_torrents_downloads() {
        use super::KindFilter;
        let f = KindFilter::All;
        assert!(f.matches(true) && f.matches(false));
        let f = f.next();
        assert_eq!(f, KindFilter::Torrents);
        assert!(f.matches(true) && !f.matches(false));
        let f = f.next();
        assert_eq!(f, KindFilter::Downloads);
        assert!(!f.matches(true) && f.matches(false));
        assert_eq!(f.next(), KindFilter::All);
    }

    #[test]
    fn sort_live_orders_by_name_size_and_state() {
        use super::{Live, SortCol, sort_live};
        let mut rows = vec![
            Live { name: "b.iso".into(), total: 200, status: "paused".into(), ..Default::default() },
            Live { name: "a.iso".into(), total: 500, status: "active".into(), ..Default::default() },
            Live { name: "c.iso".into(), total: 100, status: "error".into(), ..Default::default() },
        ];
        sort_live(&mut rows, Some((SortCol::Name, true)));
        assert_eq!(rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), vec!["a.iso", "b.iso", "c.iso"]);
        sort_live(&mut rows, Some((SortCol::Size, false)));
        assert_eq!(rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), vec!["a.iso", "b.iso", "c.iso"]);
        sort_live(&mut rows, Some((SortCol::State, true)));
        assert_eq!(rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), vec!["c.iso", "a.iso", "b.iso"]);
    }

    #[test]
    fn date_filter_matches_boundaries_and_cycles() {
        use super::DateFilter;
        const DAY: i64 = 86_400_000;
        let now = 40 * DAY;
        assert!(DateFilter::All.matches(0, now));
        assert!(DateFilter::Today.matches(now - DAY, now));
        assert!(!DateFilter::Today.matches(now - DAY - 1, now));
        assert!(DateFilter::Last7Days.matches(now - 7 * DAY, now));
        assert!(!DateFilter::Last7Days.matches(now - 7 * DAY - 1, now));
        assert!(DateFilter::Last30Days.matches(now - 30 * DAY, now));
        assert!(!DateFilter::Last30Days.matches(now - 30 * DAY - 1, now));
        // Future timestamp does not underflow
        assert!(DateFilter::Today.matches(now + 5_000, now));
        let f = DateFilter::All;
        assert_eq!(f.next(), DateFilter::Today);
        assert_eq!(f.next().next(), DateFilter::Last7Days);
        assert_eq!(f.next().next().next(), DateFilter::Last30Days);
        assert_eq!(f.next().next().next().next(), DateFilter::All);
    }

    #[test]
    fn entry_file_type_handles_extensions_folders_and_unknown() {
        use super::{Entry, entry_file_type};
        use std::path::PathBuf;
        let mk = |name: &str, torrent: bool| Entry {
            name: name.to_string(),
            path: PathBuf::from(name),
            size: 1,
            source: String::new(),
            torrent,
            finished_ms: 0,
            category: None,
        };
        assert_eq!(entry_file_type(&mk("movie.1080p.mkv", false)), "MKV");
        assert_eq!(entry_file_type(&mk("archive.tar.gz", false)), "GZ");
        assert_eq!(entry_file_type(&mk("Season Pack", true)), crate::t!("Klasör"));
        assert_eq!(entry_file_type(&mk("[Naruto-Kun.Hu] Toriko 001-006 [1080p]", true)), crate::t!("Klasör"));
        assert_eq!(super::done_type_key(&mk("[Naruto-Kun.Hu] Toriko 001-006 [1080p]", true)).as_deref(), Some("FOLDER"));
        assert_eq!(entry_file_type(&mk("README", false)), "—");
    }

    #[test]
    fn a_long_signed_link_shows_its_site_and_the_end_of_its_path() {
        assert_eq!(source_tip("https://example.com/a/file.zip?sig=123456789"), "example.com/a/file.zip");
        assert_eq!(source_tip("https://user:pw@host.net"), "host.net");
        let long = format!("https://drive.example.com/{}/movie.mkv?token={}", "1234567890".repeat(10), "9".repeat(200));
        let tip = source_tip(&long);
        assert!(tip.starts_with("drive.example.com/…") && tip.ends_with("movie.mkv"), "{tip}");
        assert!(tip.chars().count() <= 62, "{tip}");
    }

    #[test]
    fn a_torrent_video_can_be_watched_whoever_started_it() {
        let v = serde_json::json!({"hdKind": "torrent", "hdMainFile": "2", "files": [{"path": "C:/d/a.nfo"}, {"path": "C:/d/Film.mkv"}]});
        assert_eq!(super::watchable(&v), Some((2, "Film.mkv".to_string())));
        let doc = serde_json::json!({"hdKind": "torrent", "hdMainFile": "1", "files": [{"path": "C:/d/book.pdf"}]});
        assert_eq!(super::watchable(&doc), None);
        let seeding = serde_json::json!({"hdKind": "torrent", "hdSeeding": true, "hdMainFile": "1", "files": [{"path": "C:/d/Film.mkv"}]});
        assert_eq!(super::watchable(&seeding), None);
        let http = serde_json::json!({"hdMainFile": "1", "files": [{"path": "C:/d/Film.mkv"}]});
        assert_eq!(super::watchable(&http), None);
    }

    #[test]
    fn a_kept_download_id_is_not_taken_for_an_address() {
        assert!(super::is_gid("0000000000000006"));
        assert!(super::is_gid("00000000000a1f3c"));
        assert!(!super::is_gid("https://example.com/a.jpg"));
        assert!(!super::is_gid(r"C:\Users\a\file.torrent"));
        assert!(!super::is_gid("000000000000006"));
    }
}
