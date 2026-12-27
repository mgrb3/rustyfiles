//! Choosing which files of a torrent to download: the torrent's folders as a tree with check boxes (a folder's box ticks or clears
//! everything in it, and shows when only part of it is ticked), in a list that draws only the rows on the screen.
//!
//! The files can be sorted by name, type or size and filtered by name, type or least size. It is a window of its own ([`open_window`]):
//! a download started from the browser asks without a folder window.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc::Sender;

use gpui::*;
use rf_ui::input::{InputEvent, InputState};
use rf_ui::{FluentBuilder as _, Icon, IconName as L, h_flex, v_flex};

use crate::t;
use crate::theme::{self, Palette};

// ------------------------------------------------------------------ sorting & filtering (pure)

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SortCol {
    Name,
    FileType,
    Size,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SizeUnit {
    Mb,
    Gb,
    Kb,
}

impl SizeUnit {
    pub(crate) fn next(self) -> Self {
        match self {
            Self::Mb => Self::Gb,
            Self::Gb => Self::Kb,
            Self::Kb => Self::Mb,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Mb => "MB",
            Self::Gb => "GB",
            Self::Kb => "KB",
        }
    }

    pub(crate) fn multiplier(self) -> u64 {
        let base: u64 = if rf_core::format::is_decimal_sizes() { 1000 } else { 1024 };
        match self {
            Self::Kb => base,
            Self::Mb => base * base,
            Self::Gb => base * base * base,
        }
    }
}

/// Compares `bytes` against `min_bytes` with a 0.5% display-rounding tolerance so a file or folder
/// displayed as e.g. `10.7 GB` (3-significant-digit rounding) still matches an entered `10700 MB`.
pub(crate) fn size_meets_min(bytes: u64, min_bytes: u64) -> bool {
    if min_bytes == 0 {
        return true;
    }
    let tol = min_bytes / 200;
    bytes >= min_bytes.saturating_sub(tol)
}

pub(crate) fn digits_only(text: &str) -> String {
    text.chars().filter(|c| c.is_ascii_digit()).collect()
}

pub(crate) fn parse_min_size(text: &str, unit: SizeUnit) -> u64 {
    let clean = digits_only(text);
    clean.parse::<u64>().unwrap_or(0).saturating_mul(unit.multiplier())
}

/// Parses an integer MB filter text (e.g. `"50"` -> `50 * 1024 * 1024` bytes; empty/invalid/`"0"` -> `0`).
#[cfg(test)]
pub(crate) fn parse_min_mb(text: &str) -> u64 {
    parse_min_size(text, SizeUnit::Mb)
}

/// Uppercase file extension (e.g. `"MKV"`, `"SRT"`), or `None` for extensionless files, dotfiles like `".gitignore"`,
/// and non-extension suffixes containing spaces, punctuation, or longer than 12 characters.
pub(crate) fn file_ext(name: &str) -> Option<String> {
    let (stem, ext) = name.rsplit_once('.')?;
    let trimmed = ext.trim();
    if trimmed.is_empty()
        || trimmed.len() > 12
        || !trimmed.bytes().all(|b| b.is_ascii_alphanumeric())
        || stem.is_empty()
    {
        return None;
    }
    Some(trimmed.to_ascii_uppercase())
}

pub(crate) fn file_type_label(name: &str, is_folder: bool) -> String {
    if is_folder {
        t!("Klasör").to_string()
    } else {
        file_ext(name).unwrap_or_else(|| "—".to_string())
    }
}

// ------------------------------------------------------------------ the tree (pure)

/// One row of the tree: a folder or a file.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Node {
    pub name: String,
    pub depth: usize,
    /// The files under it (a file: itself), as a range of `Tree::order`: a folder's files are next to each other there.
    pub files: std::ops::Range<usize>,
    /// A folder: the index of the first node after its subtree (to skip it when it is closed). A file: `None`.
    pub end: Option<usize>,
    pub bytes: u64,
}

impl Node {
    pub fn is_folder(&self) -> bool {
        self.end.is_some()
    }
}

/// What a folder's box shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mark {
    None,
    Some,
    All,
}

pub(crate) struct Tree {
    /// Original file list `(path, bytes)` retained so sorting can rebuild the tree cleanly.
    raw_files: Vec<(String, u64)>,
    /// The files' original indexes, sorted by directory structure and active sort order.
    pub order: Vec<usize>,
    pub nodes: Vec<Node>,
    /// Parallel to `nodes`: normalized folder path for folders (empty for files), preserving open/closed state across sorts.
    folder_paths: Vec<String>,
    /// By original index.
    pub checked: Vec<bool>,
    /// By node index (files: unused).
    pub open: Vec<bool>,
    /// By original index.
    pub sizes: Vec<u64>,
    pub sort_col: SortCol,
    pub sort_asc: bool,
}

fn parts(path: &str) -> Vec<&str> {
    path.split(['/', '\\']).filter(|s| !s.is_empty()).collect()
}

/// Returns `true` iff `files` has at least two entries and every file lives inside the same single top-level folder.
pub(crate) fn has_single_root_folder(files: &[(String, u64)]) -> bool {
    if files.len() <= 1 {
        return false;
    }
    let mut root: Option<&str> = None;
    for (path, _) in files {
        let segs = parts(path);
        if segs.len() < 2 {
            return false;
        }
        match root {
            None => root = Some(segs[0]),
            Some(r) if !r.eq_ignore_ascii_case(segs[0]) => return false,
            _ => {}
        }
    }
    root.is_some()
}

struct DirBuilder {
    name: String,
    path: String,
    bytes: u64,
    subdirs: HashMap<String, DirBuilder>,
    files: Vec<(usize, String, u64)>,
}

impl DirBuilder {
    fn new(name: String, path: String) -> Self {
        Self { name, path, bytes: 0, subdirs: HashMap::new(), files: Vec::new() }
    }

    fn insert(&mut self, orig_ix: usize, segs: &[&str], bytes: u64) {
        self.bytes = self.bytes.saturating_add(bytes);
        if segs.len() <= 1 {
            let fname = segs.first().map(|s| s.to_string()).unwrap_or_default();
            self.files.push((orig_ix, fname, bytes));
            return;
        }
        // Iterative descent avoids stack overflow on deeply nested `.torrent` paths.
        let mut cur = self;
        for &dir_name in &segs[..segs.len() - 1] {
            let dir_key = dir_name.to_ascii_lowercase();
            let child_path = if cur.path.is_empty() { dir_key.clone() } else { format!("{}/{dir_key}", cur.path) };
            cur = cur.subdirs.entry(dir_key).or_insert_with(|| DirBuilder::new(dir_name.to_string(), child_path));
            cur.bytes = cur.bytes.saturating_add(bytes);
        }
        let fname = segs[segs.len() - 1].to_string();
        cur.files.push((orig_ix, fname, bytes));
    }

    fn flatten(
        self,
        root_depth: Option<usize>,
        col: SortCol,
        asc: bool,
        open_map: Option<&HashMap<String, bool>>,
        order: &mut Vec<usize>,
        nodes: &mut Vec<Node>,
        folder_paths: &mut Vec<String>,
        open: &mut Vec<bool>,
    ) {
        enum Frame {
            Enter(DirBuilder, Option<usize>),
            Exit(usize),
            File(usize, String, u64, usize),
        }
        let mut stack = vec![Frame::Enter(self, root_depth)];
        while let Some(frame) = stack.pop() {
            match frame {
                Frame::Enter(dir_b, depth) => {
                    let dir_node = depth.map(|d| {
                        let node_ix = nodes.len();
                        let start_pos = order.len();
                        nodes.push(Node { name: dir_b.name, depth: d, files: start_pos..start_pos, end: Some(0), bytes: dir_b.bytes });
                        folder_paths.push(dir_b.path.clone());
                        open.push(open_map.and_then(|m| m.get(&dir_b.path).copied()).unwrap_or(false));
                        (node_ix, d + 1)
                    });
                    let child_depth = dir_node.map_or(0, |(_, d)| d);
                    if let Some((node_ix, _)) = dir_node {
                        stack.push(Frame::Exit(node_ix));
                    }
                    let mut files = dir_b.files;
                    files.sort_by(|a, b| {
                        let ord = match col {
                            SortCol::Name => rf_core::sort::natural_cmp(&a.1.to_lowercase(), &b.1.to_lowercase()),
                            SortCol::FileType => {
                                let ea = file_ext(&a.1).unwrap_or_default();
                                let eb = file_ext(&b.1).unwrap_or_default();
                                ea.cmp(&eb).then_with(|| rf_core::sort::natural_cmp(&a.1.to_lowercase(), &b.1.to_lowercase()))
                            }
                            SortCol::Size => a.2.cmp(&b.2).then_with(|| rf_core::sort::natural_cmp(&a.1.to_lowercase(), &b.1.to_lowercase())),
                        };
                        if asc { ord } else { ord.reverse() }
                    });
                    for (ix, name, bytes) in files.into_iter().rev() {
                        stack.push(Frame::File(ix, name, bytes, child_depth));
                    }
                    let mut dirs: Vec<DirBuilder> = dir_b.subdirs.into_values().collect();
                    dirs.sort_by(|a, b| {
                        let ord = match col {
                            SortCol::Name | SortCol::FileType => rf_core::sort::natural_cmp(&a.name.to_lowercase(), &b.name.to_lowercase()),
                            SortCol::Size => a.bytes.cmp(&b.bytes).then_with(|| rf_core::sort::natural_cmp(&a.name.to_lowercase(), &b.name.to_lowercase())),
                        };
                        if asc { ord } else { ord.reverse() }
                    });
                    for d in dirs.into_iter().rev() {
                        stack.push(Frame::Enter(d, Some(child_depth)));
                    }
                }
                Frame::File(ix, name, bytes, child_depth) => {
                    let pos = order.len();
                    order.push(ix);
                    nodes.push(Node { name, depth: child_depth, files: pos..pos + 1, end: None, bytes });
                    folder_paths.push(String::new());
                    open.push(false);
                }
                Frame::Exit(node_ix) => {
                    nodes[node_ix].files.end = order.len();
                    nodes[node_ix].end = Some(nodes.len());
                }
            }
        }
    }
}

