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
use std::path::{Path, PathBuf};
use std::time::Duration;

use rf_ui::{Icon, IconName as L, tokens::icon};
use gpui::*;
use rf_core::format;
use rf_ui::{FluentBuilder as _, h_flex, v_flex};
use serde_json::{Value, json};

use crate::fluent_menu::{self, Item, Menu, MenuIcon};
use crate::hd_history::{self, Entry};
use crate::hyperdownload::Rpc;
use crate::t;
use crate::theme::{self, Palette};

/// The start argument (and the message to a running rustyfiles) that opens HyperDownload's window.
pub const LAUNCH_ARG: &str = "--downloads";

/// How often the add-on is asked.
const EVERY: Duration = Duration::from_millis(600);
/// How many speed readings the skyline keeps (a minute).
const HISTORY: usize = 100;
/// The piece map's cells.
const MAP_CELLS: usize = 120;

/// HyperDownload's ember (its logo's colour) and the hot cap of a writing connection.
pub fn ember() -> Hsla {
    rgb(0xff6a1a).into()
}
fn ember_hot() -> Hsla {
    rgb(0xffc59a).into()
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
    /// [start, end, written, a connection on it].
    pub segments: Vec<(u64, u64, u64, bool)>,
    /// '0'..='9' a cell (a torrent's).
    pub map: String,
    pub error: String,
    /// The file list waits for the user's choice.
    pub choosing: bool,
    /// A finished torrent that goes on sharing until its ratio or time limit (HyperDownload issue 5), and what it has sent.
    pub seeding: bool,
    pub uploaded: u64,
    pub eta: Option<u64>,
    /// A magnet whose file list is still asked of the peers (nothing to show in numbers yet).
    pub searching: bool,
    /// A torrent whose main file is a video or a sound rustyfiles can play: its number in the torrent (from 1) and its name, for
    /// Watch while it downloads.
    pub watch: Option<(usize, String)>,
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
        segments,
        map: v.get("hdMap").and_then(Value::as_str).unwrap_or_default().to_string(),
        error: v.get("errorMessage").and_then(Value::as_str).unwrap_or_default().to_string(),
        choosing: v.get("hdChoice").and_then(Value::as_bool) == Some(true),
        seeding: v.get("hdSeeding").and_then(Value::as_bool) == Some(true),
        uploaded: num(v, "uploadLength"),
        eta,
        searching: is_searching(v),
        watch: watchable(v),
    }
}

/// A torrent's main file when rustyfiles can play it while it downloads (its number from 1, its name). The Status Center's card
/// offered Watch only for a torrent rustyfiles itself had started; one a browser handed over (a magnet link) never got it (the
/// user, 2026-12-24: "it downloads the torrent but doesn't offer to play the video, as torwatch did"). Pure.
pub fn watchable(v: &Value) -> Option<(usize, String)> {
    if v.get("hdKind").and_then(Value::as_str) != Some("torrent") || v.get("hdSeeding").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let main = v.get("hdMainFile").and_then(Value::as_str).and_then(|m| m.parse::<usize>().ok()).filter(|m| *m > 0)?;
    let path = v.get("files")?.as_array()?.get(main - 1)?.get("path")?.as_str()?;
    let path = Path::new(path);
    if !rf_player::can_open(path) {
        return None;
    }
    Some((main, path.file_name()?.to_string_lossy().into_owned()))
}

/// The bar of a magnet still looking for its peers: a stripe that goes along it (still, with animations off), in place of an empty
/// "0 %" (the user, 2026-12-08: a magnet stood at "%0, 0 bayt" with no sign that anything was going on).
pub fn searching_bar(id: impl Into<ElementId>, p: &Palette) -> AnyElement {
    let stripe = div().absolute().top_0().h_full().w(relative(0.3)).rounded_full().bg(ember().opacity(0.7));
    let stripe = if crate::settings::animations() {
        stripe
            .with_animation(id, Animation::new(Duration::from_millis(1400)).repeat().with_easing(ease_in_out), |el, t| el.left(relative(t * 1.3 - 0.3)))
            .into_any_element()
    } else {
        stripe.left(relative(0.35)).into_any_element()
    };
    div().relative().h(px(6.)).w_full().rounded_full().overflow_hidden().bg(p.divider).child(stripe).into_any_element()
}

/// One look at the add-on: its downloads (torrents with their piece maps), or `None` when it is not running.
fn fetch(rpc: &Option<Rpc>) -> (Option<Rpc>, Option<Vec<Live>>) {
    let rpc = rpc.clone().filter(|r| r.call("aria2.getVersion", vec![]).is_ok()).or_else(crate::hyperdownload::running);
    let Some(r) = rpc else { return (None, None) };
    let mut all: Vec<Value> = Vec::new();
    for (m, p) in [("aria2.tellActive", vec![]), ("aria2.tellWaiting", vec![json!(0), json!(1000)])] {
        if let Ok(Value::Array(a)) = r.call(m, p) {
            all.extend(a);
        }
    }
    let list = all
        .iter()
        .map(|v| {
            let mut l = live_of(v);
            if l.torrent
                && let Ok(full) = r.call("aria2.tellStatus", vec![json!(l.gid)])
            {
                l.map = full.get("hdMap").and_then(Value::as_str).unwrap_or_default().to_string();
            }
            l
        })
        .collect();
    (Some(r), Some(list))
}

