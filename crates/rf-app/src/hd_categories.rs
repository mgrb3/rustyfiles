//! Custom categories for HyperDownload downloads and torrents: each has a name, a special color
//! (matching RustyFiles' tag palette), and an optional default save folder.
//! Persisted atomically to `<local data>\hyperdownload-categories.json`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

/// Preset category colors (`0xRRGGBB`), matching RustyFiles' tag colors plus Cyan.
pub const COLORS: &[u32] = &[
    0x0A84FF, // Blue
    0xBF5AF2, // Purple
    0xFF453A, // Red
    0x30D158, // Green
    0xFF9F0A, // Orange
    0xFFD60A, // Yellow
    0x64D2FF, // Cyan
    0x8E8E93, // Gray
];

static GENERATION: AtomicU64 = AtomicU64::new(1);
static IO_LOCK: Mutex<()> = Mutex::new(());
static CACHE: Mutex<Option<std::sync::Arc<Store>>> = Mutex::new(None);
/// The file as it was when `CACHE` was read from it or written to it: its time and size.
static SEEN: Mutex<Option<(std::time::SystemTime, u64)>> = Mutex::new(None);

fn stamp() -> Option<(std::time::SystemTime, u64)> {
    let m = std::fs::metadata(file()?).ok()?;
    Some((m.modified().ok()?, m.len()))
}

/// hyperdownload's own window has the same categories and writes the same file. When it did, the copy kept here is dropped, or the
/// next change here would write over what was done there. Off the interface thread, or before a write.
fn drop_if_changed_unlocked() -> bool {
    let now = stamp();
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if cache.is_none() || now.is_none() || *SEEN.lock().unwrap_or_else(|e| e.into_inner()) == now {
        return false;
    }
    *cache = None;
    GENERATION.fetch_add(1, Ordering::Relaxed);
    true
}