fn build_nodes(
    raw_files: &[(String, u64)],
    col: SortCol,
    asc: bool,
    open_map: Option<&HashMap<String, bool>>,
) -> (Vec<usize>, Vec<Node>, Vec<String>, Vec<bool>) {
    let mut root = DirBuilder::new(String::new(), String::new());
    for (ix, (path, bytes)) in raw_files.iter().enumerate() {
        let p = parts(path);
        if p.is_empty() {
            root.bytes = root.bytes.saturating_add(*bytes);
            root.files.push((ix, path.clone(), *bytes));
        } else {
            root.insert(ix, &p, *bytes);
        }
    }
    let mut order = Vec::with_capacity(raw_files.len());
    let mut nodes = Vec::with_capacity(raw_files.len());
    let mut folder_paths = Vec::with_capacity(raw_files.len());
    let mut open = Vec::with_capacity(raw_files.len());
    root.flatten(None, col, asc, open_map, &mut order, &mut nodes, &mut folder_paths, &mut open);

    if open_map.is_none() {
        let top = nodes.iter().filter(|n| n.depth == 0).count();
        let mut i = if top == 1 { 0 } else { nodes.len() };
        while i < nodes.len() && nodes[i].is_folder() {
            open[i] = true;
            let end = nodes[i].end.expect("a folder");
            let children = (i + 1..end).filter(|&c| nodes[c].depth == nodes[i].depth + 1).count();
            if children != 1 {
                break;
            }
            i += 1;
        }
    }
    (order, nodes, folder_paths, open)
}

impl Tree {
    /// The tree of `files` (path inside the torrent, bytes), `suggested` ticked.
    pub fn new(files: &[(String, u64)], suggested: &[usize]) -> Tree {
        let raw_files = files.to_vec();
        let (order, nodes, folder_paths, open) = build_nodes(&raw_files, SortCol::Name, true, None);
        let mut checked = vec![false; files.len()];
        for &i in suggested {
            if let Some(c) = checked.get_mut(i) {
                *c = true;
            }
        }
        Tree {
            raw_files,
            order,
            nodes,
            folder_paths,
            checked,
            open,
            sizes: files.iter().map(|f| f.1).collect(),
            sort_col: SortCol::Name,
            sort_asc: true,
        }
    }

    /// Re-sorts sibling folders and files by `col` while preserving checked items and open/closed folder state.
    pub fn sort_by(&mut self, col: SortCol, asc: bool) {
        if self.sort_col == col && self.sort_asc == asc {
            return;
        }
        let open_map: HashMap<String, bool> = self
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| n.is_folder())
            .map(|(i, _)| (self.folder_paths[i].clone(), self.open[i]))
            .collect();
        let (order, nodes, folder_paths, open) = build_nodes(&self.raw_files, col, asc, Some(&open_map));
        self.order = order;
        self.nodes = nodes;
        self.folder_paths = folder_paths;
        self.open = open;
        self.sort_col = col;
        self.sort_asc = asc;
    }

    /// Unique uppercase extensions present in the torrent, sorted by count descending then name ascending.
    pub fn extensions(&self) -> Vec<(String, usize)> {
        let mut counts: HashMap<String, usize> = HashMap::new();
        for (path, _) in &self.raw_files {
            let name = parts(path).last().copied().unwrap_or(path.as_str());
            if let Some(ext) = file_ext(name) {
                *counts.entry(ext).or_insert(0) += 1;
            }
        }
        let mut list: Vec<(String, usize)> = counts.into_iter().collect();
        list.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        list
    }

    /// The nodes shown, top to bottom: everything not inside a closed folder.
    pub fn rows(&self) -> Vec<usize> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < self.nodes.len() {
            out.push(i);
            i = match self.nodes[i].end {
                Some(end) if !self.open[i] => end,
                _ => i + 1,
            };
        }
        out
    }

    pub fn folder_path(&self, node: usize) -> &str {
        self.folder_paths.get(node).map(String::as_str).unwrap_or("")
    }

    pub fn all_folder_paths(&self) -> HashSet<String> {
        self.nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| n.is_folder())
            .map(|(i, _)| self.folder_paths[i].clone())
            .collect()
    }

    pub fn set_all_open(&mut self, open: bool) {
        for (i, n) in self.nodes.iter().enumerate() {
            if n.is_folder() {
                self.open[i] = open;
            }
        }
    }

    pub fn apply_open_map(&mut self, map: &HashMap<String, bool>) {
        for (i, n) in self.nodes.iter().enumerate() {
            if n.is_folder()
                && let Some(&is_open) = map.get(&self.folder_paths[i])
            {
                self.open[i] = is_open;
            }
        }
    }

    /// Returns a bool mask indexed by original file index (`0..sizes.len()`) marking every file matching the filter.
    /// - `name_query` matches against either the file's name OR any ancestor folder name.
    /// - `ext_filter` matches the file's uppercase extension.
    /// - `min_size` matches strictly per file using [`size_meets_min`].
    pub fn matching_files(&self, name_query: &str, ext_filter: Option<&str>, min_size: u64) -> Vec<bool> {
        let q = name_query.trim().to_lowercase();
        let ext = ext_filter.map(|e| e.to_ascii_uppercase());
        let mut matched = vec![false; self.sizes.len()];
        if q.is_empty() && ext.is_none() && min_size == 0 {
            matched.fill(true);
            return matched;
        }
        let mut stack: Vec<(usize, bool)> = Vec::new(); // (node_idx, name_hit)
        for (i, node) in self.nodes.iter().enumerate() {
            while stack.len() > node.depth {
                stack.pop();
            }
            if node.is_folder() {
                let anc_name_hit = stack.last().is_some_and(|s| s.1);
                let name_hit = anc_name_hit || (!q.is_empty() && node.name.to_lowercase().contains(&q));
                stack.push((i, name_hit));
                continue;
            }
            let anc_name_hit = stack.last().is_some_and(|s| s.1);
            let name_ok = q.is_empty() || anc_name_hit || node.name.to_lowercase().contains(&q);
            let ext_ok = ext.as_deref().is_none_or(|want| file_ext(&node.name).as_deref() == Some(want));
            let size_ok = min_size == 0 || size_meets_min(node.bytes, min_size);
            if name_ok && ext_ok && size_ok {
                for &f in &self.order[node.files.clone()] {
                    if let Some(slot) = matched.get_mut(f) {
                        *slot = true;
                    }
                }
            }
        }
        matched
    }

    /// Returns visible tree node indices for a precomputed `matched` mask, respecting `filter_closed` folder paths
    /// so folders can be folded and unfolded freely during search.
    pub fn visible_rows_filtered(&self, matched: &[bool], filter_closed: &HashSet<String>) -> Vec<usize> {
        let mut keep = vec![false; self.nodes.len()];
        let mut stack: Vec<usize> = Vec::new();
        for (i, node) in self.nodes.iter().enumerate() {
            while stack.len() > node.depth {
                stack.pop();
            }
            if node.is_folder() {
                stack.push(i);
                continue;
            }
            let is_match = self.order[node.files.clone()].iter().any(|&f| matched.get(f).copied().unwrap_or(false));
            if is_match {
                keep[i] = true;
                for &anc in &stack {
                    keep[anc] = true;
                }
            }
        }
        let mut out = Vec::new();
        let mut i = 0;
        while i < self.nodes.len() {
            if !keep[i] {
                i = self.nodes[i].end.unwrap_or(i + 1);
                continue;
            }
            out.push(i);
            i = match self.nodes[i].end {
                Some(end) if filter_closed.contains(&self.folder_paths[i]) => end,
                _ => i + 1,
            };
        }
        out
    }

    /// Rows matching the active filters (all matching folders unfolded).
    #[cfg(test)]
    pub fn visible_rows(&self, name_query: &str, ext_filter: Option<&str>, min_size: u64) -> Vec<usize> {
        let q = name_query.trim();
        if q.is_empty() && ext_filter.is_none() && min_size == 0 {
            return self.rows();
        }
        let matched = self.matching_files(q, ext_filter, min_size);
        self.visible_rows_filtered(&matched, &HashSet::new())
    }

    pub fn mark(&self, node: usize) -> Mark {
        let r = self.nodes[node].files.clone();
        let on = self.order[r.clone()].iter().filter(|&&f| self.checked[f]).count();
        if on == 0 {
            Mark::None
        } else if on == r.len() {
            Mark::All
        } else {
            Mark::Some
        }
    }

    /// Check mark state considering only files where `matched[f]` is true.
    pub fn mark_filtered(&self, node: usize, matched: &[bool]) -> Mark {
        let mut total = 0usize;
        let mut on = 0usize;
        for &f in &self.order[self.nodes[node].files.clone()] {
            if matched.get(f).copied().unwrap_or(false) {
                total += 1;
                if self.checked[f] {
                    on += 1;
                }
            }
        }
        if on == 0 || total == 0 {
            Mark::None
        } else if on == total {
            Mark::All
        } else {
            Mark::Some
        }
    }

    /// A click on a box: a file flips; a folder ticks everything in it, or clears it when all of it is ticked.
    pub fn toggle(&mut self, node: usize) {
        let to = self.mark(node) != Mark::All;
        for &f in &self.order[self.nodes[node].files.clone()] {
            self.checked[f] = to;
        }
    }

    /// Toggles only matching files under `node` (never touching hidden non-matching files during search).
    pub fn toggle_filtered(&mut self, node: usize, matched: &[bool]) {
        let to = self.mark_filtered(node, matched) != Mark::All;
        for &f in &self.order[self.nodes[node].files.clone()] {
            if matched.get(f).copied().unwrap_or(false) {
                self.checked[f] = to;
            }
        }
    }

    /// Returns the original file indices under `node` that satisfy `matched`.
    pub fn matched_files_under(&self, node: usize, matched: &[bool]) -> Vec<usize> {
        self.order[self.nodes[node].files.clone()]
            .iter()
            .copied()
            .filter(|&f| matched.get(f).copied().unwrap_or(false))
            .collect()
    }

    pub fn set_all(&mut self, on: bool) {
        self.checked.iter_mut().for_each(|c| *c = on);
    }

    /// Ticks or clears every file where `matched[f]` is true.
    pub fn set_matched(&mut self, matched: &[bool], on: bool) {
        for (f, &m) in matched.iter().enumerate() {
            if m && let Some(c) = self.checked.get_mut(f) {
                *c = on;
            }
        }
    }

    /// Ticks or clears only the file nodes present in `rows` (used for Select all / Select none while filtered).
    #[cfg(test)]
    pub fn set_filtered(&mut self, rows: &[usize], on: bool) {
        let mut seen = HashSet::new();
        for &n in rows {
            if let Some(node) = self.nodes.get(n)
                && !node.is_folder()
            {
                for &f in &self.order[node.files.clone()] {
                    if seen.insert(f) {
                        self.checked[f] = on;
                    }
                }
            }
        }
    }

    /// The bytes of the ticked files.
    pub fn chosen_bytes(&self) -> u64 {
        self.checked.iter().zip(&self.sizes).filter(|(c, _)| **c).map(|(_, b)| *b).sum()
    }

    /// What is still to be written of the ticked files, with `there` bytes of each on the disk already.
    pub fn missing_bytes(&self, there: &[u64]) -> u64 {
        let held = there.iter().copied().chain(std::iter::repeat(0));
        self.checked.iter().zip(&self.sizes).zip(held).filter(|((c, _), _)| **c).map(|((_, b), t)| b.saturating_sub(t)).sum()
    }

    /// The count of ticked files without allocating a `Vec`.
    pub fn chosen_count(&self) -> usize {
        self.checked.iter().filter(|c| **c).count()
    }

    /// The ticked files' original indexes, in their original order.
    pub fn chosen(&self) -> Vec<usize> {
        (0..self.checked.len()).filter(|&i| self.checked[i]).collect()
    }
}