/// What to ask about the disk `folder` is on: its drive (`C:\`), and where there are no drive letters the folder itself, since
/// another disk can be mounted anywhere above it.
fn volume_root(folder: &std::path::Path) -> PathBuf {
    if cfg!(windows) { folder.components().take(1).collect::<PathBuf>().join("\\") } else { folder.to_path_buf() }
}

/// What the finished list needs from the disk: whether each file is still there, and the Downloads folder's free space.
fn look_at_disk(list: &[Entry]) -> (Vec<bool>, Option<u64>) {
    let there = list.iter().map(|e| e.path.exists()).collect();
    let free = dirs::download_dir().and_then(|d| {
        rf_win::volume::volume_info(&volume_root(&d)).ok().map(|v| v.free)
    });
    (there, free)
}

pub struct DownloadsView {
    rpc: Option<Rpc>,
    /// `None`: the add-on is not running.
    live: Option<Vec<Live>>,
    speeds: VecDeque<u64>,
    history: Vec<Entry>,
    there: Vec<bool>,
    selected: Option<PathBuf>,
    free: Option<u64>,
    history_gen: u64,
    /// In a window of its own (no "open in window" button then).
    windowed: bool,
    /// Download categories (name, colour, folder, rules), and the one the lists show alone.
    cat_store: std::sync::Arc<crate::hd_categories::Store>,
    cat_gen: u64,
    active_category: Option<String>,
    focus: FocusHandle,
    _watch: Task<()>,
}

impl DownloadsView {
    pub fn new(windowed: bool, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        cx.background_executor().spawn(async move { crate::hd_categories::prune_missing_paths() }).detach();
        let watch = cx.spawn(async move |this, cx| {
            loop {
                let Ok(rpc) = this.update(cx, |v, _| v.rpc.clone()) else { break };
                let (rpc, live) = cx.background_executor().spawn(async move { fetch(&rpc) }).await;
                let reload = this.update(cx, |v, cx| {
                    v.rpc = rpc;
                    let total: u64 = live.as_ref().map_or(0, |l| l.iter().map(|d| d.speed).sum());
                    // nothing downloading (all finished, cancelled or paused): the skyline goes, it does not stand on for a minute
                    // as if something were still running (HyperDownload issue 3)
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
                    if live != v.live || total > 0 || emptied {
                        v.live = live;
                        cx.notify();
                    }
                    let cats = (v.cat_gen != crate::hd_categories::generation()).then(crate::hd_categories::generation);
                    ((v.history_gen != hd_history::generation()).then(hd_history::generation), cats)
                });
                let Ok((reload, cats)) = reload else { break };
                if let Some(generation) = cats {
                    let store = cx.background_executor().spawn(async move { crate::hd_categories::load_arc() }).await;
                    let _ = this.update(cx, |v, cx| {
                        if v.active_category.as_ref().is_some_and(|id| store.find(id).is_none()) {
                            v.active_category = None;
                        }
                        v.cat_store = store;
                        v.cat_gen = generation;
                        cx.notify();
                    });
                }
                match reload {
                    Some(generation) => {
                        let (list, (there, free)) = cx
                            .background_executor()
                            .spawn(async move {
                                let list = hd_history::load();
                                let disk = look_at_disk(&list);
                                (list, disk)
                            })
                            .await;
                        let _ = this.update(cx, |v, cx| {
                            v.history = list;
                            v.there = there;
                            if v.selected.as_ref().is_some_and(|s| !v.history.iter().any(|e| &e.path == s)) {
                                v.selected = None;
                            }
                            v.free = free;
                            v.history_gen = generation;
                            cx.notify();
                        });
                    }
                    None => {}
                }
                cx.background_executor().timer(EVERY).await;
            }
        });
        DownloadsView { rpc: None, live: None, speeds: VecDeque::new(), history: Vec::new(), there: Vec::new(), selected: None, free: None, history_gen: 0, windowed, cat_store: Default::default(), cat_gen: 0, active_category: None, focus, _watch: watch }
    }

    /// The category of a row: a download's own, or the one its file kept.
    fn category_for_live(&self, d: &Live) -> Option<&crate::hd_categories::Category> {
        self.cat_store.for_gid(&d.gid)
    }

    /// Whether the lists show a row of this category now.
    fn shows(&self, cat: Option<&crate::hd_categories::Category>) -> bool {
        self.active_category.as_deref().is_none_or(|id| cat.is_some_and(|c| c.id == id))
    }