/// Looks whether another program changed the file, and reads it again then (off the interface thread).
pub fn look_again() {
    let _g = IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if drop_if_changed_unlocked() {
        load_unlocked();
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Category {
    pub id: String,
    pub name: String,
    /// `0xRRGGBB`
    pub color: u32,
    #[serde(default)]
    pub folder: Option<PathBuf>,
    /// Optional lowercase file extensions (without leading dot) for auto-categorization (torrents/files only).
    #[serde(default)]
    pub extensions: Vec<String>,
    /// Optional domain or host/path rules (e.g. `example.com`, `github.com/org`) for direct URL auto-categorization.
    #[serde(default)]
    pub urls: Vec<String>,
    /// Optional case-insensitive name keywords (e.g. `1080p`, `Repack`, `OST`) for auto-categorization when no URL rule matches.
    #[serde(default)]
    pub keywords: Vec<String>,
    /// Subfolder creation policy for multi-file torrents: `"auto"` (default), `"always"`, or `"flat"`.
    #[serde(default)]
    pub subfolder_mode: String,
    /// When true, matching downloads skip the save-location dialog and save straight to `folder` (or default dir).
    #[serde(default)]
    pub auto_save: bool,
    /// Per-category override for auto-extracting archives on completion (`None` inherits global setting).
    #[serde(default)]
    pub auto_extract: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Store {
    #[serde(default)]
    pub categories: Vec<Category>,
    /// Keys are `gid:<gid>` for live downloads/torrents and `path:<lowercased-path>` for finished entries.
    #[serde(default)]
    pub assignments: HashMap<String, String>,
    /// Last category chosen by the user, used as fallback when no URL/keyword/extension rule matches.
    #[serde(default)]
    pub last_category: Option<String>,
}

impl Store {
    pub fn find(&self, id: &str) -> Option<&Category> {
        self.categories.iter().find(|c| c.id == id)
    }

    pub fn for_gid(&self, gid: &str) -> Option<&Category> {
        let id = self.assignments.get(&gid_key(gid))?;
        self.find(id)
    }

    pub fn for_path(&self, path: &Path) -> Option<&Category> {
        let id = self.assignments.get(&path_key(path))?;
        self.find(id)
    }

    pub fn rename_gid(&mut self, old_gid: &str, new_gid: &str) -> bool {
        if old_gid.is_empty() || new_gid.is_empty() || old_gid == new_gid {
            return false;
        }
        let Some(cat) = self.assignments.remove(&gid_key(old_gid)) else {
            return false;
        };
        self.assignments.entry(gid_key(new_gid)).or_insert(cat);
        true
    }

    pub fn match_extension(&self, filename: &str) -> Option<&Category> {
        self.match_extension_with_reason(filename).map(|(c, _)| c)
    }

    pub fn match_extension_with_reason(&self, filename: &str) -> Option<(&Category, String)> {
        let (_, ext) = filename.rsplit_once('.')?;
        let low = ext.trim().to_ascii_lowercase();
        if low.is_empty() {
            return None;
        }
        self.categories
            .iter()
            .find(|c| c.extensions.iter().any(|e| e.eq_ignore_ascii_case(&low)))
            .map(|c| (c, format!(".{low}")))
    }

    pub fn match_keyword(&self, name: &str) -> Option<(&Category, String)> {
        match_keyword_in(&self.categories, name)
    }

    /// Matches an HTTP(S) URL or `magnet:` URI (via `tr=`/`ws=`/`xs=` URLs) against each category's `urls` rules:
    /// - Domain rule (no `/`): matches exact host or any subdomain (`.rule`), ignoring port, `www.`, and userinfo.
    /// - Host+path rule (contains `/`): matches host (exact or subdomain) and path prefix on a `/` boundary.
    /// Prefers longer (more specific) matching rules.
    pub fn match_url(&self, url: &str) -> Option<&Category> {
        match_url_in(&self.categories, url)
    }

    pub fn match_url_with_reason(&self, url: &str) -> Option<(&Category, String)> {
        match_url_with_reason_in(&self.categories, url)
    }

    pub fn match_any_url(&self, urls: &[&str]) -> Option<&Category> {
        match_any_url_in(&self.categories, urls)
    }

    pub fn match_any_url_with_reason(&self, urls: &[&str]) -> Option<(&Category, String)> {
        match_any_url_with_reason_in(&self.categories, urls)
    }

    pub fn default_seeded() -> Self {
        Self {
            categories: vec![
                Category { id: "apps".into(), name: "Apps".into(), color: 0x0A84FF, folder: None, extensions: vec!["exe", "msi", "msix", "iso", "apk"].into_iter().map(String::from).collect(), urls: Vec::new(), keywords: Vec::new(), subfolder_mode: String::new(), auto_save: false, auto_extract: None },
                Category { id: "games".into(), name: "Games".into(), color: 0xBF5AF2, folder: None, extensions: Vec::new(), urls: Vec::new(), keywords: Vec::new(), subfolder_mode: String::new(), auto_save: false, auto_extract: None },
                Category { id: "videos".into(), name: "Videos".into(), color: 0xFF453A, folder: None, extensions: vec!["mp4", "mkv", "avi", "mov", "webm"].into_iter().map(String::from).collect(), urls: Vec::new(), keywords: Vec::new(), subfolder_mode: String::new(), auto_save: false, auto_extract: None },
                Category { id: "music".into(), name: "Music".into(), color: 0x30D158, folder: None, extensions: vec!["mp3", "flac", "wav", "ogg", "m4a", "opus"].into_iter().map(String::from).collect(), urls: Vec::new(), keywords: Vec::new(), subfolder_mode: String::new(), auto_save: false, auto_extract: None },
                Category { id: "archives".into(), name: "Archives".into(), color: 0xFF9F0A, folder: None, extensions: vec!["zip", "7z", "rar", "tar", "gz", "xz"].into_iter().map(String::from).collect(), urls: Vec::new(), keywords: Vec::new(), subfolder_mode: String::new(), auto_save: false, auto_extract: None },
                Category { id: "docs".into(), name: "Documents".into(), color: 0x64D2FF, folder: None, extensions: vec!["pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "epub"].into_iter().map(String::from).collect(), urls: Vec::new(), keywords: Vec::new(), subfolder_mode: String::new(), auto_save: false, auto_extract: None },
            ],
            assignments: HashMap::new(),
            last_category: None,
        }
    }
}

pub fn color_hsla(c: u32) -> gpui::Hsla {
    gpui::rgb(c).into()
}

pub fn generation() -> u64 {
    GENERATION.load(Ordering::Relaxed)
}

fn file() -> Option<PathBuf> {
    crate::settings::local_data_dir().map(|d| d.join("hyperdownload-categories.json"))
}

fn gid_key(gid: &str) -> String {
    format!("gid:{gid}")
}

fn path_key(path: &Path) -> String {
    let s = path.to_string_lossy().replace('/', "\\");
    format!("path:{}", s.trim_end_matches('\\').to_ascii_lowercase())
}

/// Puts `tmp` in the place of `dst`. A virus scanner or a sync program may hold the old file for a moment: a few tries.
pub(crate) fn rename_retry(tmp: &Path, dst: &Path) -> std::io::Result<()> {
    let mut last_err = None;
    for attempt in 0..4u64 {
        match std::fs::rename(tmp, dst) {
            Ok(()) => return Ok(()),
            Err(e) if attempt < 3 && (e.kind() == std::io::ErrorKind::PermissionDenied || matches!(e.raw_os_error(), Some(5 | 32))) => {
                last_err = Some(e);
                std::thread::sleep(std::time::Duration::from_millis(30 * (attempt + 1)));
            }
            Err(e) => {
                last_err = Some(e);
                break;
            }
        }
    }
    Err(last_err.unwrap_or_else(|| std::io::Error::other("rename failed")))
}

/// The store in the file's bytes. A file that cannot be read as one is kept beside it (`.broken`): the next change writes a new one,
/// and the person's rules would be gone.
fn read_store(f: &Path, bytes: &[u8]) -> Store {
    serde_json::from_slice(bytes).unwrap_or_else(|_| {
        let _ = std::fs::copy(f, f.with_extension("json.broken"));
        Store::default_seeded()
    })
}

fn load_unlocked() -> std::sync::Arc<Store> {
    if let Some(cached) = CACHE.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        return std::sync::Arc::clone(cached);
    }
    *SEEN.lock().unwrap_or_else(|e| e.into_inner()) = stamp();
    let store = match file() {
        Some(f) if f.exists() => match std::fs::read(&f) {
            Ok(b) => read_store(&f, &b),
            Err(_) => return std::sync::Arc::new(Store::default_seeded()),
        },
        _ => Store::default_seeded(),
    };
    let arc = std::sync::Arc::new(store);
    *CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::sync::Arc::clone(&arc));
    arc
}

fn load_for_write_unlocked() -> Option<Store> {
    drop_if_changed_unlocked();
    if let Some(cached) = CACHE.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        return Some((**cached).clone());
    }
    let store = match file() {
        Some(f) if f.exists() => {
            let b = std::fs::read(&f).ok()?;
            read_store(&f, &b)
        }
        _ => Store::default_seeded(),
    };
    *CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::sync::Arc::new(store.clone()));
    Some(store)
}

fn save_unlocked(store: &Store) {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    *CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::sync::Arc::new(store.clone()));
    let Some(f) = file() else { return };
    if let Some(d) = f.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = f.with_file_name(format!("hyperdownload-categories.{}.{n}.tmp", std::process::id()));
    if serde_json::to_vec_pretty(store).ok().is_some_and(|b| std::fs::write(&tmp, b).is_ok()) {
        if rename_retry(&tmp, &f).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        *SEEN.lock().unwrap_or_else(|e| e.into_inner()) = stamp();
    } else {
        let _ = std::fs::remove_file(&tmp);
    }
    GENERATION.fetch_add(1, Ordering::Relaxed);
}