// ------------------------------------------------------------------ the standalone choice window

static CHOICE_WINDOWS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

struct ChoiceWindowGuard;

impl ChoiceWindowGuard {
    fn new() -> Self {
        CHOICE_WINDOWS.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self
    }
}

impl Drop for ChoiceWindowGuard {
    fn drop(&mut self) {
        CHOICE_WINDOWS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// Whether any standalone torrent file chooser window is currently open.
pub fn window_open(_cx: &App) -> bool {
    CHOICE_WINDOWS.load(std::sync::atomic::Ordering::Acquire) > 0
}

struct ChoiceWindow {
    view: Entity<ChoiceView>,
    glass: crate::glass_watch::WindowGlass,
    _guard: ChoiceWindowGuard,
}

impl Render for ChoiceWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);
        self.glass.sync(
            crate::theme::window_glass(),
            p.dark,
            crate::theme::cleartype_material(WindowBackgroundAppearance::MicaBackdrop),
            window,
            cx,
            |w: &mut ChoiceWindow| &mut w.glass,
        );
        v_flex()
            .size_full()
            .bg(p.content_bg)
            .child(
                p.title_bar(
                    theme::TITLEBAR_H,
                    h_flex().gap_2().items_center().text_xs().text_color(p.text_secondary).child("hyperdownload").into_any_element(),
                ),
            )
            .child(div().flex_1().min_h_0().child(self.view.clone()))
    }
}

/// Opens the torrent file chooser as a standalone window (without opening a File Explorer window).
/// Multiple torrent choosers can stay open concurrently without cancelling each other.
pub fn open_window(
    name: String,
    files: Vec<(String, u64)>,
    suggested: Vec<usize>,
    initial_category: Option<String>,
    auto_reason: Option<String>,
    default_dir: PathBuf,
    reply: Sender<Option<(Vec<usize>, Option<String>, PathBuf)>>,
    cx: &mut App,
) {
    let prev_fg = crate::hyperdownload::current_external_foreground_hwnd();
    let guard = ChoiceWindowGuard::new();
    let bounds = WindowBounds::centered(None, size(px(760.), px(620.)), cx);
    let options = WindowOptions {
        window_bounds: Some(bounds),
        window_min_size: Some(size(px(560.), px(440.))),
        focus: true,
        show: true,
        window_background: theme::cleartype_material(WindowBackgroundAppearance::MicaBackdrop),
        ..rf_ui::title_bar::window_options()
    };
    let opened = cx.open_window(options, move |window, cx| {
        window.set_window_title("hyperdownload");
        crate::glass::keep_out_of_capture(crate::look::window::hwnd_of(window));
        window.on_window_should_close(cx, move |_, cx| {
            if prev_fg != 0 && CHOICE_WINDOWS.load(std::sync::atomic::Ordering::Acquire) <= 1 {
                crate::hyperdownload::restore_foreground_hwnd(prev_fg);
            }
            cx.defer(|cx| {
                if !crate::workspace::any_main_window(cx) && !window_open(cx) && !crate::hyperdownload::standalone_window_open() {
                    crate::last_window::settle(cx, false);
                }
            });
            true
        });
        let view = cx.new(|cx| ChoiceView::new(name, files, suggested, initial_category, auto_reason, default_dir, reply, prev_fg, window, cx));
        let focus = view.read(cx).focus.clone();
        window.focus(&focus, cx);
        cx.new(|_| ChoiceWindow { view, glass: Default::default(), _guard: guard })
    });
    cx.spawn(async move |cx| match opened.await {
        Ok(h) => {
            let _ = cx.update(|cx| {
                let _ = h.update(cx, |_, window, _| {
                    let hwnd = crate::look::window::hwnd_of(window);
                    rf_win::window::reveal_workspace(hwnd);
                    if hwnd == 0 || rf_win::switcher::activate::activate(&mut rf_win::switcher::activate::Win32Ops, hwnd) == rf_win::switcher::activate::Outcome::Gone {
                        window.activate_window();
                    }
                });
            });
        }
        Err(e) => {
            log::warn!("torrent choice window: {e:#}");
        }
    })
    .detach();
}