    /// The "Category" part of a row's menu: a category, none, and the row's site as a rule of one. `set` tags what the row is.
    fn category_items(&self, source: &str, tagged: bool, set: impl Fn(Option<String>) + Clone + Send + 'static) -> Vec<Item> {
        if self.cat_store.categories.is_empty() {
            return Vec::new();
        }
        let dot = |c: &crate::hd_categories::Category| MenuIcon::Dot(crate::hd_categories::color_hsla(c.color));
        let mut own: Vec<Item> = Vec::new();
        for c in &self.cat_store.categories {
            let (id, set) = (c.id.clone(), set.clone());
            own.push(Item::action(c.name.clone(), dot(c), move |_, cx| {
                let (id, set) = (id.clone(), set.clone());
                cx.background_executor().spawn(async move { set(Some(id)) }).detach();
            }));
        }
        if tagged {
            own.push(Item::Separator);
            own.push(Item::action(t!("Kategoriyi kaldır"), MenuIcon::Lucide(L::X), move |_, cx| {
                let set = set.clone();
                cx.background_executor().spawn(async move { set(None) }).detach();
            }));
        }
        let mut items = vec![Item::sub(t!("Kategori"), MenuIcon::Lucide(L::Tag), own)];
        if let Some(domain) = crate::hd_categories::extract_site_domain(source) {
            let mut sites: Vec<Item> = Vec::new();
            for c in &self.cat_store.categories {
                let (id, site) = (c.id.clone(), domain.clone());
                sites.push(Item::action(c.name.clone(), dot(c), move |_, cx| {
                    let (id, site) = (id.clone(), site.clone());
                    cx.background_executor()
                        .spawn(async move {
                            crate::hd_categories::add_url_rule(&id, &site);
                        })
                        .detach();
                }));
            }
            items.push(Item::sub(t!("Siteyi kategoriye ekle ({domain})").replace("{domain}", &domain), MenuIcon::Lucide(L::Globe), sites));
        }
        items
    }

    fn live_context_menu(&mut self, d: &Live, window: &mut Window, cx: &mut Context<Self>) {
        let gid = d.gid.clone();
        let items = self.category_items("", self.category_for_live(d).is_some(), move |id| crate::hd_categories::assign_gid(&gid, id.as_deref()));
        if !items.is_empty() {
            fluent_menu::show(Menu { quick: Vec::new(), items }, window.mouse_position(), window, cx);
        }
    }

