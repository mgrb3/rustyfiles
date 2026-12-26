//! What HyperDownload has finished: the "Finished" list of the Downloads page (`downloads_view.rs`). rustyfiles keeps it itself (the
//! add-on forgets a download once rustyfiles has taken its result), in `<local data>\hyperdownload-history.json`, newest first, at
//! most [`MAX`] entries. A download's card writes its entry when the file is complete (`hyperdownload::download_source`).

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

/// The most entries kept.
const MAX: usize = 500;

/// Bumped at every change: a page that drew the list at another number reads it again.
static GENERATION: AtomicU64 = AtomicU64::new(1);
/// Serializes read-modify-write updates so concurrent completions cannot clobber each other.
static IO_LOCK: Mutex<()> = Mutex::new(());
/// Cached copy kept in sync under `IO_LOCK` to avoid re-reading JSON on every frame/lookup.
static CACHE: Mutex<Option<Vec<Entry>>> = Mutex::new(None);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// What the row shows: the file's name, or a torrent's name.
    pub name: String,
    /// The file, or a torrent's folder (or its single file).
    pub path: PathBuf,
    /// Its size in bytes when it finished.
    pub size: u64,
    /// Where it came from: the link, or the `.torrent` file (shown on hover).
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub torrent: bool,
    /// When it finished (milliseconds since 1970, UTC).
    pub finished_ms: i64,
    /// Optional assigned HyperDownload category ID.
    #[serde(default)]
    pub category: Option<String>,
}

fn file() -> Option<PathBuf> {
    crate::settings::local_data_dir().map(|d| d.join("hyperdownload-history.json"))
}

fn norm_path(p: &Path) -> String {
    p.to_string_lossy().replace('/', "\\").trim_end_matches('\\').to_ascii_lowercase()
}

fn path_eq(a: &Path, b: &Path) -> bool {
    norm_path(a) == norm_path(b)
}

fn rename_retry(tmp: &Path, dst: &Path) -> std::io::Result<()> {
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

/// The list's change counter.
pub fn generation() -> u64 {
    GENERATION.load(Ordering::Relaxed)
}

/// Reads history under `IO_LOCK`, distinguishing `NotFound` from transient read errors so callers
/// never overwrite a locked history file with an empty list.
fn load_for_write() -> Option<Vec<Entry>> {
    if let Some(cached) = CACHE.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        return Some(cached.clone());
    }
    let Some(f) = file() else { return Some(Vec::new()) };
    match std::fs::read(&f) {
        Ok(b) => {
            let list: Vec<Entry> = serde_json::from_slice(&b).unwrap_or_default();
            *CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some(list.clone());
            Some(list)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            *CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Vec::new());
            Some(Vec::new())
        }
        Err(_) => None,
    }
}

/// The entries, newest first.
pub fn load() -> Vec<Entry> {
    if let Some(cached) = CACHE.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        return cached.clone();
    }
    let _g = IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    load_for_write().unwrap_or_default()
}

fn save(list: &[Entry]) {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    *CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some(list.to_vec());
    let Some(f) = file() else { return };
    if let Some(d) = f.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = f.with_file_name(format!("hyperdownload-history.{}.{n}.tmp", std::process::id()));
    if serde_json::to_vec_pretty(list).ok().is_some_and(|b| std::fs::write(&tmp, b).is_ok()) {
        if rename_retry(&tmp, &f).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    } else {
        let _ = std::fs::remove_file(&tmp);
    }
    GENERATION.fetch_add(1, Ordering::Relaxed);
}

/// `list` with `e` put first: an older entry for the same file goes, and the list keeps at most [`MAX`].
#[cfg(test)]
pub fn with_entry(mut list: Vec<Entry>, e: Entry) -> Vec<Entry> {
    list.retain(|o| !path_eq(&o.path, &e.path));
    list.insert(0, e);
    list.truncate(MAX);
    list
}

fn with_entry_evicted(mut list: Vec<Entry>, e: Entry) -> (Vec<Entry>, Vec<PathBuf>) {
    list.retain(|o| !path_eq(&o.path, &e.path));
    list.insert(0, e);
    let evicted = if list.len() > MAX {
        list.drain(MAX..).map(|old| old.path).collect()
    } else {
        Vec::new()
    };
    (list, evicted)
}