struct ChoiceView {
    tree: Tree,
    extensions: Vec<(String, usize)>,
    name: SharedString,
    categories: Vec<crate::hd_categories::Category>,
    selected_cat: Option<String>,
    auto_reason: Option<SharedString>,
    default_dir: PathBuf,
    current_dir: PathBuf,
    cached_free: (PathBuf, Option<u64>),
    /// The torrent's files, and what of each lies in the folder of the first field already (`None` while it is looked up).
    files: std::sync::Arc<Vec<(String, u64)>>,
    cached_there: (PathBuf, Option<Vec<u64>>),
    user_picked_dir: bool,
    needs_subfolder_option: bool,
    default_subfolder_ok: bool,
    use_subfolder: bool,
    subfolder_input: Entity<InputState>,
    search: Entity<InputState>,
    ext_filter: Option<String>,
    min_mb: Entity<InputState>,
    size_unit: SizeUnit,
    filter_closed: HashSet<String>,
    last_filter_key: (String, Option<String>, u64),
    prev_fg: isize,
    reply: Option<Sender<Option<(Vec<usize>, Option<String>, PathBuf)>>>,
    error: Option<SharedString>,
    scroll: UniformListScrollHandle,
    focus: FocusHandle,
    _subfolder_sub: Subscription,
    _search_sub: Subscription,
    _min_mb_sub: Subscription,
}