    /// Double click: the selected finished download goes into the category; with nothing selected a new link is added to it.
    fn double_click_category(&mut self, cat: crate::hd_categories::Category, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(path) = self.selected.clone() {
            cx.background_executor().spawn(async move { crate::hd_categories::assign_path(&path, Some(&cat.id)) }).detach();
            return;
        }
        let dir = cat.folder.clone().or_else(|| crate::hyperdownload::download_folder(cx.global::<crate::settings::Settings>())).unwrap_or_default();
        crate::hyperdownload::ask_link_for_category(dir, Some(cat.id), window, cx);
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

    /// Selects a finished download row and moves keyboard focus to this view so Delete works right away.
    fn select_row(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.selected = Some(path);
        self.focus.focus(window, cx);
        cx.notify();
    }

    /// Removes one finished download from the list (leaving the file on disk).
    fn forget_entry(&mut self, path: &Path, cx: &mut Context<Self>) {
        hd_history::forget(path);
        remove_entry(&mut self.history, &mut self.there, &mut self.selected, path);
        cx.notify();
    }

    /// Removes a finished download's row and sends its file to the Recycle Bin, asking first per Settings → "Confirm before deleting".
    fn delete_entry(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        // (what the last look at the disk found: no file check on the interface thread)
        let there = self.history.iter().position(|e| e.path == path).and_then(|i| self.there.get(i).copied()).unwrap_or(true);
        if !there {
            self.forget_entry(&path, cx);
            return;
        }
        let pref = cx.global::<crate::settings::Settings>().confirm_delete;
        if !should_ask_recycle(pref, rf_win::recycle_settings::windows_asks_before_recycling()) {
            // reuse rustyfiles' Recycle Bin path so progress, undo and bin refresh behave like every other view
            crate::status_center::delete(cx, vec![path.clone()], false);
            self.forget_when_gone(path, cx);
            return;
        }
        let me = cx.entity().downgrade();
        let what = format!("\"{}\"", rf_core::history::display_name(&path));
        crate::prompt::show(
            t!("Geri dönüşüm kutusuna taşınsın mı?"),
            Some(format!("{what} {}", t!("geri dönüşüm kutusuna taşınacak."))),
            None,
            vec![
                crate::prompt::Button::new(t!("Sil"), crate::prompt::Kind::Primary, move |_, _, cx| {
                    crate::status_center::delete(cx, vec![path.clone()], false);
                    let _ = me.update(cx, |v, cx| v.forget_when_gone(path.clone(), cx));
                    Ok(())
                }),
                crate::prompt::Button::cancel(),
            ],
            window,
            cx,
        );
    }

    /// Takes the row away once its file has really left the disk. The recycle runs in the Status Center and can fail or be
    /// cancelled; forgetting the row first lost a file that was still there. Looked at off the interface thread for a while; a
    /// file still there after that keeps its row.
    fn forget_when_gone(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            for _ in 0..240 {
                cx.background_executor().timer(std::time::Duration::from_millis(500)).await;
                let p = path.clone();
                if !cx.background_executor().spawn(async move { p.exists() }).await {
                    let _ = this.update(cx, |v, cx| v.forget_entry(&path, cx));
                    return;
                }
            }
        })
        .detach();
    }

    /// Deletes the currently selected finished download to the Recycle Bin (returns false if nothing is selected).
    pub(crate) fn delete_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(path) = self.selected.clone() else { return false };
        self.delete_entry(path, window, cx);
        true
    }

    /// Opens the right-click menu for a finished download row.
    fn done_context_menu(&mut self, path: PathBuf, there: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.select_row(path.clone(), window, cx);
        let me = cx.entity().downgrade();
        let mut items = Vec::new();
        if there {
            let open = path.clone();
            items.push(Item::action(t!("Aç"), MenuIcon::Lucide(L::SquareArrowOutUpRight), move |_, cx| {
                crate::folder_view::open_in_background(open.clone(), cx);
            }));
            let show = path.clone();
            items.push(Item::action(t!("Klasörde göster"), MenuIcon::Lucide(L::FolderSearch), move |window, cx| {
                let (from, file) = (window.window_handle(), show.clone());
                cx.defer(move |cx| crate::workspace::show_in_folder_from(from, &file, cx));
            }));
            items.push(Item::Separator);
        }
        let (source, tagged) = (self.history.iter().find(|e| e.path == path).map(|e| e.source.clone()).unwrap_or_default(), self.cat_store.for_path(&path).is_some());
        let filed = path.clone();
        let own = self.category_items(&source, tagged, move |id| crate::hd_categories::assign_path(&filed, id.as_deref()));
        if !own.is_empty() {
            items.extend(own);
            items.push(Item::Separator);
        }
        let forget = path.clone();
        let me_forget = me.clone();
        items.push(Item::action(t!("Listeden kaldır"), MenuIcon::Lucide(L::X), move |_, cx| {
            if me_forget.update(cx, |v, cx| v.forget_entry(&forget, cx)).is_err() {
                hd_history::forget(&forget);
            }
        }));
        if there {
            let del = path;
            let delete = Item::action(t!("Dosyayı sil"), MenuIcon::Lucide(L::Trash), move |window, cx| {
                let _ = me.update(cx, |v, cx| v.delete_entry(del.clone(), window, cx));
            });
            items.push(delete.hint("Del"));
        }
        fluent_menu::show(Menu { quick: Vec::new(), items }, window.mouse_position(), window, cx);
    }

    /// Pauses, resumes or cancels one download (off the UI thread).
    /// Opens a torrent's file in DirectLook from the add-on's local stream, as the Status Center's Watch does.
    fn watch(&mut self, gid: String, file: usize, name: String, cx: &mut Context<Self>) {
        let Some(rpc) = self.rpc.clone() else { return };
        let gid2 = gid.clone();
        cx.spawn(async move |_, cx| {
            let url = cx
                .background_spawn(async move { rpc.call("hd.streamUrl", vec![json!(gid), json!(file.to_string())]).ok().and_then(|u| u.as_str().map(str::to_string)) })
                .await;
            let Some(url) = url else {
                log::warn!("downloads: the torrent's stream address did not come");
                return;
            };
            // (on the interface thread: sending grants DirectLook the foreground while we still hold it)
            let _ = cx.update(|cx| crate::hyperdownload::watch(&gid2, file, crate::look::stream::path(&url, &name), cx));
        })
        .detach();
    }

    fn command(&mut self, method: &'static str, gid: String, cx: &mut Context<Self>) {
        let Some(rpc) = self.rpc.clone() else { return };
        cx.background_executor()
            .spawn(async move {
                let _ = rpc.call(method, vec![json!(gid)]);
            })
            .detach();
    }

    /// The last minute's total speed: thin ember columns over one hairline, the newest at the right and the brightest. The scale has
    /// room above the fastest reading (a steady download is a calm plateau, not a wall), and never less than 1 MB/s (a trickle stays
    /// low).
    fn render_skyline(&self, p: &Palette) -> impl IntoElement {
        let max = (self.speeds.iter().copied().max().unwrap_or(0) as f32 * 1.35).max(1_048_576.0);
        let pad = HISTORY.saturating_sub(self.speeds.len());
        let n = self.speeds.len();
        let mut row = h_flex().size_full().items_end().gap(px(2.));
        for _ in 0..pad {
            row = row.child(div().flex_1());
        }
        for (i, &s) in self.speeds.iter().enumerate() {
            let f = (s as f32 / max).clamp(0.0, 1.0);
            let newest = i + 1 == n;
            row = row.child(if s == 0 {
                div().flex_1()
            } else {
                div().flex_1().h(relative(f.max(0.03))).rounded_t(px(1.5)).bg(ember().opacity(if newest { 0.95 } else { 0.22 + 0.38 * (i as f32 / n as f32) }))
            });
        }
        div().relative().h(px(36.)).w_full().child(div().absolute().bottom_0().left_0().right_0().h(px(1.)).bg(p.divider)).child(row)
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
        return div().h(px(6.)).w_full().rounded_full().bg(track).child(div().h_full().w(relative(f.clamp(0.0, 1.0))).rounded_full().bg(ember())).into_any_element();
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
            .bg(ember())
            .when(active && f < 1.0, |d| d.child(div().h_full().w(px(3.)).rounded_full().bg(ember_hot())));
        row = row.child(div().h_full().w(relative(share)).when(i < last, |d| d.pr(px(2.))).child(div().size_full().rounded_full().bg(track).child(fill)));
    }
    row.into_any_element()
}