pub fn parse_extensions(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for tok in raw.split([',', ';', ' ', '\t', '\r', '\n']) {
        let clean = tok.trim().trim_start_matches('.').to_ascii_lowercase();
        if !clean.is_empty() && clean.chars().all(|c| c.is_ascii_alphanumeric()) && !out.contains(&clean) {
            out.push(clean);
        }
    }
    out
}

fn strip_host_port(hostport: &str) -> &str {
    let h = if hostport.starts_with('[') {
        hostport.find(']').map(|end| &hostport[..=end]).unwrap_or(hostport)
    } else {
        match hostport.rsplit_once(':') {
            Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => host,
            _ => hostport,
        }
    };
    h.trim_end_matches('.')
}

fn strip_www(host: &str) -> &str {
    host.strip_prefix("www.").filter(|rest| !rest.is_empty()).unwrap_or(host)
}

fn normalize_url_rule(raw: &str) -> String {
    let mut s = raw.trim().to_ascii_lowercase();
    if let Some(rest) = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
        .or_else(|| s.strip_prefix("udp://"))
    {
        s = rest.to_string();
    }
    if let Some((before_q, _)) = s.split_once(['?', '#']) {
        s = before_q.to_string();
    }
    if let Some((auth, tail)) = s.split_once('/') {
        let hostport = auth.rsplit('@').next().unwrap_or(auth);
        let host = strip_www(strip_host_port(hostport));
        let path = tail.trim_end_matches('/');
        if path.is_empty() {
            host.to_string()
        } else {
            format!("{host}/{path}")
        }
    } else {
        let hostport = s.rsplit('@').next().unwrap_or(&s).trim_end_matches('/');
        strip_www(strip_host_port(hostport)).to_string()
    }
}

fn split_url_host_path(url: &str) -> Option<(String, String)> {
    let trimmed = url.trim();
    let (scheme, rest) = trimmed.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http")
        && !scheme.eq_ignore_ascii_case("https")
        && !scheme.eq_ignore_ascii_case("udp")
    {
        return None;
    }
    let no_frag = rest.split(['?', '#']).next().unwrap_or(rest);
    let (authority, path_tail) = match no_frag.split_once('/') {
        Some((a, p)) => (a, format!("/{p}")),
        None => (no_frag, "/".to_string()),
    };
    let hostport = authority.rsplit('@').next().unwrap_or(authority).to_ascii_lowercase();
    let host = strip_host_port(&hostport).to_string();
    if host.is_empty() {
        return None;
    }
    Some((host, path_tail.to_ascii_lowercase()))
}