impl ChoiceView {
    #[allow(clippy::too_many_arguments)]
    fn new(
        name: String,
        files: Vec<(String, u64)>,
        suggested: Vec<usize>,
        initial_category: Option<String>,
        auto_reason: Option<String>,
        default_dir: PathBuf,
        reply: Sender<Option<(Vec<usize>, Option<String>, PathBuf)>>,
        prev_fg: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let cat_store = crate::hd_categories::load_arc();
        let (auto_cat, auto_reason) = if let Some(id) = initial_category.filter(|id| cat_store.find(id).is_some()) {
            (Some(id), auto_reason)
        } else if let Some((cat, kw)) = cat_store.match_keyword(&name) {
            (Some(cat.id.clone()), Some(kw))
        } else {
            let largest = files.iter().max_by_key(|(_, b)| *b).map(|(p, _)| p.as_str()).unwrap_or(&name);
            if let Some((cat, ext)) = cat_store.match_extension_with_reason(largest) {
                (Some(cat.id.clone()), Some(ext))
            } else if let Some(last_id) = cat_store.last_category.as_deref().filter(|id| cat_store.find(id).is_some()) {
                (Some(last_id.to_string()), Some(t!("Son kullanılan").to_string()))
            } else {
                (None, None)
            }
        };
        let categories = cat_store.categories.clone();
        let selected_cat = auto_cat;
        let selected_cat_obj = selected_cat.as_deref().and_then(|id| categories.iter().find(|c| c.id == id));
        let current_dir = selected_cat_obj
            .and_then(|c| c.folder.clone())
            .unwrap_or_else(|| default_dir.clone());
        let needs_subfolder_option = files.len() > 1 && !has_single_root_folder(&files);
        let default_subfolder = crate::hyperdownload::sanitize_filename_component(&name).unwrap_or_default();
        let default_subfolder_ok = crate::hyperdownload::safe_filename_component(default_subfolder.trim()).is_some();
        let use_subfolder = match selected_cat_obj.map(|c| c.subfolder_mode.as_str()) {
            Some("always") if files.len() > 1 && default_subfolder_ok => true,
            Some("flat") => false,
            _ => needs_subfolder_option && default_subfolder_ok,
        };
        let subfolder_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder(t!("Alt klasör adı"));
            s.set_value(default_subfolder, window, cx);
            s
        });
        let _subfolder_sub = cx.subscribe_in(&subfolder_input, window, |this: &mut Self, _, ev: &InputEvent, _, cx| {
            if let InputEvent::Change = ev {
                this.error = None;
                cx.notify();
            }
        });
        let tree = Tree::new(&files, &suggested);
        let extensions = tree.extensions();
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(t!("Ada göre filtrele…")));
        let _search_sub = cx.subscribe_in(&search, window, |_, _, ev: &InputEvent, _, cx| {
            if let InputEvent::Change = ev {
                cx.notify();
            }
        });
        let min_mb = cx.new(|cx| InputState::new(window, cx).placeholder("Min"));
        let _min_mb_sub = cx.subscribe_in(&min_mb, window, |_, state, ev: &InputEvent, window, cx| {
            if let InputEvent::Change = ev {
                let raw = state.read(cx).value().to_string();
                let cleaned = digits_only(&raw);
                if cleaned != raw {
                    state.update(cx, |s, cx| s.set_value(cleaned, window, cx));
                }
                cx.notify();
            }
        });
        let cached_free = (PathBuf::new(), None);
        Self {
            tree,
            extensions,
            name: name.into(),
            categories,
            selected_cat,
            auto_reason: auto_reason.map(Into::into),
            default_dir,
            current_dir,
            cached_free,
            files: std::sync::Arc::new(files),
            cached_there: (PathBuf::new(), None),
            user_picked_dir: false,
            needs_subfolder_option,
            default_subfolder_ok,
            use_subfolder,
            subfolder_input,
            search,
            ext_filter: None,
            min_mb,
            size_unit: SizeUnit::Mb,
            filter_closed: HashSet::new(),
            last_filter_key: (String::new(), None, 0),
            prev_fg,
            reply: Some(reply),
            error: None,
            scroll: UniformListScrollHandle::new(),
            focus: cx.focus_handle(),
            _subfolder_sub,
            _search_sub,
            _min_mb_sub,
        }
    }

    fn answer(&mut self, chosen: Option<(Vec<usize>, Option<String>, PathBuf)>) {
        if let Some(tx) = self.reply.take() {
            let _ = tx.send(chosen);
        }
    }

    fn close_view(&mut self, confirmed: bool, window: &mut Window, cx: &mut App) {
        let prev_fg = self.prev_fg;
        let bring = confirmed && crate::hyperdownload::brings_to_front(cx);
        let last_choice = CHOICE_WINDOWS.load(std::sync::atomic::Ordering::Acquire) <= 1;
        window.remove_window();
        if bring {
            cx.spawn(async move |cx| {
                cx.background_executor().timer(std::time::Duration::from_millis(60)).await;
                let _ = cx.update(crate::hyperdownload::reveal_downloads);
            })
            .detach();
        } else {
            if prev_fg != 0 && last_choice {
                crate::hyperdownload::restore_foreground_hwnd(prev_fg);
            }
            cx.spawn(async move |cx| {
                cx.background_executor().timer(std::time::Duration::from_millis(30)).await;
                let _ = cx.update(|cx| crate::last_window::settle(cx, false));
            })
            .detach();
        }
    }

    fn min_bytes(&self, cx: &App) -> u64 {
        parse_min_size(&self.min_mb.read(cx).value(), self.size_unit)
    }

    fn filter_key(&self, cx: &App) -> (String, Option<String>, u64) {
        (self.search.read(cx).value().trim().to_lowercase(), self.ext_filter.clone(), self.min_bytes(cx))
    }

    fn toggle_sort(&mut self, col: SortCol, cx: &mut Context<Self>) {
        let asc = if self.tree.sort_col == col { !self.tree.sort_asc } else { col != SortCol::Size };
        self.tree.sort_by(col, asc);
        cx.notify();
    }

    fn effective_dir(&self, cx: &App) -> PathBuf {
        if self.use_subfolder {
            let raw = self.subfolder_input.read(cx).value();
            if let Some(clean) = crate::hyperdownload::safe_filename_component(raw.trim()) {
                return self.current_dir.join(clean);
            }
        }
        self.current_dir.clone()
    }

    /// The free space of `dir`, looked up in the background: a category's folder may be on a share that is asleep.
    fn free_bytes(&mut self, dir: &std::path::Path, cx: &mut Context<Self>) -> Option<u64> {
        if self.cached_free.0 != dir {
            self.cached_free = (dir.to_path_buf(), None);
            let dir = dir.to_path_buf();
            cx.spawn(async move |this, cx| {
                let look = dir.clone();
                let free = cx.background_executor().spawn(async move { crate::hyperdownload::free_disk_space(&look) }).await;
                let _ = this.update(cx, |v, cx| {
                    if v.cached_free.0 == dir {
                        v.cached_free.1 = free;
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        self.cached_free.1
    }

    /// What is still to be written of the ticked files into the folder chosen now; `None` until the folder was looked at, in the
    /// background as above.
    fn missing_bytes(&mut self, cx: &mut Context<Self>) -> Option<u64> {
        let dir = self.effective_dir(cx);
        if self.cached_there.0 != dir {
            self.cached_there = (dir.clone(), None);
            let (name, files) = (self.name.clone(), self.files.clone());
            cx.spawn(async move |this, cx| {
                let look = dir.clone();
                let there = cx.background_executor().spawn(async move { crate::hyperdownload::torrent_bytes_there(&name, &files, &look) }).await;
                let _ = this.update(cx, |v, cx| {
                    if v.cached_there.0 == dir {
                        v.cached_there.1 = Some(there);
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        self.cached_there.1.as_ref().map(|there| self.tree.missing_bytes(there))
    }

    fn download(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let chosen = self.tree.chosen();
        if chosen.is_empty() {
            self.error = Some(t!("En az bir dosya seçin").into());
            cx.notify();
            return;
        }
        let dir = if self.use_subfolder {
            let raw = self.subfolder_input.read(cx).value().to_string();
            let Some(clean) = crate::hyperdownload::safe_filename_component(raw.trim()) else {
                self.error = Some(t!("Geçerli bir klasör adı girin").into());
                cx.notify();
                return;
            };
            self.current_dir.join(clean)
        } else {
            self.current_dir.clone()
        };
        // (not known yet: the download looks once more before it starts)
        if let Some(need) = self.missing_bytes(cx)
            && let Some(free) = self.free_bytes(&self.current_dir.clone(), cx)
            && need > free
        {
            self.error = Some(
                t!("{dir} konumunda yeterli alan yok: {need} gerekiyor, {free} boş.")
                    .replace("{dir}", &dir.display().to_string())
                    .replace("{need}", &rf_core::format::size(need))
                    .replace("{free}", &rf_core::format::size(free))
                    .into(),
            );
            cx.notify();
            return;
        }
        let cat = self.selected_cat.clone();
        let last_cat = cat.clone();
        cx.background_executor().spawn(async move { crate::hd_categories::remember_last_category(last_cat.as_deref()) }).detach();
        self.answer(Some((chosen, cat, dir)));
        self.close_view(true, window, cx);
    }

    fn render_rows(&mut self, rows: &[usize], matched: &[bool], range: std::ops::Range<usize>, filtered: bool, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let p = Palette::for_window(window);
        let mut out = Vec::new();
        for r in range {
            let Some(&n) = rows.get(r) else { break };
            let node = &self.tree.nodes[n];
            let folder = node.is_folder();
            let fpath = self.tree.folder_path(n).to_string();
            let mark = if filtered { self.tree.mark_filtered(n, matched) } else { self.tree.mark(n) };
            let open = if filtered { !self.filter_closed.contains(&fpath) } else { self.tree.open[n] };
            let on = mark != Mark::None;
            let ftype = file_type_label(&node.name, folder);
            let box_el = div()
                .size(px(16.))
                .flex_shrink_0()
                .rounded(px(4.))
                .border_1()
                .border_color(if on { p.accent } else { p.border })
                .flex()
                .items_center()
                .justify_center()
                .when(on, |d| d.bg(p.accent))
                .when(mark == Mark::All, |d| d.child(Icon::new(L::Check).size(px(12.)).text_color(p.accent_text)))
                .when(mark == Mark::Some, |d| d.child(Icon::new(L::Minus).size(px(12.)).text_color(p.accent_text)));
            let fpath_chev = fpath.clone();
            let chevron = div()
                .id(("tc-chev", n))
                .size(px(18.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(4.))
                .when(folder, |d| {
                    d.hover(|s| s.bg(p.hover))
                        .child(Icon::new(if open { L::ChevronDown } else { L::ChevronRight }).size(px(14.)).text_color(p.text_secondary))
                        .on_click(cx.listener(move |v, _, _, cx| {
                            cx.stop_propagation();
                            if filtered {
                                if !v.filter_closed.remove(&fpath_chev) {
                                    v.filter_closed.insert(fpath_chev.clone());
                                }
                            } else {
                                v.tree.open[n] = !v.tree.open[n];
                            }
                            cx.notify();
                        }))
                });
            let matched_click: Vec<bool> = if filtered { matched.to_vec() } else { Vec::new() };
            out.push(
                h_flex()
                    .id(("tc-row", n))
                    .w_full()
                    .h(px(30.))
                    .pl(px(8. + 18. * node.depth as f32))
                    .pr_2()
                    .gap_2()
                    .items_center()
                    .cursor_pointer()
                    .rounded(theme::RADIUS_SM)
                    .hover(|s| s.bg(p.hover))
                    .child(chevron)
                    .child(box_el)
                    .child(Icon::new(if folder { L::Folder } else { L::File }).size(px(15.)).text_color(if folder { p.accent } else { p.text_secondary }))
                    .child(div().flex_1().min_w_0().truncate().text_sm().child(node.name.clone()))
                    .child(div().w(px(76.)).flex_shrink_0().truncate().text_xs().text_color(p.text_secondary).child(ftype))
                    .child(div().w(px(88.)).flex_shrink_0().text_right().text_xs().text_color(p.text_secondary).child(rf_core::format::size(node.bytes)))
                    .on_click(cx.listener(move |v, _, _, cx| {
                        if filtered {
                            v.tree.toggle_filtered(n, &matched_click);
                        } else {
                            v.tree.toggle(n);
                        }
                        v.error = None;
                        cx.notify();
                    }))
                    .into_any_element(),
            );
        }
        out
    }
}

impl Drop for ChoiceView {
    fn drop(&mut self) {
        self.answer(None);
    }
}

impl Render for ChoiceView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);
        let fkey = self.filter_key(cx);
        if fkey != self.last_filter_key {
            self.last_filter_key = fkey.clone();
            self.filter_closed.clear();
        }
        let filtered = !fkey.0.is_empty() || fkey.1.is_some() || fkey.2 > 0;
        let matched = self.tree.matching_files(&fkey.0, fkey.1.as_deref(), fkey.2);
        let rows = if filtered {
            self.tree.visible_rows_filtered(&matched, &self.filter_closed)
        } else {
            self.tree.rows()
        };
        let n = rows.len();
        let chosen_count = self.tree.chosen_count();
        let bytes = self.tree.chosen_bytes();
        // Query/cache volume free space by `self.current_dir` (never by the typed subfolder name) so typing doesn't hit Win32 per keystroke.
        let base_dir = self.current_dir.clone();
        let free = self.free_bytes(&base_dir, cx);
        let not_enough = free.zip(self.missing_bytes(cx)).is_some_and(|(free, need)| need > free);
        let summary = format!("{chosen_count} / {} · {}", self.tree.checked.len(), rf_core::format::size(bytes));
        let rows_for_list = rows.clone();
        let matched_for_list = matched.clone();
        let list = uniform_list("tc-list", n, cx.processor(move |this, range, window, cx| this.render_rows(&rows_for_list, &matched_for_list, range, filtered, window, cx)))
            .track_scroll(&self.scroll)
            .flex_1()
            .px_2();
        let small = |id: &'static str, label: SharedString| {
            div().id(id).px_2().py_1().rounded(theme::RADIUS_SM).text_xs().cursor_pointer().bg(p.hover).hover(|s| s.bg(p.border)).child(label)
        };
        let button = |id: &'static str, label: SharedString, primary: bool| {
            div()
                .id(id)
                .px_4()
                .py_1p5()
                .rounded(theme::RADIUS_SM)
                .text_sm()
                .cursor_pointer()
                .when(primary, |d| d.bg(p.accent).text_color(p.accent_text).border_2().border_color(transparent_black()))
                .when(!primary, |d| d.bg(p.hover))
                .when(primary, |d| d.hover(|s| p.dialog_primary_hover(s)).active(|s| s.bg(p.dialog_colored_button(p.accent, true))))
                .when(!primary, |d| d.hover(|s| s.bg(p.dialog_button_hover())).active(|s| s.bg(p.dialog_button_pressed())))
                .child(label)
        };
        let sort_arrow = |col: SortCol| -> &'static str {
            if self.tree.sort_col == col {
                if self.tree.sort_asc { " ↑" } else { " ↓" }
            } else {
                ""
            }
        };
        let col_hdr = |id: &'static str, label: &'static str, col: SortCol| {
            let active = self.tree.sort_col == col;
            h_flex()
                .id(id)
                .gap_0p5()
                .items_center()
                .cursor_pointer()
                .text_xs()
                .font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                .text_color(if active { p.accent } else { p.text_secondary })
                .hover(|s| s.text_color(p.text))
                .child(label)
                .child(sort_arrow(col))
        };
        let matched_for_all = matched.clone();
        let matched_for_none = matched;
        let card = v_flex()
            .id("torrent-choice")
            .size_full()
            .bg(p.content_bg)
            .overflow_hidden()
            .text_color(p.text)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                v_flex()
                    .px_4()
                    .pt_4()
                    .pb_2()
                    .gap_1()
                    .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).truncate().child(self.name.clone()))
                    .child(div().text_sm().text_color(p.text_secondary).child(t!("İndirilecek dosyaları seçin"))),
            )
            .when(!self.categories.is_empty(), |d| {
                let none_on = self.selected_cat.is_none();
                let hover = p.hover;
                let mut bar = h_flex()
                    .px_4()
                    .pb_2()
                    .gap_1p5()
                    .items_center()
                    .flex_wrap()
                    .child(div().text_xs().text_color(p.text_secondary).mr_1().child(t!("Kategori")))
                    .when_some(self.auto_reason.clone(), |el, reason| {
                        el.child(
                            div()
                                .h(px(20.))
                                .px_2()
                                .mr_1()
                                .flex()
                                .items_center()
                                .rounded_full()
                                .border_1()
                                .border_color(p.accent.opacity(0.45))
                                .bg(p.accent.opacity(0.10))
                                .text_xs()
                                .text_color(p.accent)
                                .child(t!("Otomatik: {rule}").replace("{rule}", &reason)),
                        )
                    })
                    .child(
                        div()
                            .id("tc-cat-none")
                            .h(px(24.))
                            .px_2p5()
                            .flex()
                            .items_center()
                            .rounded_full()
                            .border_1()
                            .border_color(if none_on { p.accent.opacity(0.65) } else { p.divider })
                            .bg(if none_on { p.accent.opacity(0.14) } else { transparent_black() })
                            .text_xs()
                            .text_color(if none_on { p.accent } else { p.text_secondary })
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover))
                            .child(t!("Yok"))
                            .on_click(cx.listener(|v, _, _, cx| {
                                v.selected_cat = None;
                                v.auto_reason = None;
                                v.use_subfolder = v.needs_subfolder_option && v.default_subfolder_ok;
                                if !v.user_picked_dir {
                                    v.current_dir = v.default_dir.clone();
                                }
                                cx.notify();
                            })),
                    );
                for (ci, cat) in self.categories.iter().enumerate() {
                    let active = self.selected_cat.as_deref() == Some(cat.id.as_str());
                    let c_hsla = crate::hd_categories::color_hsla(cat.color);
                    let id = cat.id.clone();
                    let folder = cat.folder.clone();
                    let sub_mode = cat.subfolder_mode.clone();
                    bar = bar.child(
                        h_flex()
                            .id(("tc-cat", ci))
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
                            .child(div().size(px(8.)).rounded_full().bg(c_hsla).flex_shrink_0())
                            .child(cat.name.clone())
                            .on_click(cx.listener(move |v, _, _, cx| {
                                v.selected_cat = Some(id.clone());
                                v.auto_reason = None;
                                v.use_subfolder = match sub_mode.as_str() {
                                    "always" if v.tree.checked.len() > 1 && v.default_subfolder_ok => true,
                                    "flat" => false,
                                    _ => v.needs_subfolder_option && v.default_subfolder_ok,
                                };
                                if !v.user_picked_dir {
                                    v.current_dir = folder.clone().unwrap_or_else(|| v.default_dir.clone());
                                }
                                cx.notify();
                            })),
                    );
                }
                d.child(bar)
            })
            .child({
                let hover = p.dialog_button_hover();
                let pressed = p.dialog_button_pressed();
                let preview_dir = self.effective_dir(cx).display().to_string();
                let sub_on = self.use_subfolder;
                v_flex()
                    .px_4()
                    .pb_2()
                    .gap_1p5()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .h(px(30.))
                                    .px_2p5()
                                    .gap_2()
                                    .items_center()
                                    .rounded(theme::RADIUS_SM)
                                    .border_1()
                                    .border_color(p.border)
                                    .bg(p.hover.opacity(0.45))
                                    .child(Icon::new(L::Folder).size(px(14.)).text_color(p.text_secondary))
                                    .child(div().flex_1().min_w_0().truncate().text_xs().text_color(p.text).child(preview_dir)),
                            )
                            .when(self.needs_subfolder_option || self.use_subfolder, |d| {
                                d.child(
                                    h_flex()
                                        .id("tc-subfolder-toggle")
                                        .h(px(30.))
                                        .px_2p5()
                                        .gap_1p5()
                                        .flex_shrink_0()
                                        .items_center()
                                        .rounded(theme::RADIUS_SM)
                                        .border_1()
                                        .border_color(if sub_on { p.accent.opacity(0.7) } else { p.border })
                                        .bg(if sub_on { p.accent.opacity(0.14) } else { p.hover })
                                        .text_xs()
                                        .text_color(if sub_on { p.accent } else { p.text })
                                        .cursor_pointer()
                                        .hover(move |s| s.bg(hover))
                                        .active(move |s| s.bg(pressed))
                                        .child(Icon::new(L::FolderPlus).size(px(13.)).text_color(if sub_on { p.accent } else { p.text_secondary }))
                                        .child(t!("Alt klasör oluştur"))
                                        .on_click(cx.listener(|v, _, window, cx| {
                                            v.use_subfolder = !v.use_subfolder;
                                            if v.use_subfolder {
                                                v.subfolder_input.update(cx, |s, cx| s.focus(window, cx));
                                            }
                                            v.error = None;
                                            cx.notify();
                                        })),
                                )
                            })
                            .child(
                                h_flex()
                                    .id("tc-pick-dir")
                                    .h(px(30.))
                                    .px_2p5()
                                    .gap_1p5()
                                    .flex_shrink_0()
                                    .items_center()
                                    .rounded(theme::RADIUS_SM)
                                    .border_1()
                                    .border_color(p.border)
                                    .bg(p.hover)
                                    .text_xs()
                                    .text_color(p.text)
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(hover))
                                    .active(move |s| s.bg(pressed))
                                    .child(Icon::new(L::FolderOpen).size(px(13.)).text_color(p.text_secondary))
                                    .child(t!("Klasör seç…"))
                                    .on_click(cx.listener(|_, _, window, cx| {
                                        let weak = cx.entity().downgrade();
                                        let (tx, rx) = futures::channel::oneshot::channel::<Option<PathBuf>>();
                                        rf_win::sta::run(move |owner| {
                                            let _ = tx.send(rf_win::dialogs::pick(owner, t!("İndirmenin kaydedileceği klasörü seçin"), rf_win::dialogs::Pick::Folder));
                                        });
                                        window
                                            .spawn(cx, async move |cx| {
                                                if let Ok(Some(picked)) = rx.await {
                                                    let _ = cx.update(|_, cx| {
                                                        let _ = weak.update(cx, |v, cx| {
                                                            v.current_dir = picked;
                                                            v.user_picked_dir = true;
                                                            cx.notify();
                                                        });
                                                    });
                                                }
                                            })
                                            .detach();
                                    })),
                            ),
                    )
                    .when(self.use_subfolder, |d| {
                        d.child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(div().text_xs().text_color(p.text_secondary).flex_shrink_0().child(t!("Alt klasör adı")))
                                .child(
                                    h_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .h(px(30.))
                                        .px_2()
                                        .items_center()
                                        .rounded(theme::RADIUS_SM)
                                        .bg(p.hover.opacity(0.6))
                                        .border_1()
                                        .border_color(p.accent.opacity(0.6))
                                        .child(crate::text_menu::input(&self.subfolder_input).appearance(false).flex_1()),
                                ),
                        )
                    })
            })
            .child(
                v_flex()
                    .px_4()
                    .pb_2()
                    .gap_2()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .h(px(30.))
                                    .px_2()
                                    .gap_1p5()
                                    .items_center()
                                    .rounded(theme::RADIUS_SM)
                                    .bg(p.hover.opacity(0.6))
                                    .border_1()
                                    .border_color(p.border)
                                    .child(Icon::new(L::Search).size(px(14.)).text_color(p.text_secondary))
                                    .child(crate::text_menu::input(&self.search).appearance(false).flex_1()),
                            )
                            .child(
                                h_flex()
                                    .w(px(164.))
                                    .h(px(30.))
                                    .pl_2()
                                    .pr_1()
                                    .gap_1p5()
                                    .flex_shrink_0()
                                    .items_center()
                                    .rounded(theme::RADIUS_SM)
                                    .border_1()
                                    .border_color(if self.min_bytes(cx) > 0 { p.accent.opacity(0.7) } else { p.border })
                                    .bg(p.hover.opacity(0.6))
                                    .child(div().text_xs().text_color(p.text_secondary).flex_shrink_0().child("≥"))
                                    .child(crate::text_menu::input(&self.min_mb).appearance(false).flex_1())
                                    .child(
                                        div()
                                            .id("tc-size-unit")
                                            .h(px(22.))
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
                                            .hover(|s| s.bg(p.border))
                                            .tooltip(|_, cx| rf_ui::tooltip::label(t!("Birim değiştir (MB → GB → KB)"), cx))
                                            .child(self.size_unit.label())
                                            .on_click(cx.listener(|v, _, _, cx| {
                                                v.size_unit = v.size_unit.next();
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    )
                    .when(self.extensions.len() > 1, |d| {
                        let all_on = self.ext_filter.is_none();
                        let hover = p.hover;
                        let mut chips = h_flex().gap_1().items_center().flex_wrap().child(
                            div()
                                .id("tc-ext-all")
                                .h(px(22.))
                                .px_2()
                                .flex()
                                .items_center()
                                .rounded_full()
                                .border_1()
                                .border_color(if all_on { p.accent.opacity(0.65) } else { p.divider })
                                .bg(if all_on { p.accent.opacity(0.14) } else { transparent_black() })
                                .text_xs()
                                .text_color(if all_on { p.accent } else { p.text_secondary })
                                .cursor_pointer()
                                .hover(move |s| s.bg(hover))
                                .child(t!("Tümü"))
                                .on_click(cx.listener(|v, _, _, cx| {
                                    v.ext_filter = None;
                                    cx.notify();
                                })),
                        );
                        for (ei, (ext, count)) in self.extensions.iter().take(12).enumerate() {
                            let active = self.ext_filter.as_deref() == Some(ext.as_str());
                            let want = ext.clone();
                            chips = chips.child(
                                div()
                                    .id(("tc-ext", ei))
                                    .h(px(22.))
                                    .px_2()
                                    .flex()
                                    .items_center()
                                    .rounded_full()
                                    .border_1()
                                    .border_color(if active { p.accent.opacity(0.65) } else { p.divider })
                                    .bg(if active { p.accent.opacity(0.14) } else { transparent_black() })
                                    .text_xs()
                                    .text_color(if active { p.accent } else { p.text_secondary })
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(hover))
                                    .child(format!("{ext} ({count})"))
                                    .on_click(cx.listener(move |v, _, _, cx| {
                                        v.ext_filter = if v.ext_filter.as_deref() == Some(want.as_str()) { None } else { Some(want.clone()) };
                                        cx.notify();
                                    })),
                            );
                        }
                        d.child(chips)
                    }),
            )
            .child(
                h_flex()
                    .px_4()
                    .pb_2()
                    .gap_2()
                    .items_center()
                    .child(small("tc-all", t!("Tümünü seç").into()).on_click(cx.listener(move |v, _, _, cx| {
                        if filtered {
                            v.tree.set_matched(&matched_for_all, true);
                        } else {
                            v.tree.set_all(true);
                        }
                        v.error = None;
                        cx.notify();
                    })))
                    .child(small("tc-none", t!("Seçimi kaldır").into()).on_click(cx.listener(move |v, _, _, cx| {
                        if filtered {
                            v.tree.set_matched(&matched_for_none, false);
                        } else {
                            v.tree.set_all(false);
                        }
                        cx.notify();
                    })))
                    .child(small("tc-expand-all", t!("Tümünü genişlet").into()).on_click(cx.listener(move |v, _, _, cx| {
                        if filtered {
                            v.filter_closed.clear();
                        } else {
                            v.tree.set_all_open(true);
                        }
                        cx.notify();
                    })))
                    .child(small("tc-collapse-all", t!("Tümünü daralt").into()).on_click(cx.listener(move |v, _, _, cx| {
                        if filtered {
                            v.filter_closed = v.tree.all_folder_paths();
                        } else {
                            v.tree.set_all_open(false);
                        }
                        cx.notify();
                    })))
                    .child(div().flex_1())
                    .child(div().text_xs().text_color(if not_enough { p.danger } else { p.text_secondary }).child(summary))
                    .when_some(free, |d, f| {
                        d.child(
                            div()
                                .text_xs()
                                .text_color(if not_enough { p.danger } else { p.text_secondary })
                                .child(format!("· {}", t!("Boş: {size}").replace("{size}", &rf_core::format::size(f)))),
                        )
                    }),
            )
            .child(
                v_flex()
                    .mx_4()
                    .flex_1()
                    .min_h_0()
                    .rounded(theme::RADIUS_SM)
                    .border_1()
                    .border_color(p.border)
                    .bg(p.card_bg)
                    .overflow_hidden()
                    .child(
                        h_flex()
                            .h(px(28.))
                            .pl(px(58.))
                            .pr_4()
                            .gap_2()
                            .items_center()
                            .border_b_1()
                            .border_color(p.divider)
                            .bg(p.hover.opacity(0.4))
                            .child(col_hdr("tc-sort-name", t!("Ad"), SortCol::Name).flex_1().min_w_0().on_click(cx.listener(|v, _, _, cx| v.toggle_sort(SortCol::Name, cx))))
                            .child(col_hdr("tc-sort-type", t!("Tür"), SortCol::FileType).w(px(76.)).flex_shrink_0().on_click(cx.listener(|v, _, _, cx| v.toggle_sort(SortCol::FileType, cx))))
                            .child(col_hdr("tc-sort-size", t!("Boyut"), SortCol::Size).w(px(88.)).flex_shrink_0().justify_end().on_click(cx.listener(|v, _, _, cx| v.toggle_sort(SortCol::Size, cx)))),
                    )
                    .child(div().flex_1().min_h_0().flex().flex_col().py_1().child(list)),
            )
            .child(
                h_flex()
                    .p_4()
                    .gap_2()
                    .items_center()
                    .children(self.error.clone().map(|e| div().flex_1().text_sm().text_color(p.danger).child(e)))
                    .when(self.error.is_none(), |d| d.child(div().flex_1()))
                    .child(button("tc-cancel", t!("İptal").into(), false).on_click(cx.listener(|v, _, window, cx| {
                        v.answer(None);
                        v.close_view(false, window, cx);
                    })))
                    .child(button("tc-download", t!("İndir").into(), true).on_click(cx.listener(|v, _, window, cx| v.download(window, cx)))),
            );

        let root = div()
            .id("torrent-choice-layer")
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(|v, ev: &KeyDownEvent, window, cx| {
                let search_focused = v.search.read(cx).focus_handle(cx).is_focused(window);
                let size_focused = v.min_mb.read(cx).focus_handle(cx).is_focused(window);
                let subfolder_focused = v.use_subfolder && v.subfolder_input.read(cx).focus_handle(cx).is_focused(window);
                let input_focused = search_focused || size_focused || subfolder_focused;
                match ev.keystroke.key.as_str() {
                    "escape" => {
                        cx.stop_propagation();
                        if search_focused && !v.search.read(cx).value().is_empty() {
                            v.search.update(cx, |s, cx| s.set_value("", window, cx));
                            cx.notify();
                            return;
                        }
                        if size_focused && !v.min_mb.read(cx).value().is_empty() {
                            v.min_mb.update(cx, |s, cx| s.set_value("", window, cx));
                            cx.notify();
                            return;
                        }
                        if subfolder_focused {
                            window.focus(&v.focus, cx);
                            return;
                        }
                        v.answer(None);
                        v.close_view(false, window, cx);
                    }
                    "enter" if !input_focused => {
                        cx.stop_propagation();
                        v.download(window, cx);
                    }
                    _ => {}
                }
            }));

        root.size_full().child(card)
    }
}