/// A torrent's bar: its piece map, each cell as ember as the share of that stretch that has arrived.
pub fn map_bar(map: &str, total: u64, done: u64, p: &Palette) -> AnyElement {
    if map.is_empty() {
        return segment_bar(&[], total, done, p);
    }
    let cells: Vec<f32> = map.bytes().map(|b| f32::from(b.saturating_sub(b'0').min(9)) / 9.0).collect();
    let n = cells.len().min(MAP_CELLS).max(1);
    let mut row = h_flex().h(px(6.)).w_full().rounded_full().overflow_hidden().bg(p.divider);
    for f in cells.into_iter().take(n) {
        row = row.child(div().h_full().w(relative(1.0 / n as f32)).when(f > 0.0, |d| d.bg(ember().opacity(0.2 + 0.8 * f))));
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

/// A status object's bar.
pub fn shape_of(v: &Value) -> Shape {
    let l = live_of(v);
    if l.torrent { Shape::Map(v.get("hdMap").and_then(Value::as_str).unwrap_or_default().to_string(), l.total, l.done) } else { Shape::Segments(l.segments, l.total, l.done) }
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
        let p = Palette::for_window(window);
        let me = cx.entity().downgrade();
        let mut list = v_flex().id("dl-list").flex_1().min_h_0().overflow_y_scroll().px_3().pb_4();

        // --- what is downloading
        // a finished torrent that goes on sharing is a finished download: it lists under "Bitenler", not here
        let (seeding, live): (Vec<Live>, Vec<Live>) = self.live.clone().unwrap_or_default().into_iter().partition(|d| d.seeding);
        list = list.child(section_title(t!("İndiriliyor"), Some(live.len().to_string()), None, &p));
        if live.is_empty() {
            let line = if self.live.is_none() { t!("hyperdownload şu an çalışmıyor: bir indirme başlayınca kendiliğinden açılır.") } else { t!("Şu an inen bir şey yok. Bir bağlantıyı herhangi bir klasöre yapıştırın ya da buradan ekleyin.") };
            list = list.child(div().px_2().py_3().text_sm().text_color(p.text_secondary).child(line));
        }
        for d in live.iter().filter(|d| self.shows(self.category_for_live(d))) {
            list = list.child(live_row(d, self.category_for_live(d), &p, me.clone()));
        }

        // --- what was downloaded
        let total_size: u64 = self.history.iter().map(|e| e.size).sum();
        let summary = (!self.history.is_empty()).then(|| format!("{} {}, {}", self.history.len(), t!("dosya"), format::size(total_size)));
        let nothing_finished = self.history.is_empty() && seeding.is_empty();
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
                .on_click(|_, _, _| hd_history::clear())
                .into_any_element()
        });
        list = list.child(div().h(px(1.)).mx_2().mt_3().bg(p.divider));
        list = list.child(section_title(t!("Bitenler"), summary, Some((free, clear)), &p));
        for d in seeding.iter().filter(|d| self.shows(self.category_for_live(d))) {
            list = list.child(seeding_row(d, self.category_for_live(d), &p, me.clone()));
        }
        if nothing_finished {
            list = list.child(div().px_2().py_3().text_sm().text_color(p.text_secondary).child(t!("Biten indirmeler burada, kapladıkları yerle birlikte listelenir.")));
        }
        for (i, e) in self.history.iter().enumerate() {
            let cat = self.cat_store.for_path(&e.path);
            if !self.shows(cat) {
                continue;
            }
            let there = self.there.get(i).copied().unwrap_or(true);
            let selected = self.selected.as_ref() == Some(&e.path);
            list = list.child(done_row(i, e, there, selected, cat, &p, me.clone()));
        }

        v_flex()
            .id("dl-view")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                // plain Delete removes the selected finished download to the Recycle Bin, matching file views
                if ev.keystroke.key == "delete" && !ev.keystroke.modifiers.modified() && this.delete_selected(window, cx) {
                    cx.stop_propagation();
                }
            }))
            .size_full()
            .text_color(p.text)
            .child(self.render_header_el(&p, cx))
            .child(div().h(px(1.)).bg(p.divider))
            .child(self.render_category_bar(&p, cx))
            .child(div().h(px(1.)).bg(p.divider))
            .child(list)
    }
}

