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
            // (a file that cannot be read as a list is kept beside it: the next download would write over it)
            let list: Vec<Entry> = serde_json::from_slice(&b).unwrap_or_else(|_| {
                let _ = std::fs::copy(&f, f.with_extension("json.broken"));
                Vec::new()
            });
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
        if crate::hd_categories::rename_retry(&tmp, &f).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    } else {
        let _ = std::fs::remove_file(&tmp);
    }
    GENERATION.fetch_add(1, Ordering::Relaxed);
}

/// `list` with `e` put first: an older entry for the same file goes, and the list keeps at most [`MAX`]. Also the files that fell off.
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

/// Follows a finished file that was moved: its path, and its name when that was the file's name.
pub fn relocate(old_path: &Path, new_path: PathBuf) {
    let _g = IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut list) = load_for_write() else { return };
    if relocate_in(&mut list, old_path, &new_path) {
        save(&list);
    }
}

fn relocate_in(list: &mut [Entry], old_path: &Path, new_path: &Path) -> bool {
    let name_of = |p: &Path| p.file_name().map(|n| n.to_string_lossy().into_owned());
    let old_name = name_of(old_path);
    let mut changed = false;
    for e in list.iter_mut().filter(|e| path_eq(&e.path, old_path)) {
        e.path = new_path.to_path_buf();
        // (a torrent's own title stays)
        if (!e.torrent || old_name.as_deref().is_some_and(|f| e.name.eq_ignore_ascii_case(f)))
            && let Some(n) = name_of(new_path)
        {
            e.name = n;
        }
        changed = true;
    }
    changed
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
        let with_entry = |list, e| with_entry_evicted(list, e).0;
        let list = with_entry(with_entry(Vec::new(), e("a", 1)), e("b", 2));
        assert_eq!(list.iter().map(|x| x.name.as_str()).collect::<Vec<_>>(), ["b", "a"]);
        let list = with_entry(list, e("a", 3));
        assert_eq!(list.iter().map(|x| (x.name.as_str(), x.finished_ms)).collect::<Vec<_>>(), [("a", 3), ("b", 2)]);
        let many = (0..MAX + 10).fold(Vec::new(), |l, i| with_entry(l, e(&i.to_string(), i as i64)));
        assert_eq!(many.len(), MAX);
        assert_eq!(many[0].name, (MAX + 9).to_string());
    }
    #[cfg(windows)]
    #[test]
    fn a_moved_file_keeps_its_entry_and_an_old_list_still_reads() {
        let mut list = vec![e("C:/DL/a.zip", 1), e("C:/DL/b.zip", 2)];
        list[0].name = "a.zip".into();
        list[1].torrent = true;
        list[1].name = "A title".into();
        assert!(relocate_in(&mut list, Path::new("c:/dl/A.zip"), Path::new("D:/new.zip")));
        assert_eq!((list[0].name.as_str(), list[0].path.as_path()), ("new.zip", Path::new("D:/new.zip")));
        assert!(relocate_in(&mut list, Path::new("C:/DL/b.zip"), Path::new("D:/b.zip")));
        assert_eq!(list[1].name, "A title");
        assert!(!relocate_in(&mut list, Path::new("C:/DL/c.zip"), Path::new("D:/c.zip")));
        // a list from before categories
        let old: Vec<Entry> = serde_json::from_str(r#"[{"name":"x","path":"C:/x","size":1,"source":"","torrent":false,"finished_ms":1}]"#).unwrap();
        assert_eq!(old[0].category, None);
    }
}