#[cfg(test)]
mod tests {
    use super::{Mark, SortCol, Tree, file_ext};

    fn files(paths: &[&str]) -> Vec<(String, u64)> {
        paths.iter().map(|p| (p.to_string(), 10)).collect()
    }

    fn names(t: &Tree) -> Vec<String> {
        t.rows().iter().map(|&n| format!("{}{}", "  ".repeat(t.nodes[n].depth), t.nodes[n].name)).collect()
    }

    /// HyperDownload issue 4: the files as folders, folders first, natural order.
    #[test]
    fn a_torrents_files_become_a_tree() {
        let f = files(&["Show/S01/E10.mkv", "Show/S01/E2.mkv", "Show/readme.txt", "Show/S02/E1.mkv"]);
        let mut t = Tree::new(&f, &[0, 1, 2, 3]);
        t.open.iter_mut().for_each(|o| *o = true);
        assert_eq!(names(&t), ["Show", "  S01", "    E2.mkv", "    E10.mkv", "  S02", "    E1.mkv", "  readme.txt"]);
        assert_eq!(t.nodes[0].bytes, 40);
    }

    #[test]
    fn a_folder_opens_down_to_where_it_branches_and_hides_its_rows_when_closed() {
        let f = files(&["Show/S01/E1.mkv", "Show/S02/E1.mkv"]);
        let mut t = Tree::new(&f, &[]);
        assert_eq!(names(&t), ["Show", "  S01", "  S02"], "the single top folder is open, the season folders closed");
        t.open[0] = false;
        assert_eq!(names(&t), ["Show"]);
    }