fn percent_decode_lossy(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Extracts tracker (`tr`), web-seed (`ws`), and exact-source (`xs`) HTTP/HTTPS/UDP URLs from a `magnet:?` URI.
fn extract_magnet_urls(magnet: &str) -> Vec<String> {
    let trimmed = magnet.trim();
    let Some((_, query)) = trimmed.split_once('?') else { return Vec::new() };
    let query = query.split('#').next().unwrap_or(query);
    let mut out = Vec::new();
    for pair in query.split('&') {
        let Some((k, v)) = pair.split_once('=') else { continue };
        if !k.eq_ignore_ascii_case("tr") && !k.eq_ignore_ascii_case("ws") && !k.eq_ignore_ascii_case("xs") {
            continue;
        }
        let decoded = percent_decode_lossy(v);
        if decoded.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("http://"))
            || decoded.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("https://"))
        {
            out.push(decoded);
        } else if let Some(rest) = decoded.get(..6).filter(|p| p.eq_ignore_ascii_case("udp://")).map(|_| &decoded[6..]) {
            out.push(format!("http://{rest}"));
        }
    }
    out
}

fn match_single_url_scored<'a>(categories: &'a [Category], url: &str) -> Option<(usize, &'a Category, String)> {
    let (host, path) = split_url_host_path(url)?;
    let mut best: Option<(usize, &Category, String)> = None;
    for cat in categories {
        for raw in &cat.urls {
            let rule = normalize_url_rule(raw);
            if rule.is_empty() {
                continue;
            }
            let matched = match rule.split_once('/') {
                None => host == rule || host.strip_suffix(&rule).is_some_and(|p| p.ends_with('.')),
                Some((rule_host, rule_path)) => {
                    let host_ok = host == rule_host || host.strip_suffix(rule_host).is_some_and(|p| p.ends_with('.'));
                    let path_ok = path
                        .strip_prefix('/')
                        .is_some_and(|p| p == rule_path || p.strip_prefix(rule_path).is_some_and(|r| r.starts_with('/')));
                    host_ok && path_ok
                }
            };
            if matched {
                let score = rule.len();
                if best.as_ref().is_none_or(|(b, _, _)| score > *b) {
                    best = Some((score, cat, rule));
                }
            }
        }
    }
    best
}

/// Parses comma/semicolon/newline-separated name keywords (allows spaces inside phrases such as `FitGirl Repack`).
pub fn parse_keywords(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for tok in raw.split([',', ';', '\r', '\n']) {
        let clean = tok.trim().to_ascii_lowercase();
        if !clean.is_empty() && !out.contains(&clean) {
            out.push(clean);
        }
    }
    out
}

/// Returns `true` when `haystack` contains `needle` bounded on both sides by start/end or a non-alphanumeric separator
/// (so `ost` matches `Game OST.zip` and `Anime [OST]`, without falsely matching `ghost.zip`, `lost.mkv`, or `host.exe`).
fn contains_keyword_boundary(haystack: &str, needle: &str) -> bool {
    let mut from = 0;
    while let Some(rel) = haystack[from..].find(needle) {
        let start = from + rel;
        let end = start + needle.len();
        let left_ok = haystack[..start].chars().next_back().is_none_or(|c| !c.is_alphanumeric());
        let right_ok = haystack[end..].chars().next().is_none_or(|c| !c.is_alphanumeric());
        if left_ok && right_ok {
            return true;
        }
        let step = haystack[start..].chars().next().map_or(1, char::len_utf8);
        from = start + step;
    }
    false
}

/// Case-insensitive word/delimiter-boundary keyword matcher preferring the longest matching keyword.
pub fn match_keyword_in<'a>(categories: &'a [Category], name: &str) -> Option<(&'a Category, String)> {
    let low = name.trim().to_lowercase();
    if low.is_empty() {
        return None;
    }
    let mut best: Option<(usize, &Category, String)> = None;
    for cat in categories {
        for kw in &cat.keywords {
            let k = kw.trim().to_lowercase();
            if k.is_empty() {
                continue;
            }
            if contains_keyword_boundary(&low, &k) && best.as_ref().is_none_or(|(b, _, _)| k.len() > *b) {
                best = Some((k.len(), cat, kw.trim().to_string()));
            }
        }
    }
    best.map(|(_, c, r)| (c, r))
}

/// Extracts a normalized domain (without scheme, `www.`, port, or path) from an HTTP(S) URL or first `magnet:` tracker/webseed URL.
pub fn extract_site_domain(url: &str) -> Option<String> {
    let trimmed = url.trim();
    if trimmed.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("magnet:")) {
        for cand in extract_magnet_urls(trimmed) {
            if let Some((host, _)) = split_url_host_path(&cand) {
                return Some(strip_www(&host).to_string());
            }
        }
        return None;
    }
    split_url_host_path(trimmed).map(|(host, _)| strip_www(&host).to_string())
}