impl DownloadsView {
    fn render_header_el(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let total: u64 = self.live.as_ref().map_or(0, |l| l.iter().map(|d| d.speed).sum());
        let add = crate::settings_view::button("dl-add", p, t!("Bağlantı ekle"), |window, cx| {
            if let Some(dir) = dirs::download_dir() {
                crate::hyperdownload::ask_link(dir, window, cx);
            }
        });
        let pop = (!self.windowed).then(|| icon_button("dl-window", L::PictureInPicture2, t!("Ayrı pencerede aç"), p).on_click(|_, _, cx| open_window(cx)));
        let _ = cx;
        v_flex()
            .gap_2()
            .px_5()
            .pt_4()
            .pb_3()
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(div().size(px(28.)).flex().items_center().justify_center().rounded(px(7.)).bg(ember().opacity(0.14)).child(Icon::new(L::ArrowDownToLine).size(icon::MD).text_color(ember())))
                    .child(div().text_xl().font_weight(FontWeight::SEMIBOLD).child("hyperdownload"))
                    .child(div().flex_1())
                    .when(total > 0, |d| d.child(div().text_lg().font_weight(FontWeight::SEMIBOLD).text_color(ember()).child(crate::transfer_view::speed_text(total as f64))))
                    .child(add)
                    .children(pop),
            )
            .child(self.render_skyline(p))
            .into_any_element()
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

fn live_row(d: &Live, cat: Option<&crate::hd_categories::Category>, p: &Palette, me: WeakEntity<DownloadsView>) -> AnyElement {
    let paused = d.status == "paused";
    let failed = d.status == "error";
    let sizes = if d.searching {
        String::new()
    } else if d.total > 0 {
        format!("{} / {}", format::size(d.done), format::size(d.total))
    } else {
        format::size(d.done)
    };
    let speed = if paused {
        t!("Duraklatıldı").to_string()
    } else if d.seeding {
        t!("Seed ediliyor").to_string()
    } else if d.speed > 0 {
        crate::transfer_view::speed_text(d.speed as f64)
    } else {
        String::new()
    };
    let eta = d.eta.filter(|_| !paused && d.speed > 0).map(eta_text).unwrap_or_default();
    let caption = if d.searching {
        t!("Eşler aranıyor…").to_string()
    } else if d.choosing {
        t!("Dosyaların seçilmesi bekleniyor").to_string()
    } else if d.seeding {
        seeding_caption(d)
    } else if failed {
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
    let watch = d.watch.clone().filter(|_| !failed && !d.searching).map(|(file, name)| {
        let (gid, me) = (d.gid.clone(), me.clone());
        icon_button(("dl-watch", hash_of(&d.gid)), L::Video, t!("İzle"), p).on_click(move |_, _, cx| {
            let _ = me.update(cx, |v, cx| v.watch(gid.clone(), file, name.clone(), cx));
        })
    });
    let (g1, g2, m1, m2, m_menu, d_menu) = (d.gid.clone(), d.gid.clone(), me.clone(), me.clone(), me, d.clone());
    let toggle = icon_button(("dl-toggle", hash_of(&d.gid)), if paused || failed { L::Play } else { L::Pause }, if paused || failed { t!("Sürdür") } else { t!("Duraklat") }, p).on_click(move |_, _, cx| {
        let method = if paused || failed { "aria2.unpause" } else { "aria2.pause" };
        let _ = m1.update(cx, |v, cx| v.command(method, g1.clone(), cx));
    });
    let cancel = icon_button(("dl-cancel", hash_of(&d.gid)), L::X, t!("İptal"), p).on_click(move |_, _, cx| {
        let _ = m2.update(cx, |v, cx| v.command("aria2.remove", g2.clone(), cx));
    });
    h_flex()
        .px_2()
        .py_2()
        .gap_3()
        .items_center()
        .rounded(theme::RADIUS_SM)
        .hover(|s| s.bg(p.hover))
        .on_mouse_down(MouseButton::Right, move |_, window, cx| {
            let _ = m_menu.update(cx, |v, cx| v.live_context_menu(&d_menu, window, cx));
        })
        .child(div().size(px(32.)).flex_shrink_0().flex().items_center().justify_center().rounded(px(8.)).bg(p.card_bg).child(Icon::new(if d.torrent { L::Magnet } else { L::FileDown }).size(icon::MD).text_color(p.text_secondary)))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1p5()
                .child(
                    h_flex()
                        .gap_3()
                        .items_center()
                        .child(div().flex_1().min_w_0().truncate().text_sm().font_weight(FontWeight::MEDIUM).child(d.name.clone()))
                        .children(cat.map(category_badge))
                        .child(col(150., sizes, p.text_secondary))
                        .child(col(90., speed, if paused { p.text_tertiary } else { p.text }))
                        .child(col(70., eta, p.text_secondary)),
                )
                .child(div().w_full().child(bar))
                // (own line: at the bar's side the longer texts ran over it)
                .child(div().w_full().truncate().text_xs().text_color(if failed { p.danger } else { p.text_tertiary }).child(caption)),
        )
        .child(h_flex().flex_shrink_0().gap_1().children(watch).child(toggle).child(cancel))
        .into_any_element()
}

/// The line under a seeding torrent: its peers, its share ratio and what it has sent. Pure.
fn seeding_caption(d: &Live) -> String {
    let ratio = if d.total > 0 { d.uploaded as f64 / d.total as f64 } else { 0.0 };
    format!("{} {} · {} {:.2} · {} {}", d.links, t!("eş"), t!("oran"), ratio, format::size(d.uploaded), t!("gönderildi"))
}

/// A finished torrent that goes on sharing, in the Finished list: a full bar, what it gives back, and a button to stop sharing.
fn seeding_row(d: &Live, cat: Option<&crate::hd_categories::Category>, p: &Palette, me: WeakEntity<DownloadsView>) -> AnyElement {
    let (gid, m_menu, d_menu) = (d.gid.clone(), me.clone(), d.clone());
    let stop = icon_button(("dl-seed-stop", hash_of(&d.gid)), L::X, t!("Paylaşımı durdur"), p).on_click(move |_, _, cx| {
        let _ = me.update(cx, |v, cx| v.command("aria2.remove", gid.clone(), cx));
    });
    h_flex()
        .px_2()
        .py_2()
        .gap_3()
        .items_center()
        .rounded(theme::RADIUS_SM)
        .hover(|s| s.bg(p.hover))
        .on_mouse_down(MouseButton::Right, move |_, window, cx| {
            let _ = m_menu.update(cx, |v, cx| v.live_context_menu(&d_menu, window, cx));
        })
        .child(div().size(px(32.)).flex_shrink_0().flex().items_center().justify_center().rounded(px(8.)).bg(p.card_bg).child(Icon::new(L::FolderDown).size(icon::MD).text_color(ember())))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1p5()
                .child(
                    h_flex()
                        .gap_3()
                        .items_center()
                        .child(div().flex_1().min_w_0().truncate().text_sm().font_weight(FontWeight::MEDIUM).child(d.name.clone()))
                        .children(cat.map(category_badge))
                        .child(col(90., format::size(d.total), p.text_secondary))
                        .child(col(90., t!("Seed ediliyor"), ember())),
                )
                // (the whole file is there: a full bar, whatever the piece map says)
                .child(div().w_full().child(map_bar("", d.total.max(1), d.total.max(1), p)))
                .child(div().w_full().truncate().text_xs().text_color(p.text_tertiary).child(seeding_caption(d))),
        )
        .child(h_flex().flex_shrink_0().child(stop))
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

/// Whether recycling a finished download should ask first, matching `ops.rs`'s Recycle Bin rule. Pure.
fn should_ask_recycle(pref: crate::settings::DeletePref, windows_asks: bool) -> bool {
    match pref {
        crate::settings::DeletePref::Always => true,
        crate::settings::DeletePref::PermanentOnly => windows_asks,
        crate::settings::DeletePref::Never => false,
    }
}

/// Removes `path` from the in-memory finished list while keeping `there` aligned and clearing `selected` when it matched. Pure.
fn remove_entry(history: &mut Vec<Entry>, there: &mut Vec<bool>, selected: &mut Option<PathBuf>, path: &Path) {
    let mut i = 0;
    while i < history.len() {
        if history[i].path == path {
            history.remove(i);
            if i < there.len() {
                there.remove(i);
            }
        } else {
            i += 1;
        }
    }
    if selected.as_deref() == Some(path) {
        *selected = None;
    }
}

fn done_row(i: usize, e: &Entry, there: bool, selected: bool, cat: Option<&crate::hd_categories::Category>, p: &Palette, me: WeakEntity<DownloadsView>) -> AnyElement {
    let (select, open, show, forget, menu_path) = (e.path.clone(), e.path.clone(), e.path.clone(), e.path.clone(), e.path.clone());
    let (me_click, me_menu, me_forget) = (me.clone(), me.clone(), me);
    let when = format::datetime(e.finished_ms);
    h_flex()
        .id(("dl-done", i))
        .relative()
        .px_2()
        .py_1p5()
        .gap_3()
        .items_center()
        .rounded(theme::RADIUS_SM)
        .cursor_pointer()
        .when(selected, |d| d.bg(p.selection).child(theme::selection_pill(p)))
        .when(!selected, |d| d.hover(|s| s.bg(p.hover)))
        .on_click(move |ev, window, cx| {
            let _ = me_click.update(cx, |v, cx| v.select_row(select.clone(), window, cx));
            if there && ev.click_count() >= 2 {
                crate::folder_view::open_in_background(open.clone(), cx);
            }
        })
        .on_mouse_down(MouseButton::Right, move |_, window, cx| {
            let _ = me_menu.update(cx, |v, cx| v.done_context_menu(menu_path.clone(), there, window, cx));
        })
        .child(div().size(px(32.)).flex_shrink_0().flex().items_center().justify_center().rounded(px(8.)).bg(p.card_bg).child(Icon::new(if e.torrent { L::FolderDown } else { L::FileCheck }).size(icon::MD).text_color(if there { ember() } else { p.text_tertiary })))
        // where it came from is the name's tooltip, not the row's: the row stays hovered over its buttons, and its tooltip came up
        // there before theirs (hyperdownload issue 8)
        .child(
            div()
                .id(("dl-name", i))
                .flex_1()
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
        .when(!there, |d| d.child(col(80., t!("Silinmiş"), p.text_tertiary)))
        .child(col(90., format::size(e.size), p.text_secondary))
        .child(col(130., when, p.text_tertiary))
        .child(
            h_flex()
                .flex_shrink_0()
                .gap_1()
                .when(there, |d| {
                    d.child(icon_button(("dl-show", i), L::FolderOpen, t!("Klasörde göster"), p).on_click(move |_, window, cx| {
                        // (after this window's own update is over: see `show_in_folder_from`)
                        let (from, file) = (window.window_handle(), show.clone());
                        cx.defer(move |cx| crate::workspace::show_in_folder_from(from, &file, cx));
                    }))
                })
                .child(icon_button(("dl-forget", i), L::X, t!("Listeden kaldır"), p).on_click(move |_, _, cx| {
                    if me_forget.update(cx, |v, cx| v.forget_entry(&forget, cx)).is_err() {
                        hd_history::forget(&forget);
                    }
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

struct DownloadsWindow {
    view: Entity<DownloadsView>,
    /// The window's HyperGlass when the backdrop setting is Glass (it opens on Mica and turns see-through once the engine runs).
    glass: crate::glass_watch::WindowGlass,
}

impl Render for DownloadsWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let material = crate::theme::cleartype_material(WindowBackgroundAppearance::MicaBackdrop);
        let p = Palette::for_window(window).on_material(material, window);
        // (follows the setting both ways: glass when it is Glass, its Mica back when it is not or the engine gives up)
        self.glass.sync(
            crate::theme::window_glass(),
            p.dark,
            material,
            window,
            cx,
            |w: &mut DownloadsWindow| &mut w.glass,
        );
        v_flex()
            .relative()
            .size_full()
            // (without a material behind it the content's thin wash lies on the window's own ground, issue 6397)
            .bg(if p.window_bg.a >= 1.0 { p.window_bg.blend(p.content_bg) } else { p.content_bg })
            .child(
                p.title_bar(theme::TITLEBAR_H, rf_ui::tokens::typography::CAPTION.apply(
                    div().text_color(p.text_secondary).child("hyperdownload"),
                )),
            )
            .child(div().flex_1().min_h_0().child(self.view.clone()))
            // (issue 2371: Add link asks through the prompt dialog and this window must paint it or the click shows nothing)
            .children(crate::prompt::current(window, cx))
    }
}

/// HyperDownload's own window (the page's button); one at a time: a second ask brings the first forward.
pub fn open_window(cx: &mut App) {
    if let Some(h) = cx.try_global::<OpenWindow>().and_then(|w| w.0)
        && h.update(cx, |w, window, _| {
            window.activate_window();
            w.glass.notify_shown();
        })
        .is_ok()
    {
        return;
    }
    let bounds = WindowBounds::centered(None, size(px(820.), px(600.)), cx);
    let options = gpui::WindowOptions {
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
        let view = cx.new(|cx| DownloadsView::new(true, cx));
        cx.new(|_| DownloadsWindow { view, glass: Default::default() })
    });
    cx.spawn(async move |cx| {
        let result = opened.await;
        OPENING.store(false, std::sync::atomic::Ordering::Release);
        match result {
            Ok(h) => {
                let _ = cx.update(|cx| cx.set_global(OpenWindow(Some(h))));
            }
            Err(e) => log::warn!("downloads window: {e:#}"),
        }
    })
    .detach();
}

struct OpenWindow(Option<WindowHandle<DownloadsWindow>>);
impl Global for OpenWindow {}

#[cfg(test)]
mod tests {
    // (not `super::*`: the toolkit's glob import brings a `test` attribute of its own)
    use super::live_of;
    use serde_json::json;

    #[test]
    #[cfg(target_os = "linux")]
    fn the_free_space_is_that_of_the_folders_disk() {
        let root = super::volume_root(&std::env::temp_dir());
        assert!(rf_win::volume::volume_info(&root).unwrap().free > 0);
    }

    /// A torrent from a browser's magnet gets Watch too when its main file is a video; a document, a seeding torrent or an HTTP
    /// download does not.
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
        assert!(l.seeding && l.torrent);
        assert_eq!((l.total, l.done, l.uploaded), (140, 140, 70));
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
}

#[cfg(test)]
mod source_tip_tests {
    use super::source_tip;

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
    fn a_kept_download_id_is_not_taken_for_an_address() {
        assert!(super::is_gid("0000000000000006"));
        assert!(super::is_gid("00000000000a1f3c"));
        assert!(!super::is_gid("https://example.com/a.jpg"));
        assert!(!super::is_gid(r"C:\Users\a\file.torrent"));
        assert!(!super::is_gid("000000000000006"));
    }

    #[test]
    fn removing_a_finished_entry_keeps_there_and_selection_in_sync() {
        use std::path::{Path, PathBuf};
        let entry = |p: &str| crate::hd_history::Entry { name: p.into(), path: PathBuf::from(p), size: 10, source: String::new(), torrent: false, finished_ms: 0 };
        let mut history = vec![entry("a.zip"), entry("b.zip"), entry("c.zip")];
        let mut there = vec![true, false, true];
        let mut selected = Some(PathBuf::from("b.zip"));

        super::remove_entry(&mut history, &mut there, &mut selected, Path::new("b.zip"));
        assert_eq!(history.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["a.zip", "c.zip"]);
        assert_eq!(there, vec![true, true]);
        assert_eq!(selected, None);

        selected = Some(PathBuf::from("c.zip"));
        super::remove_entry(&mut history, &mut there, &mut selected, Path::new("a.zip"));
        assert_eq!(history.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["c.zip"]);
        assert_eq!(there, vec![true]);
        assert_eq!(selected, Some(PathBuf::from("c.zip")));

        super::remove_entry(&mut history, &mut there, &mut selected, Path::new("missing.zip"));
        assert_eq!(history.len(), 1);
        assert_eq!(there, vec![true]);
    }

    #[test]
    fn should_ask_recycle_matches_confirm_delete_setting() {
        use crate::settings::DeletePref;
        assert!(super::should_ask_recycle(DeletePref::Always, false));
        assert!(super::should_ask_recycle(DeletePref::Always, true));
        assert!(!super::should_ask_recycle(DeletePref::PermanentOnly, false));
        assert!(super::should_ask_recycle(DeletePref::PermanentOnly, true));
        assert!(!super::should_ask_recycle(DeletePref::Never, false));
        assert!(!super::should_ask_recycle(DeletePref::Never, true));
    }
}