    #[test]
    fn a_folders_box_ticks_or_clears_all_of_it_and_shows_a_part() {
        let f = files(&["A/x", "A/y", "B/z"]);
        let mut t = Tree::new(&f, &[0]);
        let a = 0;
        assert_eq!(t.mark(a), Mark::Some);
        t.toggle(a);
        assert_eq!(t.mark(a), Mark::All);
        assert_eq!(t.chosen(), [0, 1]);
        t.toggle(a);
        assert_eq!(t.mark(a), Mark::None);
        t.set_all(true);
        assert_eq!(t.chosen(), [0, 1, 2]);
        assert_eq!(t.chosen_bytes(), 30);
        assert_eq!(t.missing_bytes(&[]), 30);
        assert_eq!(t.missing_bytes(&vec![4; t.checked.len()]), 30 - 4 * t.chosen_count() as u64);
    }

    #[test]
    fn several_things_at_the_top_start_closed() {
        let t = Tree::new(&files(&["Extras/a.jpg", "Extras/b.jpg", "Season 1/e1.mkv", "readme.txt"]), &[]);
        assert_eq!(names(&t), ["Extras", "Season 1", "readme.txt"]);
    }

    #[test]
    fn a_torrent_of_one_file_and_backslashes_work() {
        let t = Tree::new(&files(&["movie.mkv"]), &[0]);
        assert_eq!(names(&t), ["movie.mkv"]);
        let t = Tree::new(&files(&[r"Pack\a.txt", r"Pack\b.txt"]), &[]);
        assert_eq!(names(&t), ["Pack", "  a.txt", "  b.txt"]);
    }