/// Zero-Store-clone URL matcher returning both the matched category and normalized rule string.
pub fn match_url_with_reason_in<'a>(categories: &'a [Category], url: &str) -> Option<(&'a Category, String)> {
    let trimmed = url.trim();
    if trimmed.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("magnet:")) {
        let mut best: Option<(usize, &Category, String)> = None;
        for cand in extract_magnet_urls(trimmed) {
            if let Some((score, cat, rule)) = match_single_url_scored(categories, &cand)
                && best.as_ref().is_none_or(|(b, _, _)| score > *b)
            {
                best = Some((score, cat, rule));
            }
        }
        return best.map(|(_, c, r)| (c, r));
    }
    match_single_url_scored(categories, trimmed).map(|(_, c, r)| (c, r))
}

/// Zero-Store-clone URL matcher over a slice of categories (supports `http://`, `https://`, `udp://`, and `magnet:?`).
pub fn match_url_in<'a>(categories: &'a [Category], url: &str) -> Option<&'a Category> {
    match_url_with_reason_in(categories, url).map(|(c, _)| c)
}

/// Matches the first/best matching category across candidate URLs (checked in order; a direct match wins first).
pub fn match_any_url_in<'a>(categories: &'a [Category], urls: &[&str]) -> Option<&'a Category> {
    match_any_url_with_reason_in(categories, urls).map(|(c, _)| c)
}

pub fn match_any_url_with_reason_in<'a>(categories: &'a [Category], urls: &[&str]) -> Option<(&'a Category, String)> {
    for u in urls {
        let t = u.trim();
        if t.is_empty() {
            continue;
        }
        if let Some(hit) = match_url_with_reason_in(categories, t) {
            return Some(hit);
        }
    }
    None
}

pub fn parse_urls(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for tok in raw.split([',', ';', ' ', '\t', '\r', '\n']) {
        let clean = normalize_url_rule(tok);
        if !clean.is_empty() && !out.contains(&clean) {
            out.push(clean);
        }
    }
    out
}

pub fn load_arc() -> std::sync::Arc<Store> {
    if let Some(cached) = CACHE.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        return std::sync::Arc::clone(cached);
    }
    let _g = IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    load_unlocked()
}

pub fn load() -> Store {
    (*load_arc()).clone()
}

fn make_id(name: &str, existing: &[Category]) -> String {
    let base: String = name
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .chars()
        .take(24)
        .collect();
    let base = if base.is_empty() { "cat".to_string() } else { base };
    if !existing.iter().any(|c| c.id == base) {
        return base;
    }
    (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|cand| !existing.iter().any(|c| c.id == *cand))
        .unwrap_or_else(|| format!("{base}-{}", crate::hd_history::now_ms()))
}

#[allow(clippy::too_many_arguments)]
pub fn add(
    name: String,
    color: u32,
    folder: Option<PathBuf>,
    extensions: Vec<String>,
    urls: Vec<String>,
    keywords: Vec<String>,
    subfolder_mode: String,
    auto_save: bool,
    auto_extract: Option<bool>,
) -> Option<Category> {
    let _g = IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut store = load_for_write_unlocked()?;
    let clean_name = name.trim().to_string();
    let cat = Category {
        id: make_id(&clean_name, &store.categories),
        name: clean_name,
        color,
        folder: folder.filter(|p| !p.as_os_str().is_empty()),
        extensions,
        urls,
        keywords,
        subfolder_mode,
        auto_save,
        auto_extract,
    };
    store.categories.push(cat.clone());
    save_unlocked(&store);
    Some(cat)
}

#[allow(clippy::too_many_arguments)]
pub fn update(
    id: &str,
    name: String,
    color: u32,
    folder: Option<PathBuf>,
    extensions: Vec<String>,
    urls: Vec<String>,
    keywords: Vec<String>,
    subfolder_mode: String,
    auto_save: bool,
    auto_extract: Option<bool>,
) {
    let _g = IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut store) = load_for_write_unlocked() else { return };
    if let Some(c) = store.categories.iter_mut().find(|c| c.id == id) {
        let clean = name.trim();
        if !clean.is_empty() {
            c.name = clean.to_string();
        }
        c.color = color;
        c.folder = folder.filter(|p| !p.as_os_str().is_empty());
        c.extensions = extensions;
        c.urls = urls;
        c.keywords = keywords;
        c.subfolder_mode = subfolder_mode;
        c.auto_save = auto_save;
        c.auto_extract = auto_extract;
        save_unlocked(&store);
    }
}