/// Adds a finished download.
pub fn record(e: Entry) {
    let _g = IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(list) = load_for_write() else { return };
    let (next, evicted) = with_entry_evicted(list, e);
    save(&next);
    if !evicted.is_empty() {
        crate::hd_categories::remove_paths(&evicted);
    }
}

/// Adds a finished download only if `e.path` is not already in history (preserving original `finished_ms`).
pub fn record_if_absent(e: Entry) {
    let _g = IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(list) = load_for_write() else { return };
    if list.iter().any(|o| path_eq(&o.path, &e.path)) {
        return;
    }
    let (next, evicted) = with_entry_evicted(list, e);
    save(&next);
    if !evicted.is_empty() {
        crate::hd_categories::remove_paths(&evicted);
    }
}

/// Takes one file off the list (the file itself stays) and prunes its `path:*` category assignment.
pub fn forget(path: &Path) {
    forget_many(&[path.to_path_buf()]);
}

/// Takes multiple files off the list in a single JSON write and prunes their `path:*` category assignments.
pub fn forget_many(paths: &[PathBuf]) {
    if paths.is_empty() {
        return;
    }
    let norms: Vec<String> = paths.iter().map(|p| norm_path(p)).collect();
    let _g = IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut list) = load_for_write() else { return };
    let before = list.len();
    list.retain(|e| !norms.contains(&norm_path(&e.path)));
    if list.len() != before {
        save(&list);
    }
    crate::hd_categories::remove_paths(paths);
}

/// Updates the category tag stored on multiple finished entries in a single JSON write.
pub fn set_category_many(paths: &[PathBuf], category: Option<String>) {
    if paths.is_empty() {
        return;
    }
    let norms: Vec<String> = paths.iter().map(|p| norm_path(p)).collect();
    let _g = IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut list) = load_for_write() else { return };
    let mut changed = false;
    for e in &mut list {
        if norms.contains(&norm_path(&e.path)) && e.category != category {
            e.category = category.clone();
            changed = true;
        }
    }
    if changed {
        save(&list);
    }
}

/// Clears `category` from any finished entries referencing a deleted category ID.
pub fn clear_category(cat_id: &str) {
    let _g = IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut list) = load_for_write() else { return };
    let mut changed = false;
    for e in &mut list {
        if e.category.as_deref() == Some(cat_id) {
            e.category = None;
            changed = true;
        }
    }
    if changed {
        save(&list);
    }
}

/// Updates the path (and display name when it previously tracked the filename) of a finished entry after moving it.
pub fn relocate(old_path: &Path, new_path: PathBuf) {
    let _g = IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut list) = load_for_write() else { return };
    let mut changed = false;
    let old_norm = norm_path(old_path);
    let old_fname = old_path.file_name().map(|n| n.to_string_lossy().into_owned());
    let new_name = new_path.file_name().map(|n| n.to_string_lossy().into_owned());
    for e in &mut list {
        if norm_path(&e.path) == old_norm {
            e.path = new_path.clone();
            // Preserve custom/torrent titles; only update name when it tracked the old basename.
            if !e.torrent || old_fname.as_deref().is_some_and(|f| e.name.eq_ignore_ascii_case(f)) {
                if let Some(ref n) = new_name {
                    e.name = n.clone();
                }
            }
            changed = true;
        }
    }
    if changed {
        save(&list);
    }
}

/// Empties the list (the files stay) and prunes all `path:*` category assignments.
pub fn clear() {
    let _g = IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    save(&[]);
    crate::hd_categories::clear_paths();
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(path: &str, at: i64) -> Entry {
        Entry { name: path.into(), path: PathBuf::from(path), size: 1, source: String::new(), torrent: false, finished_ms: at, category: None }
    }

    #[test]
    fn the_newest_comes_first_and_a_file_is_listed_once() {
        let list = with_entry(with_entry(Vec::new(), e("a", 1)), e("b", 2));
        assert_eq!(list.iter().map(|x| x.name.as_str()).collect::<Vec<_>>(), ["b", "a"]);
        let list = with_entry(list, e("a", 3));
        assert_eq!(list.iter().map(|x| (x.name.as_str(), x.finished_ms)).collect::<Vec<_>>(), [("a", 3), ("b", 2)]);
        let many = (0..MAX + 10).fold(Vec::new(), |l, i| with_entry(l, e(&i.to_string(), i as i64)));
        assert_eq!(many.len(), MAX);
        assert_eq!(many[0].name, (MAX + 9).to_string());
    }
}