    #[test]
    fn file_ext_handles_normal_missing_and_dotfiles() {
        assert_eq!(file_ext("ep1.mkv").as_deref(), Some("MKV"));
        assert_eq!(file_ext("archive.tar.gz").as_deref(), Some("GZ"));
        assert_eq!(file_ext("file.nsp").as_deref(), Some("NSP"));
        assert_eq!(file_ext("pack.7z").as_deref(), Some("7Z"));
        assert_eq!(file_ext("deck.pptx").as_deref(), Some("PPTX"));
        assert_eq!(file_ext("[Naruto-Kun.Hu] Toriko 001-006 [1080p]"), None);
        assert_eq!(file_ext("foo.bar baz"), None);
        assert_eq!(file_ext("foo.thisextensioniswaytoolong"), None);
        assert_eq!(file_ext("README"), None);
        assert_eq!(file_ext(".gitignore"), None);
        assert_eq!(file_ext("trailing."), None);
        assert_eq!(super::parse_min_mb(""), 0);
        assert_eq!(super::parse_min_mb("0"), 0);
        assert_eq!(super::parse_min_mb("abc"), 0);
        assert_eq!(super::parse_min_mb("50"), 50 * 1024 * 1024);
        assert_eq!(super::parse_min_mb(" 250 "), 250 * 1024 * 1024);
    }

    #[test]
    fn sort_by_name_type_and_size_preserves_checked_and_open_state() {
        let f = vec![
            ("Pack/b.txt".into(), 50),
            ("Pack/a.srt".into(), 500),
            ("Pack/c.mkv".into(), 200),
        ];
        let mut t = Tree::new(&f, &[1]);
        // Pack is open by default; close it and verify sort keeps it closed.
        t.sort_by(SortCol::Size, false);
        let row_names: Vec<&str> = t.rows().iter().map(|&i| t.nodes[i].name.as_str()).collect();
        assert_eq!(row_names, vec!["Pack", "a.srt", "c.mkv", "b.txt"]);
        assert_eq!(t.chosen(), vec![1]);

        t.sort_by(SortCol::FileType, true);
        let row_names: Vec<&str> = t.rows().iter().map(|&i| t.nodes[i].name.as_str()).collect();
        assert_eq!(row_names, vec!["Pack", "c.mkv", "a.srt", "b.txt"]);

        t.open[0] = false;
        t.sort_by(SortCol::Name, false);
        assert_eq!(t.rows().len(), 1, "closed folder stays closed across sort");
        assert_eq!(t.chosen(), vec![1]);
    }

    #[test]
    fn extensions_and_visible_rows_filter_properly() {
        let f = vec![
            ("Show/S01/ep1.mkv".into(), 500),
            ("Show/S01/ep1.srt".into(), 20),
            ("Show/S02/ep2.mkv".into(), 100),
            ("Show/readme.txt".into(), 5),
        ];
        let mut t = Tree::new(&f, &[]);
        assert_eq!(t.extensions(), vec![("MKV".into(), 2), ("SRT".into(), 1), ("TXT".into(), 1)]);

        // Filter by extension (auto-expands closed season folders).
        let mkv = t.visible_rows("", Some("MKV"), 0);
        let mkv_names: Vec<&str> = mkv.iter().map(|&i| t.nodes[i].name.as_str()).collect();
        assert_eq!(mkv_names, vec!["Show", "S01", "ep1.mkv", "S02", "ep2.mkv"]);

        // Select only filtered rows.
        t.set_filtered(&mkv, true);
        assert_eq!(t.chosen(), vec![0, 2]);

        // Filter by name + min size.
        let big = t.visible_rows("ep", None, 200);
        let big_names: Vec<&str> = big.iter().map(|&i| t.nodes[i].name.as_str()).collect();
        assert_eq!(big_names, vec!["Show", "S01", "ep1.mkv"]);
    }

    #[test]
    fn ten_thousand_files_are_quick() {
        let paths: Vec<String> = (0..10_000).map(|i| format!("Big/part{}/file{i}.bin", i / 100)).collect();
        let f: Vec<(String, u64)> = paths.iter().map(|p| (p.clone(), 1)).collect();
        let t0 = std::time::Instant::now();
        let mut t = Tree::new(&f, &(0..10_000).collect::<Vec<_>>());
        t.toggle(0);
        let _ = t.rows();
        let _ = t.chosen_bytes();
        assert!(t0.elapsed() < std::time::Duration::from_millis(500), "{:?}", t0.elapsed());
        assert_eq!(t.chosen().len(), 0);
    }

    #[test]
    fn size_unit_cycles_and_filters_digits_only() {
        use super::{SizeUnit, digits_only, parse_min_size};
        assert_eq!(SizeUnit::Mb.next(), SizeUnit::Gb);
        assert_eq!(SizeUnit::Gb.next(), SizeUnit::Kb);
        assert_eq!(SizeUnit::Kb.next(), SizeUnit::Mb);
        assert_eq!(digits_only("12a.3b4 MB"), "1234");
        assert_eq!(parse_min_size("2", SizeUnit::Kb), 2 * 1024);
        assert_eq!(parse_min_size("3", SizeUnit::Mb), 3 * 1024 * 1024);
        assert_eq!(parse_min_size("4", SizeUnit::Gb), 4 * 1024 * 1024 * 1024);
        assert_eq!(parse_min_size("1.5x", SizeUnit::Mb), 15 * 1024 * 1024);
        assert_eq!(parse_min_size("abc", SizeUnit::Gb), 0);
    }

    #[test]
    fn has_single_root_folder_detects_flat_and_mixed_layouts() {
        use super::has_single_root_folder;
        assert!(!has_single_root_folder(&[]));
        assert!(!has_single_root_folder(&[("Show/ep1.mkv".into(), 1)]));
        assert!(!has_single_root_folder(&[("ep1.mkv".into(), 1), ("ep2.mkv".into(), 2)]));
        assert!(!has_single_root_folder(&[("A/ep1.mkv".into(), 1), ("B/ep2.mkv".into(), 2)]));
        assert!(!has_single_root_folder(&[("Pack/ep1.mkv".into(), 1), ("readme.txt".into(), 2)]));
        assert!(has_single_root_folder(&[("Pack/ep1.mkv".into(), 1), ("Pack/ep2.mkv".into(), 2)]));
        assert!(has_single_root_folder(&[("Pack/S01/ep1.mkv".into(), 1), ("pack/S02/ep2.mkv".into(), 2)]));
    }

    #[test]
    fn filtered_folder_toggle_and_fold_and_rounding_tolerance() {
        let f = vec![
            ("Extras/ep1.mkv".into(), 6_000_000_000),
            ("Extras/clip2.mkv".into(), 5_488_000_000),
            ("Season 1/other.mkv".into(), 500_000_000),
        ];
        let mut t = Tree::new(&f, &[]);
        // Searching "ep1" matches only file 0; toggling root folder "Extras" must touch ONLY file 0!
        let m = t.matching_files("ep1", None, 0);
        assert_eq!(m, vec![true, false, false]);
        t.toggle_filtered(0, &m);
        assert_eq!(t.chosen(), vec![0], "non-matching clip2.mkv must stay unchecked");
        assert_eq!(t.mark_filtered(0, &m), Mark::All);
        assert_eq!(t.mark(0), Mark::Some);

        // Folding a folder while filtering hides its children.
        let mut closed = std::collections::HashSet::new();
        closed.insert(t.folder_path(0).to_string());
        let rows = t.visible_rows_filtered(&m, &closed);
        assert_eq!(rows, vec![0]);

        // Folder displayed as ~10.7 GB matches 10700 MB (with 0.5% display-rounding tolerance).
        let ten_point_seven_gb: u64 = 10_700 * 1024 * 1024;
        assert!(super::size_meets_min(11_488_000_000, ten_point_seven_gb));
        assert!(super::size_meets_min(ten_point_seven_gb.saturating_sub(ten_point_seven_gb / 400), ten_point_seven_gb));
        assert!(!super::size_meets_min(5_000_000_000, ten_point_seven_gb));
    }
}