/// Appends a normalized domain/URL rule to `cat_id` if not already present. Returns `true` when saved.
pub fn add_url_rule(cat_id: &str, url_or_domain: &str) -> bool {
    let rule = normalize_url_rule(url_or_domain);
    if rule.is_empty() {
        return false;
    }
    let _g = IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut store) = load_for_write_unlocked() else { return false };
    let Some(cat) = store.categories.iter_mut().find(|c| c.id == cat_id) else {
        return false;
    };
    if cat.urls.iter().any(|u| normalize_url_rule(u) == rule) {
        return false;
    }
    cat.urls.push(rule);
    save_unlocked(&store);
    true
}

/// Persists the last category selected by the user (used as fallback when no auto rule matches).
pub fn remember_last_category(cat_id: Option<&str>) {
    let _g = IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut store) = load_for_write_unlocked() else { return };
    let next = cat_id.filter(|id| store.find(id).is_some()).map(str::to_string);
    if store.last_category != next {
        store.last_category = next;
        save_unlocked(&store);
    }
}

/// Removes stale `path:*` assignments whose files no longer exist on disk and are no longer in `hd_history`.
pub fn prune_missing_paths() {
    let kept: HashSet<String> = crate::hd_history::load().into_iter().map(|e| path_key(&e.path)).collect();
    let _g = IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut store) = load_for_write_unlocked() else { return };
    let before = store.assignments.len();
    store.assignments.retain(|k, _| {
        let Some(p) = k.strip_prefix("path:") else {
            return true;
        };
        kept.contains(k) || Path::new(p).exists()
    });
    if store.assignments.len() != before {
        save_unlocked(&store);
    }
}

pub fn remove(id: &str) {
    let removed = {
        let _g = IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(mut store) = load_for_write_unlocked() else { return };
        let before = store.categories.len();
        store.categories.retain(|c| c.id != id);
        if store.categories.len() != before {
            store.assignments.retain(|_, v| v != id);
            save_unlocked(&store);
            true
        } else {
            false
        }
    };
    // Call hd_history AFTER dropping hd_categories::IO_LOCK to keep lock ordering strictly history -> categories.
    if removed {
        crate::hd_history::clear_category(id);
    }
}

pub fn assign_gids(gids: &[String], cat_id: Option<&str>) {
    if gids.is_empty() {
        return;
    }
    let _g = IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut store) = load_for_write_unlocked() else { return };
    let valid_cat = cat_id.filter(|id| store.find(id).is_some());
    let mut changed = false;
    for gid in gids {
        if gid.is_empty() {
            continue;
        }
        let k = gid_key(gid);
        let c = match valid_cat {
            Some(id) => store.assignments.insert(k, id.to_string()).as_deref() != Some(id),
            None => store.assignments.remove(&k).is_some(),
        };
        changed |= c;
    }
    if changed {
        save_unlocked(&store);
    }
}

pub fn assign_paths(paths: &[PathBuf], cat_id: Option<&str>) {
    if paths.is_empty() {
        return;
    }
    let _g = IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut store) = load_for_write_unlocked() else { return };
    let valid_cat = cat_id.filter(|id| store.find(id).is_some());
    let mut changed = false;
    for path in paths {
        let k = path_key(path);
        let c = match valid_cat {
            Some(id) => store.assignments.insert(k, id.to_string()).as_deref() != Some(id),
            None => store.assignments.remove(&k).is_some(),
        };
        changed |= c;
    }
    if changed {
        save_unlocked(&store);
    }
}

pub fn remove_paths(paths: &[PathBuf]) {
    if paths.is_empty() {
        return;
    }
    let _g = IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut store) = load_for_write_unlocked() else { return };
    let mut changed = false;
    for p in paths {
        changed |= store.assignments.remove(&path_key(p)).is_some();
    }
    if changed {
        save_unlocked(&store);
    }
}

pub fn clear_paths() {
    let _g = IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut store) = load_for_write_unlocked() else { return };
    let before = store.assignments.len();
    store.assignments.retain(|k, _| !k.starts_with("path:"));
    if store.assignments.len() != before {
        save_unlocked(&store);
    }
}

pub fn assign_gid(gid: &str, cat_id: Option<&str>) {
    assign_gids(&[gid.to_string()], cat_id);
}

pub fn assign_path(path: &Path, cat_id: Option<&str>) {
    assign_paths(&[path.to_path_buf()], cat_id);
}

pub fn for_gid(gid: &str) -> Option<String> {
    let _g = IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    load_unlocked().assignments.get(&gid_key(gid)).cloned()
}

pub fn rename_gid(old_gid: &str, new_gid: &str) {
    if old_gid.is_empty() || new_gid.is_empty() || old_gid == new_gid {
        return;
    }
    let _g = IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut store) = load_for_write_unlocked() else { return };
    if store.rename_gid(old_gid, new_gid) {
        save_unlocked(&store);
    }
}

/// Copies a live `gid:<gid>` category assignment to `path:<path>` without removing `gid:<gid>`
/// so seeding torrents retain their category while also recording it in Downloaded history.
pub fn copy_gid_to_path(gid: &str, path: &Path) -> Option<String> {
    let _g = IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut store = load_for_write_unlocked()?;
    let cat = store.assignments.get(&gid_key(gid)).cloned()?;
    let pk = path_key(path);
    if store.assignments.get(&pk).map(String::as_str) != Some(cat.as_str()) {
        store.assignments.insert(pk, cat.clone());
        save_unlocked(&store);
    }
    Some(cat)
}

pub fn carry_gid_to_path(gid: &str, path: &Path) -> Option<String> {
    let _g = IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut store = load_for_write_unlocked()?;
    let cat = store.assignments.remove(&gid_key(gid));
    if let Some(ref id) = cat {
        store.assignments.insert(path_key(path), id.clone());
        save_unlocked(&store);
    }
    cat
}

/// Removes stale `gid:*` assignments for downloads that are no longer live so the JSON never leaks entries.
pub fn prune_gids(live_gids: &HashSet<&str>) {
    let _g = IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut store) = load_for_write_unlocked() else { return };
    let before = store.assignments.len();
    store.assignments.retain(|k, _| match k.strip_prefix("gid:") {
        Some(g) => live_gids.contains(g),
        None => true,
    });
    if store.assignments.len() != before {
        save_unlocked(&store);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_categories_and_lookup() {
        let mut s = Store::default_seeded();
        assert!(s.categories.len() >= 4);
        assert!(s.find("games").is_some());
        s.assignments.insert(gid_key("0001"), "games".into());
        assert_eq!(s.for_gid("0001").map(|c| c.name.as_str()), Some("Games"));
        s.assignments.insert(path_key(Path::new(r"C:\DL\test.iso")), "apps".into());
        assert_eq!(s.for_path(Path::new("c:/dl/test.iso/")).map(|c| c.id.as_str()), Some("apps"));
    }

    #[test]
    fn a_damaged_file_is_kept_beside_the_new_one() {
        let dir = std::env::temp_dir().join(format!("rf-hd-categories-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("hyperdownload-categories.json");
        std::fs::write(&f, b"{ half a fi").unwrap();
        assert_eq!(read_store(&f, b"{ half a fi"), Store::default_seeded());
        assert_eq!(std::fs::read(dir.join("hyperdownload-categories.json.broken")).unwrap(), b"{ half a fi");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn make_id_deduplicates_names() {
        let mut cats = Store::default_seeded().categories;
        let id1 = make_id("My Stuff!", &cats);
        assert_eq!(id1, "my-stuff");
        cats.push(Category { id: id1.clone(), name: "My Stuff!".into(), color: 0x0A84FF, folder: None, extensions: Vec::new(), urls: Vec::new(), keywords: Vec::new(), subfolder_mode: String::new(), auto_save: false, auto_extract: None });
        let id2 = make_id("My Stuff!", &cats);
        assert_eq!(id2, "my-stuff-2");
    }

    #[test]
    fn rename_gid_moves_without_overwriting() {
        let mut s = Store::default_seeded();
        s.assignments.insert(gid_key("old1"), "games".into());
        assert!(!s.rename_gid("old1", "old1"));
        assert!(!s.rename_gid("missing", "new1"));
        assert!(s.rename_gid("old1", "new1"));
        assert_eq!(s.for_gid("old1"), None);
        assert_eq!(s.for_gid("new1").map(|c| c.id.as_str()), Some("games"));

        // Must not overwrite an already-assigned new_gid
        s.assignments.insert(gid_key("old2"), "apps".into());
        s.assignments.insert(gid_key("new2"), "music".into());
        assert!(s.rename_gid("old2", "new2"));
        assert_eq!(s.for_gid("old2"), None);
        assert_eq!(s.for_gid("new2").map(|c| c.id.as_str()), Some("music"));
    }

    #[test]
    fn copy_gid_to_path_preserves_live_gid_assignment() {
        let mut s = Store::default_seeded();
        s.assignments.insert(gid_key("seed1"), "videos".into());
        let p = Path::new(r"C:\DL\movie.mkv");
        let cat = s.assignments.get(&gid_key("seed1")).cloned();
        assert_eq!(cat.as_deref(), Some("videos"));
        if let Some(id) = cat {
            s.assignments.insert(path_key(p), id);
        }
        assert_eq!(s.for_gid("seed1").map(|c| c.id.as_str()), Some("videos"));
        assert_eq!(s.for_path(p).map(|c| c.id.as_str()), Some("videos"));
    }

    #[test]
    fn auto_match_extensions_finds_category() {
        let s = Store::default_seeded();
        assert_eq!(s.match_extension("movie.MKV").map(|c| c.id.as_str()), Some("videos"));
        assert_eq!(s.match_extension("archive.tar.gz").map(|c| c.id.as_str()), Some("archives"));
        assert_eq!(s.match_extension("noext"), None);
        assert_eq!(parse_extensions(".MKV, mp4; zip  .7Z"), vec!["mkv", "mp4", "zip", "7z"]);
    }

    #[test]
    fn auto_match_urls_finds_category() {
        let mut s = Store::default_seeded();
        s.categories[1].urls = parse_urls("https://www.axekin.com/, github.com/nintendo/; EXAMPLE.org:8080, tracker.nyaa.si");
        s.categories[0].urls = parse_urls("github.com");
        assert_eq!(s.match_url("https://dl.axekin.com/game.zip").map(|c| c.id.as_str()), Some("games"));
        assert_eq!(s.match_url("https://axekin.com/game.zip").map(|c| c.id.as_str()), Some("games"));
        assert_eq!(s.match_url("https://github.com/nintendo/sdk/releases/latest").map(|c| c.id.as_str()), Some("games"));
        assert_eq!(s.match_url("https://github.com/other/tool.exe").map(|c| c.id.as_str()), Some("apps"));
        assert_eq!(s.match_url("https://example.org:8080/a.zip").map(|c| c.id.as_str()), Some("games"));
        assert_eq!(s.match_url("https://example.org/a.zip").map(|c| c.id.as_str()), Some("games"));
        assert_eq!(s.match_url("https://notexample.org/file.bin"), None);
        assert_eq!(
            s.match_url("magnet:?xt=urn:btih:abc&tr=udp%3A%2F%2Ftracker.nyaa.si%3A6969%2Fannounce").map(|c| c.id.as_str()),
            Some("games")
        );
        assert_eq!(
            s.match_url("magnet:?xt=urn:btih:abc&ws=https%3A%2F%2Fdl.axekin.com%2Fpack.zip").map(|c| c.id.as_str()),
            Some("games")
        );
        assert_eq!(s.match_url("magnet:?xt=urn:btih:abc"), None);
    }

    #[test]
    fn keywords_domain_extract_and_reasons_work() {
        let mut s = Store::default_seeded();
        s.categories[1].keywords = parse_keywords("FitGirl Repack, repack; OST\n1080p");
        assert_eq!(s.categories[1].keywords, vec!["fitgirl repack", "repack", "ost", "1080p"]);
        let (cat, kw) = s.match_keyword("Game [FitGirl Repack].zip").expect("should match");
        assert_eq!(cat.id, "games");
        assert_eq!(kw, "fitgirl repack", "longest keyword wins");
        assert_eq!(s.match_keyword("ghost.zip"), None, "short keyword must not match inside another word");
        assert_eq!(s.match_keyword("lost.mkv"), None);
        assert_eq!(s.match_keyword("host.exe"), None);
        assert_eq!(s.match_keyword("Game [OST].zip").map(|(c, k)| (c.id.as_str(), k)), Some(("games", "ost".into())));

        assert_eq!(extract_site_domain("https://www.nyaa.si:443/view/123?a=1").as_deref(), Some("nyaa.si"));
        assert_eq!(extract_site_domain("magnet:?xt=urn:btih:abc&tr=udp%3A%2F%2Fnyaa.tracker.wf%3A7777%2Fannounce").as_deref(), Some("nyaa.tracker.wf"));
        assert_eq!(extract_site_domain("magnet:?xt=urn:btih:abc"), None);

        s.categories[1].urls = parse_urls("nyaa.si");
        let (ucat, reason) = s.match_url_with_reason("https://www.nyaa.si/view/9").expect("should match");
        assert_eq!(ucat.id, "games");
        assert_eq!(reason, "nyaa.si");

        let (_ecat, ereason) = s.match_extension_with_reason("movie.MKV").expect("should match");
        assert_eq!(ereason, ".mkv");
    }

    #[test]
    fn category_serde_round_trips_auto_save_and_auto_extract() {
        let json = r#"{"id":"legacy","name":"Legacy","color":673023}"#;
        let legacy: Category = serde_json::from_str(json).unwrap();
        assert!(!legacy.auto_save);
        assert_eq!(legacy.auto_extract, None);

        let cat = Category {
            id: "games".into(),
            name: "Games".into(),
            color: 0xBF5AF2,
            folder: Some(PathBuf::from(r"D:\Games")),
            extensions: vec!["zip".into()],
            urls: vec!["example.com".into()],
            keywords: vec!["repack".into()],
            subfolder_mode: "always".into(),
            auto_save: true,
            auto_extract: Some(true),
        };
        let encoded = serde_json::to_string(&cat).unwrap();
        let decoded: Category = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, cat);
        assert!(decoded.auto_save);
        assert_eq!(decoded.auto_extract, Some(true));
    }
}
