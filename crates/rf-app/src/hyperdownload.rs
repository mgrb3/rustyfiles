//! rustyfiles' side of HyperDownload, the download manager add-on (`addons.rs` installs it; its own repository is
//! `gelenmedya/hyperdownload`). The add-on is a program of its own: rustyfiles starts it when a download is asked for (`serve`,
//! with its data in rustyfiles' local data, so a portable copy or a test copy keeps it apart), finds its port and secret in its
//! `rpc.json`, and speaks aria2's JSON-RPC to it on 127.0.0.1. A download is a card of the Status Center, like a copy: its bytes, its
//! speed, pause and cancel.

use crate::settings::SettingsExt as _;
use gpui::{AppContext as _, Focusable as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

pub const ID: &str = "hyperdownload";

/// The message a second launch (`rustyfiles.exe --hd-follow=<gid>`, started by the add-on's browser host) sends to the running
/// rustyfiles: show this download as a card of the Status Center.
pub const FOLLOW_PREFIX: &str = "hd-follow:";
/// The message a second launch (`rustyfiles.exe --hd-open=<path-or-magnet>`) sends to open a torrent/magnet interactively.
pub const OPEN_PREFIX: &str = "hd-open:";

/// The browser extension's ids: while it is loaded unpacked (from the key in its manifest), and as the Chrome Web Store's item
/// (made 2026-12-05; the store signs it with a key of its own, which gives it another id). The host talks to these only.
const EXTENSION_IDS: &[&str] = &["pbnficneolckhnkmpagjimjbhjahcepa", "leelanjmdoobhhnljlciednenkgkbjjd"];
const HOST_NAME: &str = "com.gelenmedya.hyperdownload";

/// Where the browsers look for native messaging hosts (current user only).
#[cfg(windows)]
const HOST_KEYS: &[&str] = &[
    r"Software\Google\Chrome\NativeMessagingHosts",
    r"Software\Microsoft\Edge\NativeMessagingHosts",
    r"Software\BraveSoftware\Brave-Browser\NativeMessagingHosts",
    r"Software\Chromium\NativeMessagingHosts",
];

/// After the add-on is installed (and at each start of it): the browser host's files beside the program (`host.json`: this
/// rustyfiles' data folder, the Downloads folder and its own exe, so that the host started by a browser finds the same running
/// program and shows its downloads here) and the browsers' registration of the host (current user's registry, its own keys only).
pub fn register_host() {
    // (read only: `load` also moves the base that this process's next save is compared with, and this runs on a worker thread)
    register_host_with(&crate::settings::Settings::load_readonly().unwrap_or_default())
}

/// What `host.json` says: the add-on's data folder, the folder downloads go to (`settings`' own, else Windows' Downloads) and
/// the rustyfiles that shows them.
fn host_file(settings: &crate::settings::Settings, data: &Path, me: Option<&Path>) -> Value {
    let downloads = download_folder(settings).unwrap_or_else(|| data.to_path_buf());
    json!({
        "data": data,
        "downloads": downloads,
        "rustyfiles": me,
        // (a browser download waits until this rustyfiles has looked at it, and magnet links and .torrent files come here first:
        // the folder, a file that is there already and the category are asked or decided in `follow` and `open_target`)
        "askFirst": true,
        "opensLinks": true,
    })
}

/// Reads the current HTTP/HTTPS proxy config from the running daemon or `options.json`.
pub fn proxy_get() -> Value {
    if let Some(r) = running()
        && let Ok(v) = r.call("hd.getProxy", vec![])
    {
        return v;
    }
    if let Some(dir) = data_dir()
        && let Ok(bytes) = std::fs::read(dir.join("options.json"))
        && let Ok(v) = serde_json::from_slice::<Value>(&bytes)
        && let Some(p) = v.get("proxy")
    {
        return json!({
            "mode": p.get("mode").and_then(Value::as_str).unwrap_or("system"),
            "url": p.get("url").and_then(Value::as_str).unwrap_or(""),
            "username": p.get("username").and_then(Value::as_str).unwrap_or(""),
            "hasPassword": p.get("password").and_then(Value::as_str).is_some_and(|s| !s.is_empty()),
            "bypass": p.get("bypass").and_then(Value::as_str).unwrap_or(""),
        });
    }
    json!({ "mode": "system", "url": "", "username": "", "hasPassword": false, "bypass": "" })
}

/// Saves proxy settings to the running daemon (and `options.json`). Starts HyperDownload if needed so DPAPI encryption stays in the daemon.
pub fn proxy_set(cfg: Value) -> Result<(), String> {
    let rpc = connect().map_err(|e| match e {
        Unavailable::NotInstalled => "hyperdownload is not installed".to_string(),
        Unavailable::NoAnswer(m) => m,
    })?;
    rpc.call("hd.setProxy", vec![cfg]).map(|_| ())
}

/// Tests `cfg` through HyperDownload's HTTP/SOCKS5 engine. Returns `(http_status, elapsed_ms, effective_proxy)`.
pub fn proxy_test(cfg: Value) -> Result<(u16, u64, String), String> {
    let rpc = connect().map_err(|e| match e {
        Unavailable::NotInstalled => "hyperdownload is not installed".to_string(),
        Unavailable::NoAnswer(m) => m,
    })?;
    let v = rpc.call("hd.testProxy", vec![cfg])?;
    if v.get("ok").and_then(Value::as_bool) == Some(true) {
        let status = v.get("status").and_then(Value::as_u64).unwrap_or(0) as u16;
        let ms = v.get("elapsedMs").and_then(Value::as_u64).unwrap_or(0);
        let eff = v.get("effectiveProxy").and_then(Value::as_str).unwrap_or("direct").to_string();
        Ok((status, ms, eff))
    } else {
        Err(v.get("error").and_then(Value::as_str).unwrap_or("proxy test failed").to_string())
    }
}

/// [`register_host`] with the settings as they are NOW.
///
/// WHY (HyperDownload issue 1: "Files get downloaded in the default download folder even after changing the download folder
/// destination"). A change in Settings is saved on a thread of its own, and the registration made right after it read the
/// settings back from the file: mostly the file as it was BEFORE the change, so `host.json` kept the old folder until some later
/// start of the add-on wrote it again. The page now hands over the settings it has just changed.
pub fn register_host_with(settings: &crate::settings::Settings) {
    let (Some(exe), Some(data)) = (crate::addons::program(ID), data_dir()) else { return };
    let Some(dir) = exe.parent() else { return };
    let me = std::env::current_exe().ok().map(|e| rf_win::package::launch_path(&e));
    let host = host_file(settings, &data, me.as_deref());
    let _ = std::fs::write(dir.join("host.json"), serde_json::to_vec_pretty(&host).unwrap_or_default());
    let origins: Vec<String> = EXTENSION_IDS.iter().map(|id| format!("chrome-extension://{id}/")).collect();
    let manifest = json!({ "name": HOST_NAME, "description": "hyperdownload, the download manager of rustyfiles", "path": exe, "type": "stdio", "allowed_origins": origins });
    let manifest_path = dir.join("native-host.json");
    // a copy with settings of its own (a test copy) never points the user's browsers at its add-on
    let test_copy = std::env::var_os("RUSTYFILES_CONFIG_DIR").is_some_and(|d| !d.is_empty());
    if !test_copy {
        // The add-on's own registration FIRST, and waited for: Firefox's host, "Open with" for .torrent files and magnet links
        // when nothing else takes them (HyperDownload issues 6 and 7). It also writes the browsers' manifest, with the extension
        // ids IT knows: an add-on older than a new id (the Chrome Web Store's, added 2026-12-05) would put the manifest back to its
        // own list if it ran after ours, and the store's extension would say "Not connected". So ours is written after it, below.
        let mut cmd = std::process::Command::new(&exe);
        cmd.arg("--register");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        if let Ok(mut child) = cmd.spawn() {
            // (a few registry writes and one small file: done long before this; a stuck one must not hold us for ever)
            let until = Instant::now() + Duration::from_secs(3);
            while Instant::now() < until && matches!(child.try_wait(), Ok(None)) {
                std::thread::sleep(Duration::from_millis(30));
            }
        }
    }
    if std::fs::write(&manifest_path, serde_json::to_vec_pretty(&manifest).unwrap_or_default()).is_err() || test_copy {
        return;
    }
    #[cfg(windows)]
    for key in HOST_KEYS {
        if let Ok(k) = windows_registry::CURRENT_USER.create(format!("{key}\\{HOST_NAME}")) {
            let _ = k.set_string("", manifest_path.to_string_lossy().as_ref());
        }
    }
}

/// Whether the browsers' manifest beside the add-on allows every extension id this rustyfiles knows. Pure.
fn manifest_allows_all(manifest: &Value) -> bool {
    let allowed: Vec<&str> = manifest["allowed_origins"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    EXTENSION_IDS.iter().all(|id| allowed.iter().any(|o| o.trim_end_matches('/') == format!("chrome-extension://{id}")))
}

/// At a start of rustyfiles: when the add-on is installed and its browsers' manifest does not allow an extension id this version
/// knows (the manifest was written by an older rustyfiles, before the extension was in a store), it is written again. Without
/// this an updated rustyfiles would only do so the next time IT starts the add-on, which someone who only downloads from the
/// browser never does. Blocking (see [`register_host_with`]): call it off the interface thread.
pub fn refresh_host_if_stale() {
    let Some(exe) = crate::addons::program(ID) else { return };
    let Some(dir) = exe.parent() else { return };
    let read = |name: &str| std::fs::read(dir.join(name)).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    // (and `host.json` from before rustyfiles asked where a browser's download goes: the add-on would go on without the question)
    if !read("native-host.json").is_some_and(|m| manifest_allows_all(&m)) || !read("host.json").is_some_and(|h| h["askFirst"] == true) {
        register_host();
    }
}

/// Before the add-on is removed: the browsers forget the host.
pub fn unregister_host() {
    if std::env::var_os("RUSTYFILES_CONFIG_DIR").is_some_and(|d| !d.is_empty()) {
        return;
    }
    // the add-on's own entries first, while its program is still there (Firefox's host, "Open with", the magnet handler it set)
    if let Some(exe) = crate::addons::program(ID) {
        let mut cmd = std::process::Command::new(&exe);
        cmd.arg("--unregister");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        if let Ok(mut child) = cmd.spawn() {
            // (a few registry writes: it is done long before this, and a stuck one must not hold the removal)
            let until = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while std::time::Instant::now() < until && matches!(child.try_wait(), Ok(None)) {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }
    #[cfg(windows)]
    for key in HOST_KEYS {
        // (opened for writing: `open` alone gives a read-only key, and removing under it failed quietly)
        if let Ok(k) = windows_registry::CURRENT_USER.options().read().write().open(key) {
            let _ = k.remove_tree(HOST_NAME);
        }
    }
}

/// A browser the extension can be loaded into by hand: its name and its program.
#[derive(Clone)]
pub struct Browser {
    pub name: &'static str,
    pub exe: PathBuf,
}

/// The Chromium browsers installed here (the ones the host is registered for and Windows knows a program path of). Firefox is
/// not among them: it takes the extension as a package of its own, another way (the add-on's README).
pub fn browsers() -> Vec<Browser> {
    // (name, program, a folder its path must have, for a program name that is not the browser's own)
    // Yandex Browser, Vivaldi, Opera and Opera GX read the hosts from Chromium's and Chrome's keys (both in [`HOST_KEYS`]; their
    // DLLs name those two, and each one's extension said "Connected" in a profile of its own), so they only lacked a button here.
    // Yandex Browser's program is plain `browser.exe`.
    // The last one is where the browser's own setup puts it, under one of [`install_roots`].
    const KNOWN: [(&str, &str, Option<&str>, &str); 6] = [
        ("Chrome", "chrome.exe", None, r"Google\Chrome\Application"),
        ("Edge", "msedge.exe", None, r"Microsoft\Edge\Application"),
        ("Brave", "brave.exe", None, r"BraveSoftware\Brave-Browser\Application"),
        ("Yandex Browser", "browser.exe", Some("yandex"), r"Yandex\YandexBrowser\Application"),
        ("Vivaldi", "vivaldi.exe", None, r"Vivaldi\Application"),
        ("Opera", "opera.exe", None, r"Programs\Opera"),
    ];
    let roots = install_roots();
    KNOWN
        .iter()
        .filter_map(|&(name, exe, folder, home)| {
            let places = app_paths(exe).into_iter().chain(roots.iter().map(|r| r.join(home).join(exe)));
            first_program(places, folder, |p| p.is_file()).map(|exe| Browser { name: opera_name(name, &exe), exe })
        })
        .collect()
}

/// The first of `places` that is there and is the browser meant (see `folder` in [`browsers`]). Pure.
///
/// WHY not simply the first entry: a browser installed for the user and later for the whole PC leaves the user's old "App Paths"
/// entry behind, and it hid the one that works (Discord, 2026-12-26: Brave in Program Files was "not found").
fn first_program(places: impl IntoIterator<Item = PathBuf>, folder: Option<&str>, is_file: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    places.into_iter().find(|p| in_folder(p, folder) && is_file(p))
}

/// The folders programs are installed into: the PC's two and the user's own.
fn install_roots() -> Vec<PathBuf> {
    ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"].iter().filter_map(std::env::var_os).map(PathBuf::from).collect()
}

/// Opera GX is `opera.exe` too, and Windows keeps one entry for the name: the one installed last. Its folder tells which. Pure.
fn opera_name(name: &'static str, exe: &Path) -> &'static str {
    if name == "Opera" && (in_folder(exe, Some("opera gx")) || in_folder(exe, Some("operagx"))) { "Opera GX" } else { name }
}

/// Whether a program's path has a folder named like `folder` (any case), or `folder` is none. Pure.
fn in_folder(path: &Path, folder: Option<&str>) -> bool {
    folder.is_none_or(|f| path.components().any(|c| c.as_os_str().to_string_lossy().to_lowercase().starts_with(f)))
}

/// A program's paths from Windows' "App Paths": the user's entry first, then the machine's. Not looked at whether they are there.
#[cfg(windows)]
fn app_paths(exe: &str) -> Vec<PathBuf> {
    let key = format!(r"Software\Microsoft\Windows\CurrentVersion\App Paths\{exe}");
    [windows_registry::CURRENT_USER, windows_registry::LOCAL_MACHINE]
        .iter()
        .filter_map(|root| root.open(&key).ok()?.get_string("").ok())
        .map(|p| PathBuf::from(p.trim().trim_matches('"')))
        .collect()
}

#[cfg(not(windows))]
fn app_paths(_exe: &str) -> Vec<PathBuf> {
    Vec::new()
}

/// Brings an existing main window to the front, opening a new one in front when none is open (e.g. closed to background).
fn ensure_main_window_in_front(cx: &mut gpui::App) {
    if !crate::workspace::bring_forward_open_window(cx) {
        let _ = crate::open_main_window_in_front(None, cx);
    }
}

/// Whether rustyfiles comes to the front when a download starts.
pub(crate) fn brings_to_front(cx: &gpui::App) -> bool {
    cx.global::<crate::settings::Settings>().hd_bring_to_front
}

/// Shared activation/reveal helper for standalone HyperDownload popup windows.
pub(crate) fn activate_popup_window(window: &mut gpui::Window) {
    let hwnd = crate::look::window::hwnd_of(window);
    rf_win::window::reveal_workspace(hwnd);
    if hwnd == 0 || rf_win::switcher::activate::activate(&mut rf_win::switcher::activate::Win32Ops, hwnd) == rf_win::switcher::activate::Outcome::Gone {
        window.activate_window();
    }
}

/// Returns the current foreground window HWND if it belongs to another process (e.g. the user's browser), or `0`.
#[cfg(windows)]
pub(crate) fn current_external_foreground_hwnd() -> isize {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetForegroundWindow() -> isize;
        fn GetWindowThreadProcessId(hwnd: isize, pid: *mut u32) -> u32;
    }
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd == 0 {
            return 0;
        }
        let mut fg_pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut fg_pid);
        if fg_pid == 0 || fg_pid == std::process::id() { 0 } else { hwnd }
    }
}

#[cfg(not(windows))]
pub(crate) fn current_external_foreground_hwnd() -> isize {
    0
}

/// Restores keyboard/foreground focus to a previously active external window (e.g. browser) when a standalone prompt closes.
#[cfg(windows)]
pub(crate) fn restore_foreground_hwnd(hwnd: isize) {
    if hwnd == 0 || standalone_window_open() {
        return;
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn IsWindow(hwnd: isize) -> i32;
        fn GetForegroundWindow() -> isize;
        fn GetWindowThreadProcessId(hwnd: isize, pid: *mut u32) -> u32;
        fn SetForegroundWindow(hwnd: isize) -> i32;
    }
    unsafe {
        if IsWindow(hwnd) == 0 {
            return;
        }
        // Only restore if this process still owns foreground (never yank focus if user Alt-Tabbed elsewhere).
        let fg = GetForegroundWindow();
        if fg != 0 {
            let mut fg_pid: u32 = 0;
            GetWindowThreadProcessId(fg, &mut fg_pid);
            if fg_pid != std::process::id() {
                return;
            }
        }
        let _ = SetForegroundWindow(hwnd);
    }
}

#[cfg(not(windows))]
pub(crate) fn restore_foreground_hwnd(_hwnd: isize) {}

/// Reveals the window where the user expects HyperDownload activity: its own window when configured, otherwise a main window.
pub(crate) fn reveal_downloads(cx: &mut gpui::App) {
    if cx.global::<crate::settings::Settings>().hd_own_window {
        crate::downloads_view::open_window(cx);
    } else {
        ensure_main_window_in_front(cx);
    }
}

/// A torrent's start or end as a Windows notification (when `hd_torrent_notices` is on): Watch for a video while it downloads, Show
/// in folder once it is done; a click on the notification itself does the same. The start and the end share one tag, so the end
/// replaces the start. Called on the download's own thread; the notification is posted on a thread of its own (toast_post::show).
/// (the owner, 2026-12-24: "torrent indirmesi başlayınca bir de bildirim versin, bitince vs.")
#[cfg(windows)]
fn torrent_notice(gid: &str, title: &str, name: &str, watch: Option<(PathBuf, String, usize)>, done: Option<PathBuf>) {
    let tag = format!("hd-{gid}");
    let mut buttons = Vec::new();
    if watch.is_some() {
        buttons.push(rf_win::toast_post::Button { label: crate::t!("İzle").to_string(), argument: "watch".into() });
    }
    if done.is_some() {
        buttons.push(rf_win::toast_post::Button { label: crate::t!("Klasörde göster").to_string(), argument: "show".into() });
    }
    let launch = if watch.is_some() { "watch" } else if done.is_some() { "show" } else { "" };
    let toast = rf_win::toast_post::Toast { tag: &tag, title, lines: &[name], launch, buttons: &buttons, stays: false };
    let r = rf_win::toast_post::show(crate::installer::APP_ID, &toast, move |arg| match arg.as_str() {
        "watch" => {
            if let Some((p, live, file)) = &watch {
                // hyperdownload's own player when it has one, else DirectLook (this runs on Windows' thread: no app context here)
                match window_exe() {
                    Some(exe) => {
                        let _ = std::process::Command::new(exe).arg("--watch").arg(live).arg(file.to_string()).spawn();
                    }
                    None => crate::look::ipc::send(crate::look::ipc::Msg::Show(p.clone(), crate::look::ShowOpts::default()), true),
                }
            }
        }
        "show" => {
            if let Some(p) = &done {
                crate::dock::actions::run_rustyfiles(crate::dock::actions::show_in_folder_args(p));
            }
        }
        _ => {}
    });
    if let Err(e) = r {
        log::debug!("hyperdownload: the torrent notification was not shown: {e}");
    }
}

#[cfg(not(windows))]
fn torrent_notice(_gid: &str, _title: &str, _name: &str, _watch: Option<(PathBuf, String, usize)>, _done: Option<PathBuf>) {}

/// Shows a download HyperDownload already has (handed over by the browser or magnet/torrent handler) as a card, into the
/// Downloads folder, bringing the window to the front. If waiting for folder confirmation (`hdAwaitingDir`), opens the
/// "Where to save?" dialog first.
pub fn follow(gid: String, cx: &mut gpui::App) {
    let bring = brings_to_front(cx);
    follow_inner(gid, bring, cx);
}

/// Handles `rustyfiles.exe --hd-open=<path-or-magnet>` (optionally paired with `--hd-ref=<url>` encoded after `\t`)
/// forwarded by HyperDownload's launcher when folder prompting or URL-category matching applies.
pub fn open_target(raw: String, cx: &mut gpui::App) {
    let (target, source_page) = match raw.split_once('\t') {
        Some((t, r)) => (t.trim().to_string(), (!r.trim().is_empty()).then(|| r.trim().to_string())),
        None => (raw.trim().to_string(), None),
    };
    if target.is_empty() {
        return;
    }
    static RECENT_OPENS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, Instant>>> =
        std::sync::LazyLock::new(Default::default);
    {
        let key = target.to_ascii_lowercase();
        let now = Instant::now();
        let mut map = RECENT_OPENS.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, t| now.duration_since(*t) < Duration::from_secs(10));
        if map.get(&key).is_some_and(|t| now.duration_since(*t) < Duration::from_secs(2)) {
            return;
        }
        map.insert(key, now);
    }
    let dir = download_folder(cx.global::<crate::settings::Settings>()).unwrap_or_default();
    if target.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("magnet:")) {
        let mut cands: Vec<&str> = Vec::with_capacity(2);
        if let Some(ref sp) = source_page {
            cands.push(sp.as_str());
        }
        cands.push(target.as_str());
        let cat_store = crate::hd_categories::load_arc();
        let url_cat = cat_store.match_any_url(&cands).cloned();
        let ask_enabled = cx.global::<crate::settings::Settings>().hd_ask_folder;
        let auto_cat = url_cat.clone().or_else(|| {
            if ask_enabled {
                return None;
            }
            let dn = label_of(&target);
            cat_store.match_keyword(&dn).map(|(c, _)| c.clone())
        });
        let cat_id = auto_cat.as_ref().map(|c| c.id.clone());
        let chosen_dir = auto_cat.as_ref().and_then(|c| c.folder.clone()).unwrap_or(dir);
        let ask_dir = ask_enabled && !url_cat.as_ref().is_some_and(|c| c.folder.is_some());
        let skip_ask = !ask_enabled;
        let bring = brings_to_front(cx);
        if !ask_dir && bring {
            reveal_downloads(cx);
        }
        download_source_with_options(Source::Link(target), None, cat_id, chosen_dir, ask_dir, skip_ask, cx);
        return;
    }
    let path = PathBuf::from(target);
    if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("torrent")) && path.is_file() {
        download_torrent_with_ref(path, dir, source_page, cx);
    } else {
        crate::last_window::settle(cx, false);
    }
}

/// GIDs currently followed by an active Status Center card so re-opening the same link never spawns duplicate cards
/// (which also multiplied the speed/item count in the bottom strip).
static FOLLOWED_GIDS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    std::sync::LazyLock::new(Default::default);

fn is_following(gid: &str) -> bool {
    !gid.is_empty() && FOLLOWED_GIDS.lock().unwrap_or_else(|e| e.into_inner()).contains(gid)
}

fn try_claim_follow(gid: &str) -> bool {
    if gid.is_empty() {
        return false;
    }
    FOLLOWED_GIDS.lock().unwrap_or_else(|e| e.into_inner()).insert(gid.to_string())
}

struct FollowGuard(Option<String>);

impl FollowGuard {
    fn claim(&mut self, gid: &str) -> bool {
        if self.0.as_deref() == Some(gid) {
            return true;
        }
        if !try_claim_follow(gid) {
            return false;
        }
        if let Some(old) = self.0.replace(gid.to_string()) {
            FOLLOWED_GIDS.lock().unwrap_or_else(|e| e.into_inner()).remove(&old);
        }
        true
    }
}

impl Drop for FollowGuard {
    fn drop(&mut self) {
        if let Some(gid) = self.0.take() {
            FOLLOWED_GIDS.lock().unwrap_or_else(|e| e.into_inner()).remove(&gid);
        }
    }
}

/// GIDs currently waiting on a cold-start folder/Recycle Bin prompt so duplicate clicks never stack dialogs.
static ASKING_GIDS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    std::sync::LazyLock::new(Default::default);

pub(crate) fn is_asking(gid: &str) -> bool {
    !gid.is_empty() && ASKING_GIDS.lock().unwrap_or_else(|e| e.into_inner()).contains(gid)
}

fn try_claim_asking(gid: &str) -> bool {
    if gid.is_empty() {
        return false;
    }
    ASKING_GIDS.lock().unwrap_or_else(|e| e.into_inner()).insert(gid.to_string())
}

fn release_asking(gid: &str) {
    if !gid.is_empty() {
        ASKING_GIDS.lock().unwrap_or_else(|e| e.into_inner()).remove(gid);
    }
}

/// Downloads between their question's answer and their card on the Status Center.
static STARTING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

struct Starting;

impl Starting {
    fn new() -> Self {
        STARTING.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self
    }
}

impl Drop for Starting {
    fn drop(&mut self) {
        STARTING.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// How many downloads are asked about or about to start. A rustyfiles started only for a browser's download ends with its last
/// window: without these it ended in the moment between the closed question and the card, and nobody wrote the finished file down.
pub(crate) fn starting() -> usize {
    STARTING.load(std::sync::atomic::Ordering::Acquire) + ASKING_GIDS.lock().unwrap_or_else(|e| e.into_inner()).len()
}

/// RAII guard so `ASKING_GIDS` can never leak if a prompt fails, a window closes, or Recycle Bin restore errors out.
struct AskGuard(String);

impl Drop for AskGuard {
    fn drop(&mut self) {
        release_asking(&self.0);
    }
}

/// Polls `running()` briefly so a cold-starting HyperDownload daemon right after PC reboot doesn't cause
/// `follow_inner()` to miss `hdAwaitingDir` or the Recycle Bin check.
fn running_with_retry(tries: usize, delay: Duration) -> Option<Rpc> {
    for i in 0..tries {
        if let Some(r) = running() {
            return Some(r);
        }
        if i + 1 < tries {
            std::thread::sleep(delay);
        }
    }
    None
}

fn remove_remote_gid(gid: String) {
    if let Some(r) = running() {
        let _ = r.call("aria2.remove", vec![json!(gid)]);
        let _ = r.call("aria2.removeDownloadResult", vec![json!(gid)]);
    }
}

fn strip_hdpart_suffix(p: &Path) -> PathBuf {
    let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
        return p.to_path_buf();
    };
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".hdpart") && name.len() > ".hdpart".len() {
        let stripped = &name[..name.len() - ".hdpart".len()];
        return p.parent().map(|dir| dir.join(stripped)).unwrap_or_else(|| PathBuf::from(stripped));
    }
    p.to_path_buf()
}

/// Returns `true` if any path in `paths` has a `.hdpart` filename (case-insensitive).
pub(crate) fn has_hdpart_path(paths: &[PathBuf]) -> bool {
    paths.iter().any(|p| {
        p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.to_ascii_lowercase().ends_with(".hdpart"))
    })
}

/// Fast non-blocking check whether a live HyperDownload `rpc.json` exists (without pinging HTTP).
pub(crate) fn daemon_likely_running() -> bool {
    data_dir().is_some_and(|d| read_rpc(&d).is_some())
}

fn key_overlaps(a: &str, b: &str) -> bool {
    !a.is_empty()
        && !b.is_empty()
        && (a == b
            || a.strip_prefix(b).is_some_and(|rest| rest.starts_with('\\'))
            || b.strip_prefix(a).is_some_and(|rest| rest.starts_with('\\')))
}

/// Returns `(gid, display_name, is_seeding)` for active/paused/waiting HTTP downloads and active/paused/seeding torrents
/// in HyperDownload whose target file(s) overlap `paths`.
pub(crate) fn matching_active_downloads_for_paths(paths: &[PathBuf]) -> Vec<(String, String, bool)> {
    let hdpart_targets: std::collections::HashMap<String, String> = paths
        .iter()
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.to_ascii_lowercase().ends_with(".hdpart"))
        })
        .map(|p| {
            let stripped = strip_hdpart_suffix(p);
            let name = stripped
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            (norm_root_key(&stripped), name)
        })
        .collect();
    let del_keys: Vec<String> = paths.iter().map(|p| norm_root_key(p)).filter(|k| !k.is_empty()).collect();
    if hdpart_targets.is_empty() && del_keys.is_empty() {
        return Vec::new();
    }
    let Some(r) = data_dir().and_then(|d| read_rpc(&d)) else {
        return Vec::new();
    };
    let mut list = Vec::new();
    for (m, params) in [("aria2.tellActive", vec![]), ("aria2.tellWaiting", vec![json!(0), json!(1000)]), ("aria2.tellStopped", vec![json!(0), json!(1000)])] {
        if let Ok(Value::Array(arr)) = r.call(m, params) {
            list.extend(arr);
        }
    }
    let mut matches = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for v in list {
        let status = v.get("status").and_then(Value::as_str).unwrap_or_default();
        // (a torrent whose seeding was paused says "complete", and still holds its files)
        if matches!(status, "complete" | "error" | "removed") && v.get("hdSeedPaused").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let Some(gid) = v.get("gid").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            continue;
        };
        if v.get("hdKind").and_then(Value::as_str) == Some("torrent") {
            let is_seeding = v.get("hdSeeding").and_then(Value::as_bool) == Some(true)
                || v.get("hdSeedPaused").and_then(Value::as_bool) == Some(true);
            let dir_str = v.get("dir").and_then(Value::as_str).unwrap_or_default();
            if dir_str.is_empty() {
                continue;
            }
            let dir_path = PathBuf::from(dir_str);
            let dir_key = norm_root_key(&dir_path);
            let t_name = v
                .get("hdTitle")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| v.pointer("/bittorrent/info/name").and_then(Value::as_str))
                .unwrap_or(gid)
                .to_string();
            let raw_name = v.pointer("/bittorrent/info/name").and_then(Value::as_str).unwrap_or_default();
            let maybe_overlaps_dir = del_keys.iter().any(|dk| key_overlaps(dk, &dir_key));
            if !maybe_overlaps_dir {
                continue;
            }
            let full = r.call("aria2.tellStatus", vec![json!(gid)]).ok();
            let mut hit = false;
            if let Some(arr) = full.as_ref().and_then(|fv| fv.get("files").and_then(Value::as_array)) {
                let mut any_file_checked = false;
                for f in arr {
                    if f.get("selected").and_then(Value::as_str) == Some("false") {
                        continue;
                    }
                    let Some(raw) = f.get("path").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                        continue;
                    };
                    let fp = Path::new(raw);
                    let full_p = if fp.is_absolute() {
                        fp.to_path_buf()
                    } else {
                        let mut p = dir_path.clone();
                        let mut ok = true;
                        for part in raw.split(['/', '\\']).filter(|s| !s.is_empty()) {
                            match safe_filename_component(part) {
                                Some(clean) => p.push(clean),
                                None => {
                                    ok = false;
                                    break;
                                }
                            }
                        }
                        if !ok {
                            continue;
                        }
                        p
                    };
                    any_file_checked = true;
                    let fk = norm_root_key(&full_p);
                    if del_keys.iter().any(|dk| key_overlaps(dk, &fk)) {
                        hit = true;
                        break;
                    }
                }
                if !any_file_checked && !raw_name.is_empty() {
                    let fk = norm_root_key(&dir_path.join(raw_name));
                    hit = del_keys.iter().any(|dk| key_overlaps(dk, &fk));
                }
            } else if !raw_name.is_empty() {
                let fk = norm_root_key(&dir_path.join(raw_name));
                hit = del_keys.iter().any(|dk| key_overlaps(dk, &fk));
            }
            if hit && seen.insert(gid.to_string()) {
                matches.push((gid.to_string(), t_name, is_seeding));
            }
            continue;
        }
        let Some(fpath) = v.pointer("/files/0/path").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            continue;
        };
        let stripped = strip_hdpart_suffix(Path::new(fpath));
        let key = norm_root_key(&stripped);
        if let Some(fallback_name) = hdpart_targets.get(&key)
            && seen.insert(gid.to_string())
        {
            let disp = stripped
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| {
                    if !fallback_name.is_empty() {
                        fallback_name.clone()
                    } else {
                        gid.to_string()
                    }
                });
            matches.push((gid.to_string(), disp, false));
        }
    }
    matches
}

/// Stops and removes the given HyperDownload GIDs (optionally deleting torrent files),
/// polling briefly up to 1.5 s until the daemon drops them so Windows releases file handles.
pub(crate) fn stop_and_remove_gids_mode(gids: &[String], delete_files: bool) {
    if gids.is_empty() {
        return;
    }
    let method = if delete_files { "hd.removeWithFiles" } else { "aria2.remove" };
    if let Some(r) = running() {
        for gid in gids {
            let _ = r.call(method, vec![json!(gid)]);
            let _ = r.call("aria2.removeDownloadResult", vec![json!(gid)]);
        }
        let until = Instant::now() + Duration::from_millis(1500);
        for gid in gids {
            while Instant::now() < until {
                if r.call("aria2.tellStatus", vec![json!(gid)]).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(60));
            }
        }
    } else {
        std::thread::sleep(Duration::from_millis(150));
    }
}

/// The file a web download made, once it has. Before that the path hyperdownload names is where it is going to be, and a file there is
/// an older one of the user's with the same name: that went to the Recycle Bin when the download was stopped.
fn finished_file(status: &Value) -> Option<PathBuf> {
    let web = status.get("hdKind").and_then(Value::as_str) != Some("torrent");
    let done = status.get("status").and_then(Value::as_str) == Some("complete");
    let path = status.pointer("/files/0/path").and_then(Value::as_str).filter(|p| !p.is_empty() && !p.to_ascii_lowercase().ends_with(".hdpart"));
    path.filter(|_| web && done).map(PathBuf::from)
}

/// Stops and removes direct HTTP downloads, handling the race where a download finishes while the confirm dialog is open
/// (including when Status Center already recorded it in `hd_history` and removed the GID) by also forgetting its
/// history entry and moving the completed file to the Recycle Bin.
/// Each item is `(gid, url, name)`.
pub(crate) fn stop_and_remove_http_gids_with_hints(items: &[(String, String, String)]) {
    if items.is_empty() {
        return;
    }
    let rpc = running();
    let mut completed_paths: Vec<PathBuf> = Vec::new();
    let mut missing_hints: Vec<(&str, &str)> = Vec::new();
    for (gid, url, name) in items {
        let info = rpc.as_ref().and_then(|r| r.call("aria2.tellStatus", vec![json!(gid)]).ok());
        if let Some(ref r) = rpc {
            let _ = r.call("aria2.remove", vec![json!(gid)]);
            let _ = r.call("aria2.removeDownloadResult", vec![json!(gid)]);
        }
        match info {
            Some(v) => {
                completed_paths.extend(finished_file(&v));
            }
            None => {
                if !url.is_empty() {
                    missing_hints.push((url.as_str(), name.as_str()));
                }
            }
        }
    }
    if !missing_hints.is_empty() {
        let now = crate::hd_history::now_ms();
        let hist = crate::hd_history::load();
        for (url, name) in missing_hints {
            // (by its address: a name alone may be another file's)
            let matched = hist
                .iter()
                .filter(|e| !url.is_empty() && !e.torrent && now.saturating_sub(e.finished_ms) <= 180_000 && e.source == url)
                .filter(|e| name.is_empty() || e.name.eq_ignore_ascii_case(name))
                .max_by_key(|e| e.finished_ms);
            if let Some(e) = matched
                && !completed_paths.iter().any(|p| norm_root_key(p) == norm_root_key(&e.path))
            {
                completed_paths.push(e.path.clone());
            }
        }
    }
    if !completed_paths.is_empty() {
        std::thread::sleep(Duration::from_millis(80));
        for p in completed_paths {
            crate::hd_history::forget(&p);
            // (what the Recycle Bin does not take stays where it is)
            if p.exists()
                && let Err(e) = to_the_bin(&p)
            {
                log::warn!("{}: {e}", p.display());
            }
        }
    } else {
        std::thread::sleep(Duration::from_millis(150));
    }
}

/// Stops and removes the given HyperDownload GIDs, then briefly waits for HTTP workers to release `.hdpart` file handles.
pub(crate) fn stop_and_remove_gids(gids: &[String]) {
    stop_and_remove_gids_mode(gids, false);
}

/// What is to be deleted, with the resume data that lies beside an unfinished file: the bin gives back a download that can go on.
fn with_resume_data(mut paths: Vec<PathBuf>, exists: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    let beside: Vec<PathBuf> = paths
        .iter()
        .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("hdpart")))
        .map(|p| {
            let mut name = p.clone().into_os_string();
            name.push(".json");
            PathBuf::from(name)
        })
        .filter(|p| !paths.contains(p) && exists(p))
        .collect();
    paths.extend(beside);
    paths
}

/// Stops the downloads `gids`, whose files are about to be deleted: the paths left to delete, and the downloads to take off the list
/// once those are gone ([`remove_once_gone`]). hyperdownload deletes the unfinished file of a web download it removes, for good, so
/// one that is to go to the Recycle Bin is only paused first (which closes the file).
pub(crate) fn stop_for_delete(gids: Vec<String>, paths: Vec<PathBuf>, permanent: bool) -> (Vec<PathBuf>, Vec<String>) {
    let mut paused = Vec::new();
    let mut remove = Vec::new();
    match running().filter(|_| !permanent) {
        Some(r) => {
            for gid in gids {
                let web = r.call("aria2.tellStatus", vec![json!(gid)]).is_ok_and(|v| v.get("hdKind").and_then(Value::as_str) != Some("torrent"));
                if web {
                    let _ = r.call("aria2.pause", vec![json!(gid)]);
                    paused.push(gid);
                } else {
                    remove.push(gid);
                }
            }
            let until = Instant::now() + Duration::from_secs(3);
            for gid in &paused {
                while Instant::now() < until && r.call("aria2.tellStatus", vec![json!(gid)]).is_ok_and(|v| v.get("status").and_then(Value::as_str) == Some("active")) {
                    std::thread::sleep(Duration::from_millis(60));
                }
            }
            if !paused.is_empty() {
                std::thread::sleep(Duration::from_millis(150));
            }
        }
        None => remove = gids,
    }
    stop_and_remove_gids(&remove);
    // (what went with its download is not looked for again: the card said "cannot find the file")
    let left = with_resume_data(paths, |p| p.exists()).into_iter().filter(|p| std::fs::symlink_metadata(p).is_ok()).collect();
    (left, paused)
}

/// Takes the paused downloads off the list when their files are gone. While a file is still there (the bin did not take it, or the
/// user said no) its download stays, paused.
pub(crate) fn remove_once_gone(gids: Vec<String>, paths: Vec<PathBuf>, cx: &mut gpui::App) {
    if gids.is_empty() {
        return;
    }
    cx.spawn(async move |cx| {
        for _ in 0..1200 {
            cx.background_executor().timer(Duration::from_millis(250)).await;
            let look = paths.clone();
            if cx.background_executor().spawn(async move { look.iter().all(|p| std::fs::symlink_metadata(p).is_err()) }).await {
                cx.background_executor().spawn(async move { stop_and_remove_gids(&gids) }).await;
                return;
            }
        }
    })
    .detach();
}

fn unpause_remote_gid(gid: String, dir: Option<PathBuf>) -> Result<(), String> {
    let Some(r) = running() else {
        return Err("hyperdownload is not running".into());
    };
    if let Some(d) = dir {
        r.call("aria2.changeOption", vec![json!(gid), json!({ "dir": d.display().to_string() })])?;
    }
    r.call("aria2.unpause", vec![json!(gid)]).map(|_| ())
}

/// Moves a file to the Recycle Bin. What the quick way does not take (a drive that is not NTFS) goes through Windows, which asks
/// before it deletes anything for good.
fn to_the_bin(p: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        // (hyperdownload's folder may be written with `/`, and the bin's record must name the place as Windows writes it)
        let p = PathBuf::from(p.to_string_lossy().replace('/', "\\"));
        let tracker = Arc::new(rf_win::fileops::Tracker::new(Box::new(|_, _, _| {}), Arc::new(std::sync::atomic::AtomicBool::new(false))));
        let left = rf_win::fastrecycle::recycle(std::slice::from_ref(&p), &tracker);
        if !left.is_empty() {
            rf_win::fileops::delete_tracked(&left, false, tracker).map_err(|e| format!("{e:#}"))?;
        }
        if std::fs::symlink_metadata(&p).is_err() { Ok(()) } else { Err("the Recycle Bin did not take it".into()) }
    }
    #[cfg(not(windows))]
    {
        let _ = p;
        Err("no Recycle Bin".into())
    }
}

/// "Replace existing": the old file goes to the Recycle Bin right before the download starts, when the download really goes to
/// its place. When the bin does not take it, it stays and the new one gets a number.
fn recycle_replaced(target: Option<PathBuf>, dir: &Path, filename: &str) {
    let Some(p) = target else { return };
    if let Some(clean) = safe_filename_component(filename)
        && norm_root_key(&p) == norm_root_key(&dir.join(clean))
        && let Err(e) = to_the_bin(&p)
    {
        log::warn!("{}: {e}", p.display());
    }
}

fn follow_inner(gid: String, force_front: bool, cx: &mut gpui::App) {
    if is_following(&gid) || is_asking(&gid) {
        if force_front {
            reveal_downloads(cx);
        }
        return;
    }
    if !try_claim_asking(&gid) {
        return;
    }
    let ask_guard = Arc::new(AskGuard(gid.clone()));
    let settings = cx.global::<crate::settings::Settings>();
    let dir = download_folder(settings).unwrap_or_default();
    let ask_enabled = settings.hd_ask_folder;
    let recycle_pref = settings.hd_recycle_bin_action.clone();
    let g_check = gid.clone();
    let check_dir = dir.clone();
    cx.spawn(async move |cx| {
        let info = cx
            .background_executor()
            .spawn(async move {
                let r = running_with_retry(5, Duration::from_millis(300))?;
                let mut v = r.call("aria2.tellStatus", vec![json!(g_check)]).ok()?;
                let awaiting = v.get("hdAwaitingDir").and_then(Value::as_bool) == Some(true);
                let is_torrent = v.get("hdKind").and_then(Value::as_str) == Some("torrent");
                let num_u64 = |val: &Value, k: &str| val.get(k).and_then(|x| x.as_str().and_then(|s| s.parse::<u64>().ok()).or_else(|| x.as_u64())).unwrap_or(0);
                let initial_path_name = v
                    .pointer("/files/0/path")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .and_then(|p| Path::new(p).file_name().map(|n| n.to_string_lossy().into_owned()));
                let initial_total = num_u64(&v, "totalLength");
                let looks_opaque = initial_path_name
                    .as_deref()
                    .is_none_or(|n| n.is_empty() || !n.rsplit_once('.').is_some_and(|(_, ext)| !ext.is_empty() && ext.len() <= 10));
                if awaiting && !is_torrent && (looks_opaque || initial_total == 0)
                    && let Ok(probed) = r.call("hd.probe", vec![json!(g_check)])
                {
                    v = probed;
                }
                let real_dir = v.get("dir").and_then(Value::as_str).filter(|s| !s.is_empty()).map(PathBuf::from).unwrap_or_else(|| check_dir.clone());
                let primary_url = v.pointer("/files/0/uris/0/uri").and_then(Value::as_str).unwrap_or_default().to_string();
                let hd_fallback = v.get("hdFallbackUri").and_then(Value::as_str).unwrap_or_default().to_string();
                let hd_referer = v.get("hdReferer").and_then(Value::as_str).unwrap_or_default().to_string();
                let name = if is_torrent {
                    v.get("hdTitle")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .or_else(|| v.pointer("/bittorrent/info/name").and_then(Value::as_str))
                        .unwrap_or_default()
                        .to_string()
                } else {
                    v.pointer("/files/0/path")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .and_then(|p| Path::new(p).file_name().map(|n| n.to_string_lossy().into_owned()))
                        .or_else(|| (!primary_url.is_empty()).then(|| label_of(&primary_url)))
                        .unwrap_or_default()
                };
                // Match URL/site category rules across primary URL, fallback redirect URL, and referer (works for CDN redirects and magnets/torrents; never matches file extensions for URLs).
                let url_cands: Vec<&str> = [primary_url.as_str(), hd_fallback.as_str(), hd_referer.as_str()]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect();
                let cat_store = crate::hd_categories::load_arc();
                let url_hit = if !url_cands.is_empty() {
                    cat_store.match_any_url_with_reason(&url_cands).map(|(c, r)| (c.clone(), r))
                } else {
                    None
                };
                let url_cat = url_hit.as_ref().map(|(c, _)| c.clone());
                let url_reason = url_hit.map(|(_, r)| r);
                // Check disk conflict BEFORE Recycle Bin so a file that exists both on disk and in the Recycle Bin never double-prompts.
                let disk_dir = url_cat.as_ref().and_then(|c| c.folder.as_deref()).unwrap_or(&real_dir);
                let has_disk_conflict = !is_torrent
                    && !name.is_empty()
                    && (existing_file_conflict(disk_dir, &name).is_some() || existing_active_download_conflict(disk_dir, &name).is_some());
                // Check Recycle Bin for browser direct downloads (using direct $I records so hidden Explorer extensions
                // never break matching, checking both the URL-matched category folder and real_dir, and requiring .hdpart.json for .hdpart).
                #[cfg(windows)]
                let bin_hit = if !has_disk_conflict && recycle_pref != "redownload" && !is_torrent && !name.is_empty() && !name.contains("://") && name != "magnet" {
                    let mut check_dirs = Vec::new();
                    if let Some(folder) = url_cat.as_ref().and_then(|c| c.folder.clone()) {
                        check_dirs.push(folder);
                    }
                    check_dirs.push(real_dir.clone());
                    let items = list_recycle_bin_items();
                    find_in_recycle_bin_dirs(&items, &name, &check_dirs, true)
                } else {
                    None
                };
                #[cfg(not(windows))]
                let bin_hit: Option<()> = {
                    let _ = (&recycle_pref, has_disk_conflict);
                    None
                };
                Some((awaiting, name, real_dir, url_cat, url_reason, bin_hit))
            })
            .await;
        let Some((awaiting, name, real_dir, url_cat, url_reason, bin_hit)) = info else {
            drop(ask_guard);
            let _ = cx.update(|cx| {
                if force_front {
                    reveal_downloads(cx);
                }
                download_source(Source::Follow(gid), dir, cx);
            });
            return;
        };
        let open_folder_or_follow = move |gid: String, name: String, dir: PathBuf, awaiting: bool, ask_enabled: bool, force_front: bool, url_cat: Option<crate::hd_categories::Category>, url_reason: Option<String>, guard: Arc<AskGuard>, cx: &mut gpui::App| {
            // URLs matching a category URL/site rule that HAS a save folder, OR any category (URL, keyword, or extension)
            // with `auto_save == true`, skip the save-location dialog while still running duplicate/Recycle-Bin/disk checks.
            let url_cat = url_cat.or_else(|| {
                let store = crate::hd_categories::load_arc();
                let cand = store
                    .match_keyword(&name)
                    .map(|(c, _)| c.clone())
                    .or_else(|| store.match_extension(&name).cloned());
                cand.filter(|c| c.auto_save)
            });
            let auto_skip_for_url = url_cat.as_ref().is_some_and(|c| c.folder.is_some() || c.auto_save);
            if !awaiting || !ask_enabled || auto_skip_for_url {
                let g_proceed = gid.clone();
                let auto_cat = url_cat.clone().or_else(|| {
                    if ask_enabled {
                        return None;
                    }
                    let store = crate::hd_categories::load_arc();
                    store.match_keyword(&name).map(|(c, _)| c.clone())
                });
                let target_cat_id = auto_cat.as_ref().map(|c| c.id.clone());
                let override_dir = auto_cat.as_ref().and_then(|c| c.folder.clone());
                let dir_for_proceed = override_dir.clone().unwrap_or_else(|| dir.clone());
                let name_for_proceed = name.clone();
                let guard_proceed = guard.clone();
                let guard_cancel = guard;
                let g_cancel = gid;
                let on_proceed = move |replace_path: Option<PathBuf>, cx: &mut gpui::App| {
                    let g2 = g_proceed.clone();
                    let d2 = dir_for_proceed.clone();
                    let g_ui = g_proceed.clone();
                    let d_ui = dir_for_proceed.clone();
                    let fname = name_for_proceed.clone();
                    let c_bg = target_cat_id.clone();
                    let c_ui = target_cat_id.clone();
                    let o_dir = override_dir.clone();
                    let _g = guard_proceed.clone();
                    if awaiting {
                        cx.spawn(async move |cx| {
                            let _g = _g;
                            cx.background_executor()
                                .spawn(async move {
                                    recycle_replaced(replace_path, &d2, &fname);
                                    if let Some(ref cid) = c_bg {
                                        crate::hd_categories::assign_gid(&g2, Some(cid));
                                    }
                                    let _ = unpause_remote_gid(g2, o_dir);
                                })
                                .await;
                            let _ = cx.update(|cx| {
                                if force_front {
                                    reveal_downloads(cx);
                                }
                                download_source_with_hash_and_category(Source::Follow(g_ui), None, c_ui, d_ui, cx);
                            });
                        })
                        .detach();
                    } else {
                        if let Some(ref cid) = c_bg {
                            let g_cat = g_ui.clone();
                            let cid_c = cid.clone();
                            cx.background_executor().spawn(async move { crate::hd_categories::assign_gid(&g_cat, Some(&cid_c)) }).detach();
                        }
                        drop(_g);
                        if force_front {
                            reveal_downloads(cx);
                        }
                        download_source_with_hash_and_category(Source::Follow(g_ui), None, c_ui, d_ui, cx);
                    }
                };
                if awaiting {
                    let check_dir = url_cat.as_ref().and_then(|c| c.folder.clone()).unwrap_or_else(|| dir.clone());
                    check_existing_file_then(
                        &check_dir,
                        &name,
                        on_proceed,
                        move |cx| {
                            let _g = guard_cancel.clone();
                            let g = g_cancel.clone();
                            cx.background_executor().spawn(async move { remove_remote_gid(g) }).detach();
                            cx.defer(|cx| crate::last_window::settle(cx, false));
                        },
                        cx,
                    );
                } else {
                    on_proceed(None, cx);
                }
                return;
            }
            let g_cancel = gid.clone();
            let guard_cancel = guard.clone();
            let fname = name.clone();
            ask_exists_then_folder(
                name.clone(),
                name,
                dir,
                url_cat.map(|c| c.id),
                url_reason,
                std::rc::Rc::new(move |chosen, category, replace, cx| {
                    let (guard, gid, fname) = (guard.clone(), gid.clone(), fname.clone());
                    cx.spawn(async move |cx| {
                        let _guard = guard;
                        let (g, dir, cat) = (gid.clone(), chosen.clone(), category.clone());
                        let started = cx
                            .background_executor()
                            .spawn(async move {
                                recycle_replaced(replace, &dir, &fname);
                                if let Some(ref id) = cat {
                                    crate::hd_categories::assign_gid(&g, Some(id));
                                }
                                unpause_remote_gid(g, Some(dir))
                            })
                            .await;
                        if let Err(e) = started {
                            log::warn!("unpause_remote_gid failed: {e}");
                        }
                        let _ = cx.update(|cx| {
                            if force_front {
                                reveal_downloads(cx);
                            }
                            download_source_with_hash_and_category(Source::Follow(gid), None, category, chosen, cx);
                        });
                    })
                    .detach();
                }),
                std::rc::Rc::new(move |cx| {
                    let _guard = guard_cancel.clone();
                    let g = g_cancel.clone();
                    cx.background_executor().spawn(async move { remove_remote_gid(g) }).detach();
                    cx.defer(|cx| crate::last_window::settle(cx, false));
                }),
                cx,
            );
        };
        #[cfg(windows)]
        if let Some(item) = bin_hit {
            let is_part = item.name.to_ascii_lowercase().ends_with(".hdpart");
            let paused_for_bin = !awaiting;
            let g_pause = gid.clone();
            if paused_for_bin {
                cx.background_executor()
                    .spawn(async move {
                        if let Some(r) = running() {
                            let _ = r.call("aria2.pause", vec![json!(g_pause)]);
                        }
                    })
                    .await;
            }
            let effective_awaiting = awaiting || paused_for_bin;
            let (g_restore, g_fresh, g_cancel) = (gid.clone(), gid.clone(), gid.clone());
            let (d_restore, d_fresh) = (real_dir.clone(), real_dir);
            let n_fresh = name;
            let guard_restore = ask_guard.clone();
            let guard_fresh = ask_guard.clone();
            let guard_cancel = ask_guard.clone();
            let part = item.clone();
            let url_cat_fresh = url_cat.clone();
            let url_reason_fresh = url_reason.clone();
            let _ = cx.update(|cx| {
                prompt_recycle_bin_match(
                    item,
                    is_part,
                    move |cx| {
                        if is_part {
                            let g = g_restore.clone();
                            let d = d_restore.clone();
                            let guard_r = guard_restore.clone();
                            let part = part.clone();
                            cx.spawn(async move |cx| {
                                let _g = guard_r;
                                let g_un = g.clone();
                                cx.background_executor()
                                    .spawn(async move {
                                        go_on_with_restored(&g_un, &part);
                                    })
                                    .await;
                                let _ = cx.update(|cx| {
                                    if force_front {
                                        reveal_downloads(cx);
                                    }
                                    download_source(Source::Follow(g), d, cx);
                                });
                            })
                            .detach();
                        } else {
                            let _g = guard_restore.clone();
                            let g = g_restore.clone();
                            cx.background_executor().spawn(async move { remove_remote_gid(g) }).detach();
                            cx.defer(|cx| crate::last_window::settle(cx, false));
                        }
                    },
                    move |cx| {
                        open_folder_or_follow(g_fresh.clone(), n_fresh.clone(), d_fresh.clone(), effective_awaiting, ask_enabled, force_front, url_cat_fresh.clone(), url_reason_fresh.clone(), guard_fresh.clone(), cx);
                    },
                    move |cx| {
                        let _g = guard_cancel.clone();
                        let g = g_cancel.clone();
                        cx.background_executor().spawn(async move { remove_remote_gid(g) }).detach();
                        cx.defer(|cx| crate::last_window::settle(cx, false));
                    },
                    cx,
                );
            });
            return;
        }
        let _ = cx.update(|cx| {
            open_folder_or_follow(gid, name, real_dir, awaiting, ask_enabled, force_front, url_cat, url_reason, ask_guard, cx);
        });
    })
    .detach();
}

/// The speed limits, slow mode with its schedule, and the queue's size. hyperdownload keeps them (its own page and the browsers' popup
/// change them too), so they are read from it and changed there: a second copy in rustyfiles' settings would only drift apart.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Limits {
    /// KB/s, 0: no limit.
    pub down: u64,
    pub up: u64,
    pub slow: bool,
    pub slow_down: u64,
    pub slow_up: u64,
    pub scheduled: bool,
    /// Minutes after midnight.
    pub from: u64,
    pub to: u64,
    /// Monday is bit 0.
    pub days: u64,
    /// Downloads at a time, 0: no limit.
    pub at_once: u64,
}

/// What hyperdownload has when nothing was ever changed.
const LIMITS: Limits =
    Limits { down: 0, up: 0, slow: false, slow_down: 1024, slow_up: 256, scheduled: false, from: 9 * 60, to: 23 * 60, days: 0x7f, at_once: 0 };

/// The most downloads at a time hyperdownload takes.
pub const MOST_AT_ONCE: u64 = 10;

static LIMITS_SEEN: std::sync::Mutex<Limits> = std::sync::Mutex::new(LIMITS);

/// From `aria2.getGlobalOption` (text) or `options.json` (numbers); both use the same names. What is missing is `or`'s. Pure.
fn limits_of(v: &Value, or: Limits) -> Limits {
    let num = |k: &str| v.get(k).and_then(|x| x.as_u64().or_else(|| x.as_str()?.parse().ok()));
    let on = |k: &str| v.get(k).and_then(|x| x.as_bool().or_else(|| x.as_str()?.parse().ok()));
    let kb = |k: &str, or: u64| num(k).map_or(or, |n| n.div_ceil(1024));
    Limits {
        down: kb("max-overall-download-limit", or.down),
        up: kb("max-overall-upload-limit", or.up),
        slow: on("hd-slow-mode").unwrap_or(or.slow),
        slow_down: kb("hd-alt-download-limit", or.slow_down),
        slow_up: kb("hd-alt-upload-limit", or.slow_up),
        scheduled: on("hd-slow-schedule-enabled").unwrap_or(or.scheduled),
        from: num("hd-slow-schedule-start").unwrap_or(or.from),
        to: num("hd-slow-schedule-end").unwrap_or(or.to),
        days: num("hd-slow-schedule-days").unwrap_or(or.days),
        at_once: num("max-concurrent-downloads").unwrap_or(or.at_once),
    }
}

/// The limits as last seen (no wait: for drawing).
pub fn limits() -> Limits {
    *LIMITS_SEEN.lock().unwrap_or_else(|e| e.into_inner())
}

/// Looks at the limits again, from the running add-on or else from its file. Whether they changed. Blocking: off the UI thread.
pub fn look_at_limits(rpc: Option<&Rpc>) -> bool {
    let answer = match rpc {
        Some(r) => r.call("aria2.getGlobalOption", vec![]).ok(),
        None => data_dir().and_then(|d| std::fs::read(d.join("options.json")).ok()).and_then(|b| serde_json::from_slice(&b).ok()),
    };
    let Some(answer) = answer else { return false };
    let now = limits_of(&answer, LIMITS);
    std::mem::replace(&mut *LIMITS_SEEN.lock().unwrap_or_else(|e| e.into_inner()), now) != now
}

/// How videos are watched, by hyperdownload's own options.
#[derive(Clone, Debug, PartialEq)]
pub struct Watching {
    /// "built-in", or the id of one of `players`.
    pub player: String,
    pub language: String,
    pub remember: bool,
    pub passthrough: bool,
    /// A finished web video opens in DirectLook.
    pub directlook: bool,
    /// The players on this PC (id, name). `None`: not known, hyperdownload was not running.
    pub players: Option<Vec<(String, String)>>,
}

static WATCHING_SEEN: std::sync::Mutex<Option<Watching>> = std::sync::Mutex::new(None);

impl Default for Watching {
    /// What hyperdownload has when nothing was ever changed.
    fn default() -> Self {
        Self { player: "built-in".into(), language: "tr".into(), remember: true, passthrough: false, directlook: false, players: None }
    }
}

/// From hyperdownload's answer (text) or `options.json`; what is missing is `or`'s. Pure.
fn watching_of(v: &Value, or: Watching) -> Watching {
    let text = |k: &str, or: String| v.get(k).and_then(Value::as_str).map_or(or, str::to_string);
    let on = |k: &str, or: bool| v.get(k).and_then(|x| x.as_bool().or_else(|| x.as_str()?.parse().ok())).unwrap_or(or);
    Watching {
        player: text("hd-player", or.player),
        language: text("hd-subtitle-language", or.language),
        remember: on("hd-remember-position", or.remember),
        passthrough: on("hd-passthrough", or.passthrough),
        directlook: on("hd-directlook", or.directlook),
        players: or.players,
    }
}

/// A code hyperdownload takes for the subtitles' language. Pure.
pub fn is_language(code: &str) -> bool {
    (2..=3).contains(&code.len()) && code.bytes().all(|b| b.is_ascii_alphabetic())
}

/// As they were at the last look.
pub fn watching() -> Watching {
    WATCHING_SEEN.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default()
}

/// Looks at them again, as `look_at_limits` does. The players are asked for once: they do not change while hyperdownload runs.
pub fn look_at_watching(rpc: Option<&Rpc>) -> bool {
    let mut players = watching().players;
    let answer = match rpc {
        Some(r) if players.is_none() => r.call("hd.state", vec![]).ok().map(|mut state| {
            let named = |v: &Value| Some((v["id"].as_str()?.to_string(), v["name"].as_str()?.to_string()));
            players = state["players"].as_array().map(|all| all.iter().filter_map(named).collect());
            state["options"].take()
        }),
        Some(r) => r.call("aria2.getGlobalOption", vec![]).ok(),
        None => data_dir().and_then(|d| std::fs::read(d.join("options.json")).ok()).and_then(|b| serde_json::from_slice(&b).ok()),
    };
    let Some(answer) = answer else { return false };
    let now = watching_of(&answer, Watching { players, ..Watching::default() });
    WATCHING_SEEN.lock().unwrap_or_else(|e| e.into_inner()).replace(now.clone()) != Some(now)
}

/// Changes options of hyperdownload by their own names, starting it when it is not running (it writes them down itself). The new
/// values show at once; when it refuses them, the ones it has come back.
pub fn change_options(change: Value, cx: &mut gpui::App) {
    {
        let mut seen = LIMITS_SEEN.lock().unwrap_or_else(|e| e.into_inner());
        *seen = limits_of(&change, *seen);
    }
    {
        let mut seen = WATCHING_SEEN.lock().unwrap_or_else(|e| e.into_inner());
        *seen = Some(watching_of(&change, seen.take().unwrap_or_default()));
    }
    cx.refresh_windows();
    cx.spawn(async move |cx| {
        cx.background_executor()
            .spawn(async move {
                match connect() {
                    Ok(rpc) => {
                        if let Err(e) = rpc.call("aria2.changeGlobalOption", vec![change]) {
                            log::warn!("hyperdownload refused a setting: {e}");
                        }
                        look_at_limits(Some(&rpc));
                        look_at_watching(Some(&rpc));
                    }
                    Err(_) => {
                        look_at_limits(None);
                        look_at_watching(None);
                    }
                }
            })
            .await;
        cx.update(|cx| cx.refresh_windows());
    })
    .detach();
}

/// A limit in KB/s as hyperdownload takes it (bytes per second).
pub fn rate_text(kbps: u64) -> Value {
    json!(kbps.saturating_mul(1024).to_string())
}

/// "HH:MM" as minutes after midnight. Pure.
pub fn minutes_of(text: &str) -> Option<u64> {
    let (h, m) = text.trim().split_once(':')?;
    let part = |s: &str, below: u64| s.parse::<u64>().ok().filter(|n| (1..=2).contains(&s.len()) && *n < below);
    Some(part(h, 24)? * 60 + part(m, 60)?)
}

pub fn clock_text(minutes: u64) -> String {
    format!("{:02}:{:02}", minutes / 60, minutes % 60)
}

/// Returns available bytes on the volume containing `dir`, walking up to the nearest existing ancestor.
#[cfg(windows)]
pub fn free_disk_space(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(
            directory: *const u16,
            free_bytes_available: *mut u64,
            total_bytes: *mut u64,
            total_free_bytes: *mut u64,
        ) -> i32;
    }
    let mut cur = Some(dir);
    while let Some(p) = cur {
        if p.exists() {
            let wide: Vec<u16> = p.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
            let mut avail: u64 = 0;
            let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, std::ptr::null_mut(), std::ptr::null_mut()) };
            return (ok != 0).then_some(avail);
        }
        cur = p.parent();
    }
    None
}

#[cfg(not(windows))]
pub fn free_disk_space(_dir: &Path) -> Option<u64> {
    None
}

/// What each of a torrent's files already takes on the disk under `dir`, for the free space questions: to seed files that are there,
/// or to go on after a reinstall, needs little or no room. What the disk holds, not the length: an unfinished file has its full length
/// from the start. Several files lie in a folder of the torrent's name, as hyperdownload saves them. Blocking.
pub(crate) fn torrent_bytes_there(name: &str, files: &[(String, u64)], dir: &Path) -> Vec<u64> {
    let root = match files.len() {
        0 | 1 => Some(dir.to_path_buf()),
        _ => safe_filename_component(name).map(|n| dir.join(n)),
    };
    root.map_or_else(|| vec![0; files.len()], |root| torrent_bytes_in(files, &root))
}

/// The same when the files lie in `root` itself.
pub(crate) fn torrent_bytes_in(files: &[(String, u64)], root: &Path) -> Vec<u64> {
    if !root.is_dir() {
        return vec![0; files.len()];
    }
    files
        .iter()
        .map(|(path, len)| {
            let file = root.join(path);
            let Some(plain) = std::fs::metadata(&file).ok().filter(|m| m.is_file()).map(|m| m.len()) else { return 0 };
            rf_win::fileinfo::held_bytes(&file).unwrap_or(plain).min(*len)
        })
        .collect()
}

/// The options that put the files of the torrent `name` (it has `count`) into `root` itself. hyperdownload gives a torrent of several
/// files a folder with its name in the one it is told, so a `root` of that name was made twice, `name\name`. A version that does not
/// know "hd-own-folder" gets the usual case right as well.
pub(crate) fn torrent_dir_options(root: &Path, name: &str, count: usize) -> Value {
    if count > 1 {
        if root.file_name().is_some_and(|n| n == name)
            && let Some(parent) = root.parent()
        {
            return json!({ "dir": parent.display().to_string() });
        }
        return json!({ "dir": root.display().to_string(), "hd-own-folder": "false" });
    }
    json!({ "dir": root.display().to_string() })
}

/// Whether the category `id` saves torrents without a folder of their own. Reads the disk.
fn saves_flat(id: Option<&str>) -> bool {
    id.is_some_and(|id| crate::hd_categories::load().categories.iter().any(|c| c.id == id && c.subfolder_mode == "flat"))
}

/// Says no when what is still missing of a torrent's chosen files does not fit in `dir` (hyperdownload looks at web downloads only).
/// Blocking.
fn room_for_torrent(torrent: &[u8], chosen: Option<&[usize]>, dir: &Path) -> anyhow::Result<()> {
    let Some((name, files)) = torrent_file_list(torrent) else { return Ok(()) };
    let there = torrent_bytes_there(&name, &files, dir);
    let need: u64 = files
        .iter()
        .zip(there)
        .enumerate()
        .filter(|(i, _)| chosen.is_none_or(|c| c.contains(i)))
        .map(|(_, ((_, len), there))| len - there)
        .sum();
    if let Some(free) = free_disk_space(dir).filter(|free| need > *free) {
        anyhow::bail!(
            "{}",
            crate::t!("{dir} konumunda yeterli alan yok: {need} gerekiyor, {free} boş.")
                .replace("{dir}", &dir.display().to_string())
                .replace("{need}", &rf_core::format::size(need))
                .replace("{free}", &rf_core::format::size(free))
        );
    }
    Ok(())
}

/// hyperdownload's own window program, beside its engine, when the installed version has one (0.3 and later).
pub fn window_exe() -> Option<PathBuf> {
    crate::addons::program(ID).map(|e| e.with_file_name("hyperdownload-window.exe")).filter(|p| p.is_file())
}

/// Starts hyperdownload's window with `args`, or returns `false` when embedded-only (no `hyperdownload-window.exe`).
pub fn open_window(args: Vec<String>, cx: &mut gpui::App) -> bool {
    let Some(exe) = window_exe() else { return false };
    crate::addons_page::start_program_with(exe, args, cx);
    true
}

/// Watch a torrent's file: hyperdownload's own player when it has one, else DirectLook on the engine's stream.
pub fn watch(gid: &str, file: usize, stream: PathBuf, cx: &mut gpui::App) {
    if open_window(vec!["--watch".into(), gid.to_string(), file.to_string()], cx) {
        return;
    }
    crate::look::ipc::send(crate::look::ipc::Msg::Show(stream, crate::look::ShowOpts::default()), true);
}

// ------------------------------------------------------------------ one download: a fresh link, force start, a limit, trackers

/// Replaces the URL of an expired/paused/error HTTP download while keeping `.hdpart` progress (`hd.setUrl`).
pub fn set_url(gid: &str, url: &str) -> Result<(), String> {
    let r = running().ok_or_else(|| crate::t!("hyperdownload çalışmıyor").to_string())?;
    r.call("hd.setUrl", vec![json!(gid), json!(url)]).map(|_| ())
}

/// Forces a queued or paused download to start immediately bypassing the concurrent limit (`aria2.forceStart`).
pub fn force_start(gid: &str) -> Result<(), String> {
    let r = running().ok_or_else(|| crate::t!("hyperdownload çalışmıyor").to_string())?;
    r.call("aria2.forceStart", vec![json!(gid)]).map(|_| ())
}

/// Sets a per-download speed cap in KB/s (`0` = unlimited) via `aria2.changeOption`.
pub fn set_item_download_limit(gid: &str, kbps: u64) -> Result<(), String> {
    let r = running().ok_or_else(|| crate::t!("hyperdownload çalışmıyor").to_string())?;
    let val = if kbps == 0 { "0".to_string() } else { format!("{kbps}K") };
    r.call("aria2.changeOption", vec![json!(gid), json!({ "max-download-limit": val })]).map(|_| ())
}

/// The trackers of a torrent (addresses) and the peers it is connected to, as `hd.trackers` and `hd.peers` give them.
pub fn trackers_and_peers(gid: &str) -> (Option<Value>, Option<Value>) {
    let Some(r) = running() else { return (None, None) };
    let ask = |method: &str| r.call(method, vec![json!(gid)]).ok();
    (ask("hd.trackers"), ask("hd.peers"))
}

/// Reannounces a torrent to its trackers (`hd.reannounce`).
pub fn reannounce(gid: &str) -> Result<(), String> {
    let r = running().ok_or_else(|| crate::t!("hyperdownload çalışmıyor").to_string())?;
    r.call("hd.reannounce", vec![json!(gid)]).map(|_| ())
}

/// Adds tracker URLs to a torrent (`hd.addTrackers`). Returns the count added.
pub fn add_trackers(gid: &str, urls: Vec<String>) -> Result<u64, String> {
    let r = running().ok_or_else(|| crate::t!("hyperdownload çalışmıyor").to_string())?;
    let v = r.call("hd.addTrackers", vec![json!(gid), json!(urls)])?;
    Ok(v.get("added").and_then(Value::as_u64).unwrap_or(0))
}

// ------------------------------------------------------------------ archives unpacked when they are down

static ACTIVE_AUTO_EXTRACTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Number of background auto-extract jobs currently running (used by the queue-finish power countdown).
pub fn active_auto_extracts() -> usize {
    ACTIVE_AUTO_EXTRACTS.load(std::sync::atomic::Ordering::Acquire)
}

struct AutoExtractGuard;
impl AutoExtractGuard {
    fn new() -> Self {
        ACTIVE_AUTO_EXTRACTS.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self
    }
}
impl Drop for AutoExtractGuard {
    fn drop(&mut self) {
        ACTIVE_AUTO_EXTRACTS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

pub fn is_extractable_archive(path: &Path) -> bool {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    matches!(ext.as_str(), "zip" | "7z" | "rar" | "tar" | "gz" | "xz" | "bz2" | "zst" | "tgz" | "tbz2" | "txz")
}

/// Extracts `path` in the background when effective auto-extract is enabled for `category_id`.
/// Never recycles files belonging to a torrent (even if `recycle_after` is true).
pub fn maybe_auto_extract(path: PathBuf, is_torrent: bool, category_id: Option<String>, cx: &mut gpui::App) {
    if !is_extractable_archive(&path) {
        return;
    }
    let (global_on, recycle_after) = {
        let s = cx.global::<crate::settings::Settings>();
        (s.hd_auto_extract, s.hd_auto_extract_recycle)
    };
    let effective = category_id
        .as_deref()
        .and_then(|cid| crate::hd_categories::load_arc().find(cid).and_then(|c| c.auto_extract))
        .unwrap_or(global_on);
    if !effective {
        return;
    }
    let guard = AutoExtractGuard::new();
    cx.background_executor()
        .spawn(async move {
            let _g = guard;
            if !path.is_file() {
                return;
            }
            // Skip password-protected archives cleanly.
            if matches!(rf_archive::needs_password(&path), Ok(true)) {
                log::info!("auto-extract skipped (password required): {}", path.display());
                return;
            }
            // Skip multi-volume sets where any part is missing.
            let vols = rf_archive::volume_set(&path);
            if vols.len() > 1 && vols.iter().any(|p| !p.is_file()) {
                log::info!("auto-extract skipped (incomplete multi-volume set): {}", path.display());
                return;
            }
            let Some(parent) = path.parent() else { return };
            let opts = rf_archive::Options { max_bytes: Some(16u64 << 30), ..Default::default() };
            match rf_archive::extract_smart_with(&path, parent, &opts, &mut |_| {}, &|| false) {
                Ok((_, dest)) => {
                    log::info!("auto-extracted {} -> {}", path.display(), dest.display());
                    if recycle_after && !is_torrent {
                        let to_bin = if vols.len() > 1 { vols } else { vec![path.clone()] };
                        for p in &to_bin {
                            if let Err(e) = to_the_bin(p) {
                                log::warn!("{}: {e}", p.display());
                            }
                        }
                    }
                }
                Err(e) => {
                    log::warn!("auto-extract failed for {}: {e:#}", path.display());
                }
            }
        })
        .detach();
}

/// Opens a "Where to save?" dialog with category/tag selection, live save path, Save here, Choose a folder…, Cancel, and a "Don't ask again" checkbox.
pub fn ask_save_folder(
    label: String,
    default_dir: PathBuf,
    on_save: impl Fn(PathBuf, Option<String>, &mut gpui::App) + 'static,
    on_cancel: impl Fn(&mut gpui::App) + 'static,
    cx: &mut gpui::App,
) {
    ask_save_folder_with_category(label, default_dir, None, on_save, on_cancel, cx);
}

/// Same as [`ask_save_folder`], with an optional pre-selected category.
pub fn ask_save_folder_with_category(
    label: String,
    default_dir: PathBuf,
    initial_category: Option<String>,
    on_save: impl Fn(PathBuf, Option<String>, &mut gpui::App) + 'static,
    on_cancel: impl Fn(&mut gpui::App) + 'static,
    cx: &mut gpui::App,
) {
    ask_save_folder_inner(label, default_dir, initial_category, None, std::rc::Rc::new(on_save), std::rc::Rc::new(on_cancel), cx);
}

struct SaveDownloadForm {
    label: String,
    default_dir: PathBuf,
    current_dir: PathBuf,
    /// The free space where it would be saved, once looked up.
    free: (PathBuf, Option<u64>),
    categories: Vec<crate::hd_categories::Category>,
    selected_cat: Option<String>,
    auto_reason: Option<gpui::SharedString>,
    dont_ask: bool,
    focus: gpui::FocusHandle,
}

/// The category, why it was chosen, and the folder "Save download to..." opens with.
fn save_dialog_start(
    store: &crate::hd_categories::Store,
    label: &str,
    default_dir: &Path,
    initial_category: Option<String>,
    auto_reason: Option<String>,
) -> (Option<String>, Option<String>, PathBuf) {
    let (category, reason) = if let Some(id) = initial_category.filter(|id| store.find(id).is_some()) {
        (Some(id), auto_reason)
    } else if let Some((cat, kw)) = store.match_keyword(label) {
        (Some(cat.id.clone()), Some(kw))
    } else if let Some((cat, ext)) = store.match_extension_with_reason(label) {
        (Some(cat.id.clone()), Some(ext))
    } else if let Some(last_id) = store.last_category.as_deref().filter(|id| store.find(id).is_some()) {
        (Some(last_id.to_string()), Some(crate::t!("Son kullanılan").to_string()))
    } else {
        (None, None)
    };
    let dir = category.as_deref().and_then(|id| store.find(id)).and_then(|c| c.folder.clone()).unwrap_or_else(|| default_dir.to_path_buf());
    (category, reason, dir)
}

/// "The file already exists" for the folder the dialog opens with, then "Save download to...". The first question is not asked
/// again for that folder; another folder that is chosen is looked at too. `label` is what the dialog shows, `name` the file looked
/// for (empty: not known). `on_go`: the folder, the category, the file to replace.
fn ask_exists_then_folder(
    label: String,
    name: String,
    default_dir: PathBuf,
    initial_category: Option<String>,
    auto_reason: Option<String>,
    on_go: std::rc::Rc<dyn Fn(PathBuf, Option<String>, Option<PathBuf>, &mut gpui::App)>,
    on_cancel: std::rc::Rc<dyn Fn(&mut gpui::App)>,
    cx: &mut gpui::App,
) {
    let first = save_dialog_start(&crate::hd_categories::load_arc(), &label, &default_dir, initial_category.clone(), None).2;
    let cancel_first = on_cancel.clone();
    let (first_dir, first_name) = (first.clone(), name.clone());
    check_existing_file_then(
        &first_dir,
        &first_name,
        move |replace, cx| {
            let (first, name, on_go, cancel) = (first.clone(), name.clone(), on_go.clone(), on_cancel.clone());
            ask_save_folder_inner(
                label.clone(),
                default_dir.clone(),
                initial_category.clone(),
                auto_reason.clone(),
                std::rc::Rc::new(move |chosen, category, cx| {
                    if norm_root_key(&chosen) == norm_root_key(&first) {
                        on_go(chosen, category, replace.clone(), cx);
                        return;
                    }
                    let (go, cancel, dir) = (on_go.clone(), cancel.clone(), chosen.clone());
                    check_existing_file_then(&chosen, &name, move |replace, cx| go(dir.clone(), category.clone(), replace, cx), move |cx| cancel(cx), cx);
                }),
                on_cancel.clone(),
                cx,
            );
        },
        move |cx| cancel_first(cx),
        cx,
    );
}

impl SaveDownloadForm {
    fn new(
        label: String,
        default_dir: PathBuf,
        initial_category: Option<String>,
        auto_reason: Option<String>,
        cx: &mut gpui::Context<Self>,
    ) -> Self {
        let store = crate::hd_categories::load_arc();
        let (selected_cat, auto_reason, current_dir) = save_dialog_start(&store, &label, &default_dir, initial_category, auto_reason);
        let categories = store.categories.clone();
        Self { label, default_dir, current_dir, free: (PathBuf::new(), None), categories, selected_cat, auto_reason: auto_reason.map(Into::into), dont_ask: false, focus: cx.focus_handle() }
    }

    /// The free space of the folder shown. Looked up in the background: a category's folder may be on a share that is asleep.
    fn free_bytes(&mut self, cx: &mut gpui::Context<Self>) -> Option<u64> {
        if self.free.0 != self.current_dir {
            self.free = (self.current_dir.clone(), None);
            let dir = self.current_dir.clone();
            cx.spawn(async move |this, cx| {
                let look = dir.clone();
                let free = cx.background_executor().spawn(async move { free_disk_space(&look) }).await;
                let _ = this.update(cx, |form, cx| {
                    if form.free.0 == dir {
                        form.free.1 = free;
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        self.free.1
    }
}

impl gpui::Render for SaveDownloadForm {
    fn render(&mut self, window: &mut gpui::Window, cx: &mut gpui::Context<Self>) -> impl gpui::IntoElement {
        use rf_ui::IconName as L;
        use rf_ui::{Icon, h_flex, v_flex};
        use rf_ui::FluentBuilder as _;
        use gpui::*;

        let p = crate::theme::Palette::for_window(window);
        let sel_cat = self.selected_cat.as_deref().and_then(|id| self.categories.iter().find(|c| c.id == id));
        let folder_tint = sel_cat
            .filter(|c| c.folder.is_some())
            .map(|c| crate::hd_categories::color_hsla(c.color))
            .unwrap_or(p.text_secondary);
        let hover = p.hover;
        let on_dont = self.dont_ask;
        v_flex()
            .gap_3()
            .track_focus(&self.focus)
            .when(!self.label.is_empty(), |d| {
                d.child(div().text_sm().font_weight(FontWeight::MEDIUM).text_color(p.text).child(self.label.clone()))
            })
            .when(!self.categories.is_empty(), |d| {
                let none_on = self.selected_cat.is_none();
                let mut bar = h_flex()
                    .gap_1p5()
                    .flex_wrap()
                    .child(
                        div()
                            .id("save-cat-none")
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
                            .child(crate::t!("Yok"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.selected_cat = None;
                                this.auto_reason = None;
                                this.current_dir = this.default_dir.clone();
                                window.focus(&this.focus, cx);
                                cx.notify();
                            })),
                    );
                for (ci, cat) in self.categories.iter().enumerate() {
                    let active = self.selected_cat.as_deref() == Some(cat.id.as_str());
                    let c_hsla = crate::hd_categories::color_hsla(cat.color);
                    let id = cat.id.clone();
                    let folder = cat.folder.clone();
                    let tip_text = folder.as_ref().map(|f| f.display().to_string());
                    let chip = h_flex()
                        .id(("save-cat", ci))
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
                        .when_some(tip_text, |el, tip| {
                            el.tooltip(move |_, cx| rf_ui::tooltip::text(&tip, cx))
                        })
                        .child(div().size(px(8.)).rounded_full().bg(c_hsla).flex_shrink_0())
                        .child(cat.name.clone())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.selected_cat = Some(id.clone());
                            this.auto_reason = None;
                            this.current_dir = folder.clone().unwrap_or_else(|| this.default_dir.clone());
                            window.focus(&this.focus, cx);
                            cx.notify();
                        }));
                    bar = bar.child(chip);
                }
                d.child(
                    v_flex()
                        .gap_1()
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(div().text_xs().text_color(p.text_secondary).child(crate::t!("Kategori")))
                                .when_some(self.auto_reason.clone(), |el, reason| {
                                    el.child(
                                        div()
                                            .h(px(20.))
                                            .px_2()
                                            .flex()
                                            .items_center()
                                            .rounded_full()
                                            .border_1()
                                            .border_color(p.accent.opacity(0.45))
                                            .bg(p.accent.opacity(0.10))
                                            .text_xs()
                                            .text_color(p.accent)
                                            .child(crate::t!("Otomatik: {rule}").replace("{rule}", &reason)),
                                    )
                                }),
                        )
                        .child(bar),
                )
            })
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_xs().text_color(p.text_secondary).child(crate::t!("Kaydetme konumu:")))
                    .child(
                        h_flex()
                            .px_2p5()
                            .py_2()
                            .gap_2()
                            .items_center()
                            .rounded(crate::theme::RADIUS_SM)
                            .border_1()
                            .border_color(p.border)
                            .bg(p.content_bg)
                            .child(Icon::new(L::Folder).size(px(14.)).text_color(folder_tint))
                            .child(div().flex_1().min_w_0().text_xs().text_color(p.text).child(self.current_dir.display().to_string()))
                            .when_some(self.free_bytes(cx), |el, free| {
                                el.child(
                                    div()
                                        .flex_shrink_0()
                                        .whitespace_nowrap()
                                        .text_xs()
                                        .text_color(p.text_secondary)
                                        .child(crate::t!("Boş: {size}").replace("{size}", &rf_core::format::size(free))),
                                )
                            }),
                    ),
            )
            .child(
                h_flex()
                    .id("save-dont-ask")
                    .h(px(30.))
                    .px_2()
                    .gap_2()
                    .items_center()
                    .rounded(crate::theme::RADIUS_SM)
                    .border_1()
                    .border_color(p.border)
                    .bg(p.content_bg)
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover))
                    .child(
                        div()
                            .size(px(16.))
                            .flex_shrink_0()
                            .rounded(px(4.))
                            .border_1()
                            .border_color(if on_dont { p.accent } else { p.border })
                            .when(on_dont, |d| {
                                d.bg(p.accent).flex().items_center().justify_center().child(
                                    Icon::new(L::Check).size(px(12.)).text_color(p.accent_text),
                                )
                            }),
                    )
                    .child(div().flex_1().min_w_0().truncate().text_sm().child(crate::t!("Bir daha sorma (her zaman varsayılan klasörü kullan)")))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.dont_ask = !this.dont_ask;
                        window.focus(&this.focus, cx);
                        cx.notify();
                    })),
            )
    }
}

static STANDALONE_WINDOWS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Whether a standalone HyperDownload prompt window (such as "Save download to…") is currently open.
pub fn standalone_window_open() -> bool {
    STANDALONE_WINDOWS.load(std::sync::atomic::Ordering::Relaxed) > 0
}

struct StandaloneWindowGuard;

impl StandaloneWindowGuard {
    fn new() -> Self {
        STANDALONE_WINDOWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self
    }
}

impl Drop for StandaloneWindowGuard {
    fn drop(&mut self) {
        STANDALONE_WINDOWS.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

struct SaveDownloadWindow {
    form: gpui::Entity<SaveDownloadForm>,
    on_save: std::rc::Rc<dyn Fn(PathBuf, Option<String>, &mut gpui::App)>,
    on_cancel: std::rc::Rc<dyn Fn(&mut gpui::App)>,
    answered: std::rc::Rc<std::cell::Cell<bool>>,
    prev_fg: isize,
    guard: Option<StandaloneWindowGuard>,
    glass: crate::glass_watch::WindowGlass,
    focus: gpui::FocusHandle,
}

impl SaveDownloadWindow {
    fn apply_pref(dont_ask: bool, cx: &mut gpui::App) {
        if dont_ask {
            crate::settings::update(cx, |s| s.hd_ask_folder = false);
        }
    }

    fn finish_focus(confirmed: bool, prev_fg: isize, cx: &mut gpui::App) {
        let bring = confirmed && brings_to_front(cx);
        if bring {
            cx.spawn(async move |cx| {
                cx.background_executor().timer(Duration::from_millis(60)).await;
                let _ = cx.update(|cx| {
                    if !standalone_window_open() {
                        reveal_downloads(cx);
                    }
                });
            })
            .detach();
        } else if prev_fg != 0 && !standalone_window_open() {
            restore_foreground_hwnd(prev_fg);
        }
    }

    fn save_here(&mut self, window: &mut gpui::Window, cx: &mut gpui::Context<Self>) {
        if !self.answered.replace(true) {
            let (dir, cat, dont) = self.form.read_with(cx, |f, _| (f.current_dir.clone(), f.selected_cat.clone(), f.dont_ask));
            let last_cat = cat.clone();
            cx.background_executor().spawn(async move { crate::hd_categories::remember_last_category(last_cat.as_deref()) }).detach();
            Self::apply_pref(dont, cx);
            (self.on_save)(dir, cat, cx);
        }
        let prev_fg = self.prev_fg;
        let _ = self.guard.take();
        window.remove_window();
        Self::finish_focus(true, prev_fg, cx);
    }

    fn pick_folder(&mut self, window: &mut gpui::Window, cx: &mut gpui::Context<Self>) {
        // Keep the dialog open while Browse is active so the user can review or cancel after picking.
        let weak = cx.entity().downgrade();
        let (tx, rx) = futures::channel::oneshot::channel::<Option<PathBuf>>();
        rf_win::sta::run(move |owner| {
            let _ = tx.send(rf_win::dialogs::pick(owner, crate::t!("İndirmenin kaydedileceği klasörü seçin"), rf_win::dialogs::Pick::Folder));
        });
        window
            .spawn(cx, async move |cx| {
                if let Ok(Some(picked)) = rx.await {
                    let _ = cx.update(|_, cx| {
                        let _ = weak.update(cx, |this, cx| {
                            this.form.update(cx, |f, cx| {
                                f.current_dir = picked;
                                cx.notify();
                            });
                            cx.notify();
                        });
                    });
                }
            })
            .detach();
    }

    fn cancel(&mut self, window: &mut gpui::Window, cx: &mut gpui::Context<Self>) {
        if !self.answered.replace(true) {
            (self.on_cancel)(cx);
        }
        let prev_fg = self.prev_fg;
        let _ = self.guard.take();
        window.remove_window();
        if prev_fg != 0 && !standalone_window_open() {
            restore_foreground_hwnd(prev_fg);
        }
        cx.defer(|cx| crate::last_window::settle(cx, false));
    }
}

impl gpui::Render for SaveDownloadWindow {
    fn render(&mut self, window: &mut gpui::Window, cx: &mut gpui::Context<Self>) -> impl gpui::IntoElement {
        use rf_ui::{h_flex, v_flex};
        use rf_ui::FluentBuilder as _;
        use gpui::*;

        let p = crate::theme::Palette::for_window(window);
        self.glass.sync(
            crate::theme::window_glass(),
            p.dark,
            crate::theme::cleartype_material(WindowBackgroundAppearance::MicaBackdrop),
            window,
            cx,
            |w: &mut SaveDownloadWindow| &mut w.glass,
        );
        let normal_hover = p.dialog_button_hover();
        let normal_pressed = p.dialog_button_pressed();
        let btn = |id: &'static str, label: &'static str, primary: bool| {
            div()
                .id(id)
                .min_w(px(96.))
                .h(px(32.))
                .px_4()
                .flex_shrink_0()
                .whitespace_nowrap()
                .flex()
                .items_center()
                .justify_center()
                .rounded(crate::theme::RADIUS_SM)
                .text_sm()
                .cursor_pointer()
                .when(primary, |d| {
                    d.bg(p.accent)
                        .text_color(p.accent_text)
                        .border_2()
                        .border_color(transparent_black())
                        .hover(|s| p.dialog_primary_hover(s))
                        .active(|s| s.bg(p.dialog_colored_button(p.accent, true)))
                })
                .when(!primary, |d| {
                    d.bg(p.hover)
                        .text_color(p.text)
                        .border_1()
                        .border_color(p.border)
                        .hover(move |s| s.bg(normal_hover))
                        .active(move |s| s.bg(normal_pressed))
                })
                .child(label)
        };
        v_flex()
            .size_full()
            .bg(p.content_bg)
            .text_color(p.text)
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| match ev.keystroke.key.as_str() {
                "escape" => {
                    cx.stop_propagation();
                    this.cancel(window, cx);
                }
                "enter" => {
                    cx.stop_propagation();
                    this.save_here(window, cx);
                }
                _ => {}
            }))
            .child(
                p.title_bar(
                    crate::theme::TITLEBAR_H,
                    h_flex().gap_2().items_center().text_xs().text_color(p.text_secondary).child("hyperdownload").into_any_element(),
                ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .p_5()
                    .gap_4()
                    .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child(crate::t!("İndirmeyi şuraya kaydet…")))
                    .child(div().id("save-dlg-scroll").flex_1().min_h_0().overflow_y_scroll().child(self.form.clone()))
                    .child(
                        h_flex()
                            .gap_2()
                            .justify_end()
                            .child(btn("save-dlg-here", crate::t!("Buraya kaydet"), true).on_click(cx.listener(|this, _, window, cx| this.save_here(window, cx))))
                            .child(btn("save-dlg-pick", crate::t!("Klasör seç…"), false).on_click(cx.listener(|this, _, window, cx| this.pick_folder(window, cx))))
                            .child(btn("save-dlg-cancel", crate::t!("İptal"), false).on_click(cx.listener(|this, _, window, cx| this.cancel(window, cx)))),
                    ),
            )
    }
}

fn ask_save_folder_inner(
    label: String,
    default_dir: PathBuf,
    initial_category: Option<String>,
    auto_reason: Option<String>,
    on_save: std::rc::Rc<dyn Fn(PathBuf, Option<String>, &mut gpui::App)>,
    on_cancel: std::rc::Rc<dyn Fn(&mut gpui::App)>,
    cx: &mut gpui::App,
) {
    use gpui::*;
    use std::cell::Cell;
    use std::rc::Rc;

    let prev_fg = current_external_foreground_hwnd();
    let answered = Rc::new(Cell::new(false));
    let cancel_close = on_cancel.clone();
    let cancel_err = on_cancel.clone();
    let ans_close = answered.clone();
    let ans_err = answered.clone();
    let guard = StandaloneWindowGuard::new();
    let bounds = WindowBounds::centered(None, size(px(540.), px(420.)), cx);
    let options = WindowOptions {
        window_bounds: Some(bounds),
        window_min_size: Some(size(px(460.), px(320.))),
        is_resizable: false,
        focus: true,
        show: true,
        window_background: crate::theme::cleartype_material(WindowBackgroundAppearance::MicaBackdrop),
        ..rf_ui::title_bar::window_options()
    };
    let opened = cx.open_window(options, move |window, cx| {
        window.set_window_title("hyperdownload");
        crate::glass::keep_out_of_capture(crate::look::window::hwnd_of(window));
        window.on_window_should_close(cx, move |_, cx| {
            if !ans_close.replace(true) {
                cancel_close(cx);
            }
            if prev_fg != 0 {
                cx.defer(move |cx| {
                    if !standalone_window_open() {
                        restore_foreground_hwnd(prev_fg);
                    }
                    crate::last_window::settle(cx, false);
                });
            }
            true
        });
        let form = cx.new(|cx| SaveDownloadForm::new(label, default_dir, initial_category, auto_reason, cx));
        let focus = form.read(cx).focus.clone();
        window.focus(&focus, cx);
        cx.new(|cx| SaveDownloadWindow {
            form,
            on_save,
            on_cancel,
            answered,
            prev_fg,
            guard: Some(guard),
            glass: Default::default(),
            focus: cx.focus_handle(),
        })
    });
    cx.spawn(async move |cx| match opened.await {
        Ok(handle) => {
            let _ = cx.update(|cx| {
                let _ = handle.update(cx, |_, window, _| activate_popup_window(window));
            });
        }
        Err(e) => {
            log::warn!("save download window: {e:#}");
            let _ = cx.update(|cx| {
                if !ans_err.replace(true) {
                    cancel_err(cx);
                }
            });
        }
    })
    .detach();
}

/// Where the browsers' downloads go: the folder chosen in Settings › Add-ons, else the Downloads folder.
pub fn download_folder(s: &crate::settings::Settings) -> Option<PathBuf> {
    let chosen = s.hd_downloads.trim();
    if !chosen.is_empty() {
        return Some(PathBuf::from(chosen));
    }
    dirs::download_dir()
}

/// Where the add-on keeps its lists, its torrent session and `rpc.json`.
pub(crate) fn data_dir() -> Option<PathBuf> {
    crate::settings::local_data_dir().map(|d| d.join("hyperdownload"))
}

/// A running HyperDownload: its address and secret.
#[derive(Clone)]
pub struct Rpc {
    port: u16,
    token: String,
}

/// Why nothing can be downloaded.
#[derive(Debug)]
pub enum Unavailable {
    /// The add-on is not installed (Settings > Eklentiler).
    NotInstalled,
    /// It was started but did not answer.
    NoAnswer(String),
}

/// Distinguishes a JSON-RPC error returned by HyperDownload (e.g. "no such download") from a transport/parse failure.
#[derive(Debug)]
enum RpcCallError {
    Remote(String),
    Transport(String),
}

impl RpcCallError {
    fn message(self) -> String {
        match self {
            Self::Remote(m) | Self::Transport(m) => m,
        }
    }
}

/// Shared HTTP client for local JSON-RPC polling (bypasses ambient env proxies so tokens/passwords stay on loopback).
fn rpc_agent() -> &'static ureq::Agent {
    static AGENT: std::sync::LazyLock<ureq::Agent> = std::sync::LazyLock::new(|| {
        ureq::Agent::config_builder().proxy(None).timeout_global(Some(Duration::from_secs(10))).http_status_as_error(false).build().into()
    });
    &AGENT
}

impl Rpc {
    fn call_detailed(&self, method: &str, params: Vec<Value>) -> Result<Value, RpcCallError> {
        let mut p = vec![json!(format!("token:{}", self.token))];
        p.extend(params);
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": p });
        let resp = rpc_agent()
            .post(&format!("http://127.0.0.1:{}/jsonrpc", self.port))
            .header("Content-Type", "application/json")
            .send(body.to_string())
            .map_err(|e| RpcCallError::Transport(e.to_string()))?;
        let text = resp.into_body().read_to_string().map_err(|e| RpcCallError::Transport(e.to_string()))?;
        let v: Value = serde_json::from_str(&text).map_err(|e| RpcCallError::Transport(e.to_string()))?;
        match v.get("error") {
            Some(e) => Err(RpcCallError::Remote(e.get("message").and_then(Value::as_str).unwrap_or("error").to_string())),
            None => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
        }
    }

    /// One JSON-RPC call; the secret goes first, as aria2 wants it.
    pub fn call(&self, method: &str, params: Vec<Value>) -> Result<Value, String> {
        self.call_detailed(method, params).map_err(RpcCallError::message)
    }
}

fn read_rpc(dir: &Path) -> Option<Rpc> {
    let v: Value = serde_json::from_slice(&std::fs::read(dir.join("rpc.json")).ok()?).ok()?;
    Some(Rpc { port: u16::try_from(v.get("port")?.as_u64()?).ok()?, token: v.get("token")?.as_str()?.to_string() })
}

/// Whether the program behind `r` is there. One that is too busy to answer in time is: taken for a dead one, a second was started
/// beside it on the same data (the add-on's own look does the same, its issue 35).
fn answers(r: &Rpc) -> bool {
    is_there(&r.call("aria2.getVersion", vec![]))
}

/// One too busy to answer in time is there too: taken for a dead one, its `rpc.json` was removed and nobody found it any more.
fn is_there(answer: &Result<Value, String>) -> bool {
    answer.as_ref().map_or_else(|e| e.starts_with("timeout"), |_| true)
}

/// Whether the add-on's answer says that it knows no download of that id (any more).
fn is_forgotten(error: &str) -> bool {
    error.eq_ignore_ascii_case("no such download")
}

/// How long an add-on that does not answer is asked before it is looked for anew.
const GONE_AFTER: Duration = Duration::from_secs(5);

/// The running add-on, if it is running (it is not started: a page that only looks must not start it). Blocking: off the UI thread.
pub fn running() -> Option<Rpc> {
    read_rpc(&data_dir()?).filter(answers)
}

/// The category and the folder of one link of several, when nobody picked a category for them: its own category and that one's
/// folder; with `chosen` (a folder picked in the form) that folder; else `usual`, the folder without any category. (A link of
/// no category, or of one without a folder, took those of the first link: a .pdf was filed under the videos, in their folder.)
fn place_of_link(store: &crate::hd_categories::Store, url: &str, chosen: Option<&Path>, usual: &Path) -> (Option<String>, PathBuf) {
    let category = category_of_link(store, url);
    let dir = chosen.map(Path::to_path_buf).or_else(|| category.and_then(|c| c.folder.clone())).unwrap_or_else(|| usual.to_path_buf());
    (category.map(|c| c.id.clone()), dir)
}

/// Parses one or more links (one per line), each optionally followed by ` sha256:<hex>`.
pub(crate) fn parse_link_lines(text: &str) -> Result<Vec<(String, Option<String>)>, String> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(url) = parts.next() else { continue };
        if !is_link(url) {
            return Err(format!("{}: {}", crate::t!("Bir http, https ya da magnet bağlantısı yazın"), url));
        }
        let mut sha256 = None;
        for extra in parts {
            if let Some(h) = extra.strip_prefix("sha256:").or_else(|| extra.strip_prefix("SHA256:")) {
                let h = h.trim();
                if h.len() != 64 || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err("SHA-256 must be 64 hex characters".to_string());
                }
                sha256 = Some(h.to_ascii_lowercase());
            } else {
                return Err(format!("Unexpected option on line: {extra}"));
            }
        }
        out.push((url.to_string(), sha256));
    }
    if out.is_empty() {
        return Err(crate::t!("Bir http, https ya da magnet bağlantısı yazın").to_string());
    }
    Ok(out)
}

/// Checks if `url` is already actively downloading in HyperDownload. Paused/failed links are allowed through so
/// HyperDownload automatically updates the link and resumes from saved `.hdpart` progress. Pure given the RPC status list.
#[cfg(test)]
pub(crate) fn find_duplicate_gid(statuses: &[Value], url: &str) -> Option<String> {
    let target = url.trim();
    for v in statuses {
        let st = v.get("status").and_then(Value::as_str).unwrap_or("");
        if st != "active" {
            continue;
        }
        let uri = v.pointer("/files/0/uris/0/uri").and_then(Value::as_str).unwrap_or("");
        if !uri.is_empty() && uri.eq_ignore_ascii_case(target) {
            return v.get("gid").and_then(Value::as_str).map(str::to_string);
        }
    }
    None
}

/// "Bağlantıdan indir…": asks for one or more links (one per line, optional ` sha256:<64-hex>`), filling in clipboard URL if present.
pub fn ask_link(dir: PathBuf, window: &mut gpui::Window, cx: &mut gpui::App) {
    ask_link_for_category(dir, None, window, cx)
}

/// The category a pasted link belongs to: its site first, then a word in its name, then its file type. Pure.
fn category_of_link<'a>(store: &'a crate::hd_categories::Store, url: &str) -> Option<&'a crate::hd_categories::Category> {
    if !is_link(url) {
        return None;
    }
    let name = label_of(url);
    store.match_url(url).or_else(|| store.match_keyword(&name).map(|(c, _)| c)).or_else(|| store.match_extension(&name))
}

struct LinkForm {
    textarea: gpui::Entity<rf_ui::input::InputState>,
    default_dir: PathBuf,
    custom_dir: Option<PathBuf>,
    categories: Vec<crate::hd_categories::Category>,
    selected_cat: Option<String>,
    user_picked_cat: bool,
    error: Option<gpui::SharedString>,
    _sub: gpui::Subscription,
}

impl LinkForm {
    fn match_url_in_text(categories: &crate::hd_categories::Store, text: &str) -> Option<String> {
        text.lines().filter_map(|l| l.split_whitespace().next()).find_map(|u| category_of_link(categories, u).map(|c| c.id.clone()))
    }

    fn new(
        initial: String,
        default_dir: PathBuf,
        initial_category: Option<String>,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) -> Self {
        use rf_ui::input::{InputEvent, InputState};
        let store = crate::hd_categories::load_arc();
        let categories = store.categories.clone();
        let explicit_cat = initial_category.filter(|id| categories.iter().any(|c| &c.id == id));
        let user_picked_cat = explicit_cat.is_some();
        let selected_cat = explicit_cat.or_else(|| Self::match_url_in_text(&store, &initial));
        let textarea = cx.new(|cx| {
            let mut s = InputState::new(window, cx).auto_grow(2, 8).placeholder("https://… / magnet:?…");
            s.set_value(initial, window, cx);
            s
        });
        let sub = cx.subscribe_in(&textarea, window, move |this: &mut Self, state, ev: &InputEvent, _window, cx| {
            if let InputEvent::Change = ev {
                let mut changed = this.error.take().is_some();
                if !this.user_picked_cat {
                    let text = state.read(cx).value().to_string();
                    let auto = Self::match_url_in_text(&store, &text);
                    if auto != this.selected_cat {
                        this.selected_cat = auto;
                        changed = true;
                    }
                }
                if changed {
                    cx.notify();
                }
            }
        });
        Self { textarea, default_dir, custom_dir: None, categories, selected_cat, user_picked_cat, error: None, _sub: sub }
    }

    fn effective_dir(&self) -> (PathBuf, bool) {
        if let Some(ref d) = self.custom_dir {
            return (d.clone(), true);
        }
        if let Some(f) = self
            .selected_cat
            .as_deref()
            .and_then(|id| self.categories.iter().find(|c| c.id == id))
            .and_then(|c| c.folder.clone())
        {
            return (f, true);
        }
        (self.default_dir.clone(), false)
    }

    fn has_keys(&self, window: &gpui::Window, cx: &gpui::App) -> bool {
        self.textarea.read(cx).focus_handle(cx).is_focused(window)
    }

    fn enter(&mut self, window: &mut gpui::Window, cx: &mut gpui::Context<Self>) {
        self.textarea.update(cx, |s, cx| s.focus(window, cx));
    }
}

impl gpui::Render for LinkForm {
    fn render(&mut self, window: &mut gpui::Window, cx: &mut gpui::Context<Self>) -> impl gpui::IntoElement {
        use rf_ui::IconName as L;
        use rf_ui::{Icon, h_flex, v_flex};
        use rf_ui::FluentBuilder as _;
        use gpui::*;

        let p = crate::theme::Palette::for_window(window);
        let (eff_dir, _) = self.effective_dir();
        let hover = p.hover;
        let btn_hover = p.dialog_button_hover();
        let btn_pressed = p.dialog_button_pressed();
        v_flex()
            .gap_3()
            .child(div().text_xs().text_color(p.text_secondary).child(crate::t!("Her satıra bir bağlantı (isteğe bağlı: boşluk + sha256:<hex>).")))
            .child(crate::text_menu::textarea(&self.textarea, &p, Some(if self.error.is_some() { p.danger } else { p.accent })))
            .children(self.error.clone().map(|e| div().text_xs().text_color(p.danger).child(e)))
            .when(!self.categories.is_empty(), |d| {
                let none_on = self.selected_cat.is_none();
                let mut bar = h_flex()
                    .gap_1p5()
                    .flex_wrap()
                    .child(
                        div()
                            .id("link-cat-none")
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
                            .child(crate::t!("Yok"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.selected_cat = None;
                                this.custom_dir = None;
                                this.user_picked_cat = true;
                                cx.notify();
                            })),
                    );
                for (ci, cat) in self.categories.iter().enumerate() {
                    let active = self.selected_cat.as_deref() == Some(cat.id.as_str());
                    let c_hsla = crate::hd_categories::color_hsla(cat.color);
                    let id = cat.id.clone();
                    bar = bar.child(
                        h_flex()
                            .id(("link-cat", ci))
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
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.selected_cat = Some(id.clone());
                                this.custom_dir = None;
                                this.user_picked_cat = true;
                                cx.notify();
                            })),
                    );
                }
                d.child(
                    v_flex()
                        .gap_1()
                        .child(div().text_xs().text_color(p.text_secondary).child(crate::t!("Kategori")))
                        .child(bar),
                )
            })
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_xs().text_color(p.text_secondary).child(crate::t!("Kaydetme konumu:")))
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
                                    .rounded(crate::theme::RADIUS_SM)
                                    .border_1()
                                    .border_color(p.border)
                                    .bg(p.content_bg)
                                    .child(Icon::new(L::Folder).size(px(14.)).text_color(p.text_secondary))
                                    .child(div().flex_1().min_w_0().truncate().text_xs().text_color(p.text).child(eff_dir.display().to_string())),
                            )
                            .child(
                                h_flex()
                                    .id("link-pick-dir")
                                    .h(px(30.))
                                    .px_2p5()
                                    .gap_1p5()
                                    .flex_shrink_0()
                                    .items_center()
                                    .rounded(crate::theme::RADIUS_SM)
                                    .border_1()
                                    .border_color(p.border)
                                    .bg(p.hover)
                                    .text_xs()
                                    .text_color(p.text)
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(btn_hover))
                                    .active(move |s| s.bg(btn_pressed))
                                    .child(Icon::new(L::FolderOpen).size(px(13.)).text_color(p.text_secondary))
                                    .child(crate::t!("Klasör seç…"))
                                    .on_click(cx.listener(|_, _, window, cx| {
                                        let weak = cx.entity().downgrade();
                                        let (tx, rx) = futures::channel::oneshot::channel::<Option<PathBuf>>();
                                        rf_win::sta::run(move |owner| {
                                            let _ = tx.send(rf_win::dialogs::pick(owner, crate::t!("İndirmenin kaydedileceği klasörü seçin"), rf_win::dialogs::Pick::Folder));
                                        });
                                        window
                                            .spawn(cx, async move |cx| {
                                                if let Ok(Some(picked)) = rx.await {
                                                    let _ = cx.update(|_, cx| {
                                                        let _ = weak.update(cx, |f, cx| {
                                                            f.custom_dir = Some(picked);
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
    }
}

/// Same as [`ask_link`], automatically tagging started downloads with `category_id` when provided.
pub fn ask_link_for_category(dir: PathBuf, category_id: Option<String>, window: &mut gpui::Window, cx: &mut gpui::App) {
    let initial = cx.read_from_clipboard().and_then(|c| c.text()).map(|t| t.trim().to_string()).filter(|t| is_link(t)).unwrap_or_default();
    ask_links(initial, dir, category_id, window, cx)
}

/// What was dropped on the downloads page, sorted: the .torrent files, and the links (a link dragged out of a browser arrives as an
/// internet shortcut, a `.url` file). Anything else is left out. Blocking: off the UI thread.
fn sort_dropped(paths: &[PathBuf]) -> (Vec<PathBuf>, Vec<String>) {
    let is = |p: &Path, ext: &str| p.extension().is_some_and(|e| e.eq_ignore_ascii_case(ext));
    let torrents = paths.iter().filter(|p| is(p, "torrent") && p.is_file()).cloned().collect();
    #[cfg(windows)]
    let links = paths.iter().filter(|p| is(p, "url")).filter_map(|p| rf_win::internet_shortcut::read(p).ok()).map(|s| s.url).filter(|u| is_link(u)).collect();
    #[cfg(not(windows))]
    let links = Vec::new();
    (torrents, links)
}

/// Links and .torrent files dropped on the downloads page: the links come up in the "Download from a link" question, the torrents
/// start as from their own menu, in the download folder.
pub fn dropped(paths: Vec<PathBuf>, window: &mut gpui::Window, cx: &mut gpui::App) {
    let Some(dir) = download_folder(cx.global::<crate::settings::Settings>()) else { return };
    let win = window.window_handle();
    cx.spawn(async move |cx| {
        let (torrents, links) = cx.background_executor().spawn(async move { sort_dropped(&paths) }).await;
        cx.update(|cx| {
            let _ = win.update(cx, |_, window, cx| {
                if torrents.is_empty() && links.is_empty() {
                    crate::prompt::notice(
                        crate::t!("Bu indirilemez"),
                        crate::t!("Buraya bir web bağlantısı, magnet bağlantısı ya da .torrent dosyası bırakın.").to_string(),
                        window,
                        cx,
                    );
                } else if !links.is_empty() {
                    ask_links(links.join("\n"), dir.clone(), None, window, cx);
                }
            });
            for file in torrents {
                download_torrent(file, dir.clone(), cx);
            }
        });
    })
    .detach();
}

fn ask_links(initial: String, dir: PathBuf, category_id: Option<String>, window: &mut gpui::Window, cx: &mut gpui::App) {
    use crate::prompt::{Body, Button, Kind};
    use std::cell::RefCell;
    use std::rc::Rc;

    let cat_title = category_id
        .as_deref()
        .and_then(|id| crate::hd_categories::load_arc().find(id).map(|c| c.name.clone()));
    let title = match cat_title {
        Some(name) => format!("{} ({name})", crate::t!("Bağlantıdan indir")),
        None => crate::t!("Bağlantıdan indir").to_string(),
    };
    let default_dir = if category_id.is_some() {
        download_folder(cx.global::<crate::settings::Settings>()).unwrap_or_else(|| dir.clone())
    } else {
        dir
    };
    let form: Rc<RefCell<Option<gpui::WeakEntity<LinkForm>>>> = Rc::default();
    let made = form.clone();
    let body: crate::prompt::MakeBody = Box::new(move |_submit, window, cx| {
        let view = cx.new(|cx| LinkForm::new(initial, default_dir, category_id, window, cx));
        *made.borrow_mut() = Some(view.downgrade());
        let (keys, enter) = (view.clone(), view.clone());
        Body {
            view: view.into(),
            has_keys: Rc::new(move |window, cx| keys.read(cx).has_keys(window, cx)),
            enter: Rc::new(move |_, window, cx| enter.update(cx, |f, cx| f.enter(window, cx))),
        }
    });
    crate::prompt::show_form(
        title,
        None,
        body,
        vec![
            Button::new(crate::t!("İndir"), Kind::Primary, move |_, _, cx| {
                let Some(view) = form.borrow().as_ref().and_then(gpui::WeakEntity::upgrade) else { return Ok(()) };
                let (text, eff_dir, own_dir, usual_dir, chosen_cat, user_picked) = view.read_with(cx, |f, cx| {
                    let (d, _) = f.effective_dir();
                    (f.textarea.read(cx).value().to_string(), d, f.custom_dir.clone(), f.default_dir.clone(), f.selected_cat.clone(), f.user_picked_cat)
                });
                let entries = match parse_link_lines(&text) {
                    Ok(e) => e,
                    Err(err) => {
                        view.update(cx, |f, cx| {
                            f.error = Some(err.into());
                            cx.notify();
                        });
                        return Err(String::new());
                    }
                };
                if entries.len() == 1 {
                    let (u, sha) = entries.into_iter().next().unwrap();
                    download_checked_with_category(u, sha, chosen_cat, eff_dir, cx);
                } else {
                    let cat_store = crate::hd_categories::load_arc();
                    for (u, sha) in entries {
                        let (cat_id, target_dir) = if user_picked {
                            (chosen_cat.clone(), eff_dir.clone())
                        } else {
                            place_of_link(&cat_store, &u, own_dir.as_deref(), &usual_dir)
                        };
                        // Avoid stacking many modal Recycle Bin prompts during bulk multi-line pastes.
                        download_source_with_options(Source::Link(u), sha, cat_id, target_dir, false, false, cx);
                    }
                }
                Ok(())
            }),
            Button::cancel(),
        ],
        window,
        cx,
    );
}

/// hyperdownload's own options, by its names. Blocking: off the UI thread.
pub fn get_global_options() -> Value {
    connect().ok().and_then(|r| r.call("aria2.getGlobalOption", vec![]).ok()).unwrap_or_default()
}

/// The running add-on, started first when it is not running. Blocking (up to ~15 s the first time): call it off the UI thread.
pub fn connect() -> Result<Rpc, Unavailable> {
    let dir = data_dir().ok_or(Unavailable::NoAnswer("no data folder".into()))?;
    if let Some(r) = read_rpc(&dir).filter(answers) {
        return Ok(r);
    }
    let exe = crate::addons::program(ID).ok_or(Unavailable::NotInstalled)?;
    register_host();
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::remove_file(dir.join("rpc.json"));
    let downloads = download_folder(&crate::settings::Settings::load_readonly().unwrap_or_default()).unwrap_or_else(|| dir.clone());
    let mut cmd = std::process::Command::new(&exe);
    cmd.arg("serve").arg("--data").arg(&dir).arg("--downloads").arg(&downloads);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // no console window; not tied to this process (it goes on with the downloads when rustyfiles closes)
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        cmd.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
    }
    cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    // (the variables of a test copy are not handed on: the add-on has its own folders by its arguments)
    cmd.env_remove("RUSTYFILES_CONFIG_DIR");
    cmd.spawn().map_err(|e| Unavailable::NoAnswer(format!("{}: {e}", exe.display())))?;
    let until = Instant::now() + Duration::from_secs(15);
    let mut refused = None;
    while Instant::now() < until {
        std::thread::sleep(Duration::from_millis(150));
        if let Some(r) = read_rpc(&dir) {
            let answer = r.call("aria2.getVersion", vec![]);
            if is_there(&answer) {
                return Ok(r);
            }
            refused = answer.err();
        }
    }
    Err(Unavailable::NoAnswer(not_reached(refused.as_deref())))
}

/// What is said after the wait. The add-on writes `rpc.json` once it listens, so with a `refused` answer it did start and something on
/// this PC stands between (a program that changes connections did, Discord 2026-12-28): "did not start" alone sent people looking for
/// the wrong thing. Pure.
fn not_reached(refused: Option<&str>) -> String {
    match refused {
        Some(e) => format!("hyperdownload started, but rustyfiles cannot reach it on 127.0.0.1 ({e}). A VPN, a proxy or a DPI bypass program may be in the way."),
        None => "hyperdownload did not start".into(),
    }
}

/// Whether hyperdownload has something to go on with: an unfinished file of its list (`jobs.json`) with its state beside it, or,
/// with `check_torrents`, a torrent that was not paused.
pub(crate) fn jobs_have_unfinished(data: &Path, check_torrents: bool) -> bool {
    if let Ok(bytes) = std::fs::read(data.join("jobs.json"))
        && let Ok(Value::Array(items)) = serde_json::from_slice::<Value>(&bytes)
        && items.iter().any(|item| {
            matches!(item.get("status").and_then(Value::as_str), Some("active" | "paused" | "error"))
                && item.get("target").and_then(Value::as_str).is_some_and(|t| has_resume_state(Path::new(t)))
        })
    {
        return true;
    }
    if check_torrents {
        let torrent_dir = data.join("torrent");
        let paused_hashes: std::collections::HashSet<String> = std::fs::read(torrent_dir.join("paused.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<Vec<String>>(&b).ok())
            .map(|v| v.into_iter().map(|s| s.to_ascii_lowercase()).collect())
            .unwrap_or_default();
        if let Ok(bytes) = std::fs::read(torrent_dir.join("session").join("session.json"))
            && let Ok(v) = serde_json::from_slice::<Value>(&bytes)
            && let Some(torrents) = v.get("torrents").and_then(Value::as_object)
        {
            for entry in torrents.values() {
                let is_paused = entry.get("is_paused").and_then(Value::as_bool).unwrap_or(false);
                let hash = entry.get("info_hash").and_then(Value::as_str).unwrap_or_default().to_ascii_lowercase();
                if !is_paused && !paused_hashes.contains(&hash) {
                    return true;
                }
            }
        }
    }
    false
}

/// Whether HyperDownload has unfinished resumable downloads on disk (blocking file check: call off the UI thread).
pub fn has_unfinished_jobs() -> bool {
    let Some(data) = data_dir() else { return false };
    let torrents = crate::settings::Settings::load_readonly().unwrap_or_default().hd_autostart_unfinished_torrents;
    jobs_have_unfinished(&data, torrents)
}

/// At rustyfiles startup: if HyperDownload is installed and unfinished `.hdpart.json` downloads (or optionally unfinished torrents)
/// exist on disk, starts the daemon in the background (which automatically resumes `"active"` downloads and keeps `"paused"` ones
/// visible with Resume) and attaches Status Center cards for active downloads.
pub fn resume_on_startup(cx: &mut gpui::App) {
    if crate::addons::installed(ID).is_none() {
        return;
    }
    let check_torrents = cx.global::<crate::settings::Settings>().hd_autostart_unfinished_torrents;
    let Some(data) = data_dir() else { return };
    cx.spawn(async move |cx| {
        let gids = cx
            .background_executor()
            .spawn(async move {
                if !jobs_have_unfinished(&data, check_torrents) {
                    return Vec::new();
                }
                let Ok(rpc) = connect() else {
                    return Vec::new();
                };
                let mut out = Vec::new();
                if let Ok(Value::Array(active)) = rpc.call("aria2.tellActive", vec![]) {
                    for v in active {
                        // Do not show already-finished seeding torrents as "Downloading" in the Status Center.
                        if v.get("hdSeeding").and_then(Value::as_bool) == Some(true) {
                            continue;
                        }
                        if let Some(gid) = v.get("gid").and_then(Value::as_str) {
                            out.push(gid.to_string());
                        }
                    }
                }
                out
            })
            .await;
        if !gids.is_empty() {
            let _ = cx.update(|cx| {
                for gid in gids {
                    follow_inner(gid, false, cx);
                }
            });
        }
    })
    .detach();
}

/// Downloads in progress by their unfinished file (`<file>.hdpart`): the share done, for that file's icon in its folder.
static PART_PROGRESS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<PathBuf, f32>>> = std::sync::LazyLock::new(Default::default);

/// How far the download behind this unfinished file (`<file>.hdpart`) is, 0 to 1, while rustyfiles follows it.
pub fn part_progress(part: &Path) -> Option<f32> {
    // (a debug build can be shown one without a download: `RUSTYFILES_TRY_PART=<file>.hdpart|0.4`)
    #[cfg(debug_assertions)]
    if let Some((p, f)) = std::env::var("RUSTYFILES_TRY_PART").ok().as_deref().and_then(|v| v.rsplit_once('|'))
        && Path::new(p) == part
    {
        return f.parse().ok();
    }
    PART_PROGRESS.lock().ok()?.get(part).copied()
}

/// The unfinished file a following loop has marked, taken off when the loop ends, however it ends.
struct PartMark(Option<PathBuf>);

impl PartMark {
    fn set(&mut self, file: &Path, done: u64, total: u64) {
        let mut part = file.as_os_str().to_os_string();
        part.push(".hdpart");
        let part = PathBuf::from(part);
        if let Ok(mut m) = PART_PROGRESS.lock() {
            if let Some(prev) = self.0.as_ref()
                && prev != &part
            {
                m.remove(prev);
            }
            m.insert(part.clone(), (done as f64 / total.max(1) as f64).clamp(0., 1.) as f32);
        }
        self.0 = Some(part);
    }
}

impl Drop for PartMark {
    fn drop(&mut self) {
        if let (Some(p), Ok(mut m)) = (self.0.take(), PART_PROGRESS.lock()) {
            m.remove(&p);
        }
    }
}

/// What a download's status says, read from aria2's `tellStatus`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Seen {
    pub status: String,
    pub total: u64,
    pub done: u64,
    pub speed: u64,
    pub error: String,
    /// The file (an HTTP download's), once known.
    pub path: Option<PathBuf>,
}

pub fn seen(v: &Value) -> Seen {
    let num = |k: &str| v.get(k).and_then(Value::as_str).and_then(|s| s.parse().ok()).unwrap_or(0);
    let path = v.get("files").and_then(Value::as_array).and_then(|f| f.first()).and_then(|f| f.get("path")).and_then(Value::as_str).filter(|p| !p.is_empty()).map(PathBuf::from);
    Seen {
        status: v.get("status").and_then(Value::as_str).unwrap_or_default().to_string(),
        total: num("totalLength"),
        done: num("completedLength"),
        speed: num("downloadSpeed"),
        error: v.get("errorMessage").and_then(Value::as_str).unwrap_or_default().to_string(),
        path,
    }
}

fn percent_decode_utf8(s: &str) -> String {
    let hex = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    };
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2]))
        {
            out.push((h << 4) | l);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

/// Normalizes a path for case-insensitive root equality checks on Windows.
pub(crate) fn norm_root_key(p: &Path) -> String {
    p.to_string_lossy().replace('/', "\\").trim_end_matches('\\').to_ascii_lowercase()
}

/// Collects root download directories (system Downloads, configured default, and category folders)
/// that must never be recorded as a torrent's own folder path in Finished history.
pub(crate) fn excluded_torrent_roots(extra_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(d) = dirs::download_dir() {
        roots.push(d);
    }
    if let Some(d) = extra_dir {
        roots.push(d.to_path_buf());
    } else if let Some(d) = download_folder(&crate::settings::Settings::load_readonly().unwrap_or_default()) {
        roots.push(d);
    }
    for cat in crate::hd_categories::load().categories {
        if let Some(f) = cat.folder {
            roots.push(f);
        }
    }
    roots
}

/// CON, NUL, COM1 and the like: no file can have such a name.
fn is_windows_reserved_device_name(name: &str) -> bool {
    let first = name.split('.').next().unwrap_or(name).trim_end().to_ascii_uppercase();
    matches!(first.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || (first.len() == 4
            && (first.starts_with("COM") || first.starts_with("LPT"))
            && first.as_bytes()[3].is_ascii_digit())
}

/// Replaces Windows-disallowed filename characters (`<>:"/\|?*`) and control chars with `_` for torrent display titles
/// so torrents whose info name contains `:` or `?` still resolve to their on-disk folder cleanly.
pub(crate) fn sanitize_filename_component(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim().trim_end_matches(['.', ' ']).to_string();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        None
    } else if is_windows_reserved_device_name(&trimmed) {
        Some(format!("_{trimmed}"))
    } else {
        Some(trimmed)
    }
}

/// Whether nothing else than `names` (lower case) lies in `folder`; what Windows itself writes there does not count.
fn holds_only(folder: &Path, names: &[String]) -> bool {
    std::fs::read_dir(folder).is_ok_and(|mut entries| {
        entries.all(|e| {
            e.is_ok_and(|e| {
                let name = e.file_name().to_string_lossy().to_lowercase();
                names.contains(&name) || matches!(name.as_str(), "desktop.ini" | "thumbs.db")
            })
        })
    })
}

/// Resolves the actual on-disk path and display name for a completed/seeding torrent from its status JSON.
/// Handles partial single-file downloads from a multi-file torrent, wrapped root folders, dedicated subfolders,
/// and flat multi-file torrents saved directly inside Downloads (never returning Downloads itself).
pub(crate) fn resolve_torrent_place(
    v: &Value,
    fallback_path: Option<&PathBuf>,
    excluded_roots: &[PathBuf],
) -> Option<(PathBuf, String)> {
    let tdir = v.get("dir").and_then(Value::as_str).filter(|s| !s.is_empty()).map(PathBuf::from)?;
    let tname = v.pointer("/bittorrent/info/name").and_then(Value::as_str).and_then(sanitize_filename_component);

    let mut selected: Vec<(Vec<String>, PathBuf)> = Vec::new();
    // what the torrent has at the top of its folder, files that were not chosen included
    let mut tops: Vec<String> = Vec::new();
    if let Some(arr) = v.get("files").and_then(Value::as_array) {
        for f in arr {
            if let Some(top) = f.get("path").and_then(Value::as_str).and_then(|p| p.split(['/', '\\']).find(|s| !s.is_empty())) {
                tops.push(top.to_lowercase());
            }
            let is_sel = f.get("selected").and_then(Value::as_str).is_none_or(|s| s != "false");
            if !is_sel {
                continue;
            }
            let Some(raw) = f.get("path").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                continue;
            };
            let mut segs: Vec<String> = Vec::new();
            let mut ok = true;
            for part in raw.split(['/', '\\']).filter(|s| !s.is_empty()) {
                match safe_filename_component(part) {
                    Some(clean) => segs.push(clean),
                    None => {
                        ok = false;
                        break;
                    }
                }
            }
            if !ok || segs.is_empty() {
                continue;
            }
            let mut full = tdir.clone();
            for s in &segs {
                full.push(s);
            }
            selected.push((segs, full));
        }
    }

    if selected.len() == 1 {
        let (segs, full) = selected.pop()?;
        let name = segs.last().cloned().or(tname).unwrap_or_default();
        return Some((full, name));
    }

    let is_excluded_path = |p: &Path| {
        let k = norm_root_key(p);
        if excluded_roots.iter().any(|r| norm_root_key(r) == k) {
            return true;
        }
        std::fs::canonicalize(p).ok().is_some_and(|c| {
            let cs = c.to_string_lossy();
            let ck = cs.strip_prefix(r"\\?\").unwrap_or(&cs).replace('/', "\\").trim_end_matches('\\').to_ascii_lowercase();
            excluded_roots.iter().any(|r| norm_root_key(r) == ck)
        })
    };

    if selected.len() > 1 {
        if let Some(ref n) = tname {
            let all_under_n = selected.iter().all(|(segs, _)| segs.len() >= 2 && segs[0].eq_ignore_ascii_case(n));
            if all_under_n {
                let wrapped = tdir.join(n);
                if wrapped.exists() && !is_excluded_path(&wrapped) {
                    return Some((wrapped, n.clone()));
                }
            }
        }
        let first_seg = selected[0].0[0].clone();
        let all_wrapped = selected.iter().all(|(segs, _)| segs.len() >= 2 && segs[0].eq_ignore_ascii_case(&first_seg));
        if all_wrapped {
            let wrapped = tdir.join(&first_seg);
            if wrapped.exists() && !is_excluded_path(&wrapped) {
                return Some((wrapped, tname.unwrap_or(first_seg)));
            }
        }
        let is_excluded_root = is_excluded_path(&tdir);
        let tdir_fname = tdir.file_name().map(|n| n.to_string_lossy().into_owned());
        // (saved without a folder of its own, it lies among the user's other files: that folder is not the torrent's to move)
        let own = || {
            tdir_fname.as_deref().zip(tname.as_deref()).is_some_and(|(f, n)| f.eq_ignore_ascii_case(n)) || holds_only(&tdir, &tops)
        };
        if !is_excluded_root && tdir.parent().is_some() && tdir_fname.is_some() && tdir.exists() && own() {
            return Some((tdir, tname.or(tdir_fname).unwrap_or_default()));
        }
        if let Some((segs, full)) = selected.into_iter().find(|(_, p)| p.exists()) {
            let name = tname.or_else(|| segs.last().cloned()).unwrap_or_default();
            return Some((full, name));
        }
    }

    if let Some(ref n) = tname {
        let joined = tdir.join(n);
        if joined.exists() {
            return Some((joined, n.clone()));
        }
    }
    if let Some(fb) = fallback_path.filter(|p| p.exists()) {
        let name = tname.or_else(|| fb.file_name().map(|n| n.to_string_lossy().into_owned())).unwrap_or_default();
        return Some((fb.clone(), name));
    }
    if let Some(ref n) = tname {
        let tdir_matches = tdir.file_name().is_some_and(|f| f.to_string_lossy().eq_ignore_ascii_case(n));
        if tdir_matches && tdir.exists() {
            return Some((tdir, n.clone()));
        }
        return Some((tdir.join(n), n.clone()));
    }
    fallback_path.map(|fb| {
        let name = fb.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        (fb.clone(), name)
    })
}

/// Extracts a single safe Windows filename component (rejecting `/`, `\`, `:`, `..`, `.`, trailing dots/spaces,
/// reserved device names, and control characters).
pub(crate) fn safe_filename_component(raw: &str) -> Option<String> {
    use std::path::Component;
    let s = raw.trim();
    if s.is_empty()
        || s == "."
        || s == ".."
        || s != s.trim_end_matches(['.', ' '])
        || is_windows_reserved_device_name(s)
        || s.chars().any(|c| c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
    {
        return None;
    }
    let mut comps = Path::new(s).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => Some(s.to_string()),
        _ => None,
    }
}

/// The name a link's download is shown under before the server has said (the URL's last part, percent-decoded, or the magnet's name).
pub fn label_of(url: &str) -> String {
    if url.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("magnet:")) {
        if let Some(dn) = url.split(['?', '&']).find_map(|kv| kv.strip_prefix("dn=")) {
            let decoded = percent_decode_utf8(&dn.replace('+', " "));
            if let Some(clean) = safe_filename_component(&decoded) {
                return clean;
            }
        }
        return "magnet".into();
    }
    let no_query = url.split(['?', '#']).next().unwrap_or(url);
    no_query
        .rsplit('/')
        .find(|s| !s.is_empty())
        .map(percent_decode_utf8)
        .and_then(|d| safe_filename_component(&d))
        .unwrap_or_else(|| "download".to_string())
}

/// Whether a text is a link HyperDownload takes (http, https, magnet).
pub fn is_link(text: &str) -> bool {
    let t = text.trim().to_ascii_lowercase();
    (t.starts_with("http://") || t.starts_with("https://") || t.starts_with("magnet:?")) && !t.contains(char::is_whitespace)
}

/// Downloads `url` into `dir` as a card of the Status Center. When the add-on is missing, says so and offers its page.
/// A torrent's file list, sent from the download's thread to the window to be chosen from: its name, destination folder,
/// the files (path, bytes), the ones suggested, and where the answer goes (`None`: cancelled).
type Ask = (String, PathBuf, Vec<(String, u64)>, Vec<usize>, Option<String>, std::sync::mpsc::Sender<Option<(Vec<usize>, Option<String>, PathBuf)>>);

/// Shows the torrent's files as a folder tree with check boxes over a main window (the one in front when it is one); "İndir" sends
/// the ticked ones, chosen category, and chosen folder (`torrent_choice`). For single-file magnets,
/// shows the compact `ask_save_folder_with_category` dialog instead.
/// Before prompting, checks the Recycle Bin for the torrent's top-level name in `dir` (magnet & torrent sweet spot).
fn ask_files(
    name: String,
    dir: PathBuf,
    files: Vec<(String, u64)>,
    suggested: Vec<usize>,
    initial_category: Option<String>,
    reply: std::sync::mpsc::Sender<Option<(Vec<usize>, Option<String>, PathBuf)>>,
    cx: &mut gpui::App,
) {
    let show_choice = move |name: String, dir: PathBuf, files: Vec<(String, u64)>, suggested: Vec<usize>, initial_category: Option<String>, reply: std::sync::mpsc::Sender<Option<(Vec<usize>, Option<String>, PathBuf)>>, cx: &mut gpui::App| {
        if files.len() == 1 {
            let r_save = std::rc::Rc::new(std::cell::Cell::new(Some(reply)));
            let r_cancel = r_save.clone();
            ask_save_folder_with_category(
                name,
                dir,
                initial_category,
                move |chosen_dir, cat, _| {
                    if let Some(tx) = r_save.take() {
                        let _ = tx.send(Some((vec![0], cat, chosen_dir)));
                    }
                },
                move |_| {
                    if let Some(tx) = r_cancel.take() {
                        let _ = tx.send(None);
                    }
                },
                cx,
            );
            return;
        }
        crate::torrent_choice::open_window(name, files, suggested, initial_category, None, dir, reply, cx);
    };
    show_choice(name, dir, files, suggested, initial_category, reply, cx);
}

/// What is downloaded: a link (http, https, magnet) or a `.torrent` file.
#[derive(Clone, Debug)]
pub enum Source {
    Link(String),
    TorrentFile(PathBuf),
    /// A download HyperDownload already has (one the browser extension handed it), by its GID.
    Follow(String),
}

/// Where a finished download came from, kept for the Downloads page's tooltip. A download the browser extension handed over is
/// followed by its GID, so its address is the one the add-on's status names; the GID itself was kept before, and the tooltip
/// showed `0000000000000006` (hyperdownload issue 8). Pure.
fn history_source(source: &Source, url: &str, status: &Value) -> String {
    let raw = match source {
        Source::Follow(_) => status.pointer("/files/0/uris/0/uri").and_then(Value::as_str).unwrap_or_default().to_string(),
        _ => url.to_string(),
    };
    if status.get("hdKind").and_then(Value::as_str) == Some("torrent")
        && (raw.is_empty() || (!is_link(&raw) && !Path::new(&raw).is_file()))
        && let Some(hash) = status.get("infoHash").and_then(Value::as_str).filter(|h| !h.is_empty())
    {
        return format!("magnet:?xt=urn:btih:{hash}");
    }
    raw
}

/// Standard base64 (with padding), as aria2's `addTorrent` takes the torrent file.
pub fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16) | (u32::from(*c.get(1).unwrap_or(&0)) << 8) | u32::from(*c.get(2).unwrap_or(&0));
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

/// A link pasted into a folder (Ctrl+V with a link and no files on the clipboard): asks whether to download it there.
pub fn offer_pasted_link(url: String, dir: PathBuf, cx: &mut gpui::App) {
    if cx.global::<crate::settings::Settings>().hd_ask_folder {
        let u = url.clone();
        ask_save_folder(
            url,
            dir,
            move |chosen, cat, cx| download_checked_with_category(u.clone(), None, cat, chosen, cx),
            |_| {},
            cx,
        );
        return;
    }
    use crate::prompt::{Button, Kind};
    let Some(win) = cx.active_window() else { return };
    let _ = win.update(cx, move |_, window, cx| {
        crate::prompt::show(
            crate::t!("Bağlantı bu klasöre indirilsin mi?"),
            Some(url.clone()),
            None,
            vec![
                Button::new(crate::t!("İndir"), Kind::Primary, move |_, _, cx| {
                    download(url.clone(), dir.clone(), cx);
                    Ok(())
                }),
                Button::cancel(),
            ],
            window,
            cx,
        );
    });
}

/// Downloads `url` into `dir` as a card of the Status Center. When the add-on is missing, says so and offers its page.
pub fn download(url: String, dir: PathBuf, cx: &mut gpui::App) {
    download_checked(url, None, dir, cx)
}

/// Whether hyperdownload can go on with `target`: its state file is beside it.
pub(crate) fn has_resume_state(target: &Path) -> bool {
    let mut state = target.as_os_str().to_os_string();
    state.push(".hdpart.json");
    Path::new(&state).exists()
}

/// Lists Recycle Bin items by reading `$I`/`$R` records directly so filenames always preserve their real extensions
/// (even when Explorer hides known extensions) and lookup works without `explorer.exe` running. Falls back to the shell list.
#[cfg(windows)]
fn list_recycle_bin_items() -> Vec<rf_win::recycle::RecycleItem> {
    let mut items = Vec::new();
    if rf_win::recycle::load_records(256, &|| false, &mut |batch| items.extend(batch)).is_ok() {
        return items;
    }
    rf_win::recycle::list().unwrap_or_default()
}

/// Whether both are on the same lettered drive, with no `..` on the way. Pure.
fn same_drive(a: &Path, b: &Path) -> bool {
    use std::path::Component;
    let drive = |p: &Path| {
        let bytes = p.as_os_str().as_encoded_bytes();
        let plain = !p.components().any(|c| matches!(c, Component::ParentDir));
        (plain && bytes.len() > 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':').then(|| bytes[0].to_ascii_uppercase())
    };
    drive(a).is_some() && drive(a) == drive(b)
}

/// Restores a Recycle Bin item directly via `$R` rename + `$I` removal first (works even when RustyFiles is the shell
/// and `explorer.exe` is not running), falling back to the shell's undelete verb for cross-volume or occupied targets.
#[cfg(windows)]
fn restore_recycle_item(item: &rf_win::recycle::RecycleItem) -> Result<(), String> {
    // (an unfinished file cannot go on without its resume data, which went to the bin with it)
    if let Some(target) = target_of_part(item)
        && !has_resume_state(&target)
        && let Some(state) = resume_data_in_bin(&list_recycle_bin_items(), item)
    {
        restore_one(&state)?;
    }
    restore_one(item)
}

/// The file an unfinished one in the bin was to become; `None` for any other item. Pure.
#[cfg(windows)]
fn target_of_part(item: &rf_win::recycle::RecycleItem) -> Option<PathBuf> {
    let name = item.name.get(..item.name.len().checked_sub(7)?).filter(|n| !n.is_empty() && item.name[n.len()..].eq_ignore_ascii_case(".hdpart"))?;
    Some(Path::new(&item.original_location).join(name))
}

/// The resume data that belongs to the unfinished file `part`: of the same place, and deleted nearest to it. Pure.
#[cfg(windows)]
fn resume_data_in_bin(items: &[rf_win::recycle::RecycleItem], part: &rf_win::recycle::RecycleItem) -> Option<rf_win::recycle::RecycleItem> {
    let name = format!("{}.json", part.name);
    let dir = norm_root_key(Path::new(&part.original_location));
    items
        .iter()
        .filter(|it| it.name.eq_ignore_ascii_case(&name) && norm_root_key(Path::new(&it.original_location)) == dir)
        .min_by_key(|it| it.deleted_ms.abs_diff(part.deleted_ms))
        .cloned()
}

/// The waiting download `gid` goes on with the unfinished file that is back in its place, and starts.
#[cfg(windows)]
fn go_on_with_restored(gid: &str, item: &rf_win::recycle::RecycleItem) {
    let Some(r) = running() else { return };
    if let Some(target) = target_of_part(item)
        && let Err(e) = r.call("hd.goOnWith", vec![json!(gid), json!(target.display().to_string())])
    {
        log::warn!("{}: it starts again: {e}", target.display());
    }
    let _ = r.call("aria2.unpause", vec![json!(gid)]);
}

#[cfg(windows)]
fn restore_one(item: &rf_win::recycle::RecycleItem) -> Result<(), String> {
    let orig = Path::new(&item.original_location).join(&item.name);
    let bin = PathBuf::from(&item.parsing_path);
    // (a bin holds the items of its own drive: a record that names another place is not followed)
    if !same_drive(&orig, &bin) {
        return Err(crate::t!("Öğe başka bir sürücüden").to_string());
    }
    let res = rf_win::recycle::restore_moved(&[(orig, bin)], &|| false);
    if !res.done.is_empty() {
        return Ok(());
    }
    if res.gone > 0 {
        return Err("The item is no longer in the Recycle Bin.".to_string());
    }
    rf_win::recycle::restore(&[item.clone()]).map_err(|e| e.to_string())
}

/// Finds a Recycle Bin item matching `filename` (or, with `allow_part`, `<filename>.hdpart` whose resume data is beside the file,
/// `has_state`, or in the bin too) whose
/// original folder matches `target_dir`, preferring the most recently deleted match. Pure.
#[cfg(windows)]
fn find_in_recycle_bin(items: &[rf_win::recycle::RecycleItem], filename: &str, target_dir: &Path, allow_part: bool, has_state: bool) -> Option<usize> {
    let want = filename.trim();
    if want.is_empty() {
        return None;
    }
    let want_dir = target_dir.to_string_lossy().replace('/', "\\");
    let want_dir = want_dir.trim_end_matches('\\');
    let want_drive = want_dir.as_bytes().get(0).copied().filter(|_| want_dir.as_bytes().get(1) == Some(&b':')).map(|b| b.to_ascii_uppercase());
    let dir_matches = |it: &rf_win::recycle::RecycleItem| {
        if let (Some(wd), false) = (want_drive, it.parsing_path.is_empty()) {
            let pb = it.parsing_path.as_bytes();
            let it_drive = pb.get(0).copied().filter(|_| pb.get(1) == Some(&b':')).map(|b| b.to_ascii_uppercase());
            if it_drive != Some(wd) {
                return false;
            }
        }
        if want_dir.is_empty() {
            return true;
        }
        let orig = it.original_location.replace('/', "\\");
        let orig = orig.trim_end_matches('\\');
        orig.eq_ignore_ascii_case(want_dir)
    };
    if allow_part {
        let part = format!("{want}.hdpart");
        if let Some((i, _)) = items
            .iter()
            .enumerate()
            .filter(|(_, it)| dir_matches(it) && it.name.eq_ignore_ascii_case(&part) && (has_state || resume_data_in_bin(items, it).is_some()))
            .max_by_key(|(_, it)| it.deleted_ms)
        {
            return Some(i);
        }
    }
    items
        .iter()
        .enumerate()
        .filter(|(_, it)| dir_matches(it) && it.name.eq_ignore_ascii_case(want))
        .max_by_key(|(_, it)| it.deleted_ms)
        .map(|(i, _)| i)
}

#[cfg(windows)]
fn find_in_recycle_bin_dirs(
    items: &[rf_win::recycle::RecycleItem],
    filename: &str,
    dirs: &[PathBuf],
    allow_part: bool,
) -> Option<rf_win::recycle::RecycleItem> {
    let mut seen = std::collections::HashSet::new();
    for dir in dirs {
        let key = norm_root_key(dir);
        if key.is_empty() || !seen.insert(key) {
            continue;
        }
        let has_state = allow_part && has_resume_state(&dir.join(filename));
        if let Some(idx) = find_in_recycle_bin(items, filename, dir, allow_part, has_state) {
            return items.get(idx).cloned();
        }
    }
    None
}

fn bencode_read_bytes<'a>(b: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    let colon = b.get(*pos..)?.iter().position(|&c| c == b':')?;
    let len_s = std::str::from_utf8(b.get(*pos..*pos + colon)?).ok()?;
    let len: usize = len_s.parse().ok()?;
    let start = *pos + colon + 1;
    let end = start.checked_add(len)?;
    let slice = b.get(start..end)?;
    *pos = end;
    Some(slice)
}

fn bencode_skip(b: &[u8], pos: &mut usize, depth: usize) -> Option<()> {
    if depth > 16 {
        return None;
    }
    match *b.get(*pos)? {
        b'i' => {
            *pos += 1;
            let end = b.get(*pos..)?.iter().position(|&c| c == b'e')?;
            *pos += end + 1;
            Some(())
        }
        b'l' => {
            *pos += 1;
            while *b.get(*pos)? != b'e' {
                bencode_skip(b, pos, depth + 1)?;
            }
            *pos += 1;
            Some(())
        }
        b'd' => {
            *pos += 1;
            while *b.get(*pos)? != b'e' {
                let _ = bencode_read_bytes(b, pos)?;
                bencode_skip(b, pos, depth + 1)?;
            }
            *pos += 1;
            Some(())
        }
        b'0'..=b'9' => {
            let _ = bencode_read_bytes(b, pos)?;
            Some(())
        }
        _ => None,
    }
}

fn bencode_read_int(b: &[u8], pos: &mut usize) -> Option<i64> {
    if *b.get(*pos)? != b'i' {
        return None;
    }
    *pos += 1;
    let end = b.get(*pos..)?.iter().position(|&c| c == b'e')?;
    let s = std::str::from_utf8(b.get(*pos..*pos + end)?).ok()?;
    let val: i64 = s.parse().ok()?;
    *pos += end + 1;
    Some(val)
}

fn bencode_read_path_list(b: &[u8], pos: &mut usize) -> Option<String> {
    const MAX_PATH_DEPTH: usize = 64;
    if *b.get(*pos)? != b'l' {
        return None;
    }
    *pos += 1;
    let mut segs = Vec::new();
    let mut valid = true;
    while *b.get(*pos)? != b'e' {
        // Always consume the full list through `'e'` even if a legacy `path` segment is non-UTF-8
        // so sibling `path.utf-8` entries can still be parsed cleanly.
        let raw = bencode_read_bytes(b, pos)?;
        match std::str::from_utf8(raw) {
            Ok(seg) => {
                if !seg.is_empty() {
                    if segs.len() >= MAX_PATH_DEPTH {
                        valid = false;
                    } else if let Some(clean) = safe_filename_component(seg) {
                        segs.push(clean);
                    } else {
                        valid = false;
                    }
                }
            }
            Err(_) => valid = false,
        }
    }
    *pos += 1;
    (valid && !segs.is_empty()).then(|| segs.join("/"))
}

/// Bounds-checked local bencode parser extracting `(torrent_name, vec![(path, bytes)])` from a `.torrent` file
/// so multi-file torrent choosers open instantly without waiting for `hyperdownload.exe` / `librqbit`.
pub(crate) fn torrent_file_list(data: &[u8]) -> Option<(String, Vec<(String, u64)>)> {
    let mut pos = 0;
    if *data.get(pos)? != b'd' {
        return None;
    }
    pos += 1;
    while *data.get(pos)? != b'e' {
        let key = bencode_read_bytes(data, &mut pos)?;
        if key == b"info" {
            if *data.get(pos)? != b'd' {
                return None;
            }
            pos += 1;
            let mut plain_name = None;
            let mut utf8_name = None;
            let mut single_len = None;
            let mut files = Vec::new();
            let mut has_files = false;
            while *data.get(pos)? != b'e' {
                let ik = bencode_read_bytes(data, &mut pos)?;
                match ik {
                    b"name.utf-8" => {
                        utf8_name = std::str::from_utf8(bencode_read_bytes(data, &mut pos)?).ok().map(str::to_string);
                    }
                    b"name" => {
                        plain_name = std::str::from_utf8(bencode_read_bytes(data, &mut pos)?).ok().map(str::to_string);
                    }
                    b"length" => {
                        single_len = bencode_read_int(data, &mut pos).and_then(|v| u64::try_from(v).ok());
                    }
                    b"files" => {
                        if *data.get(pos)? != b'l' {
                            return None;
                        }
                        has_files = true;
                        pos += 1;
                        while *data.get(pos)? != b'e' {
                            if *data.get(pos)? != b'd' {
                                return None;
                            }
                            pos += 1;
                            let mut len = 0u64;
                            let mut plain_path = None;
                            let mut utf8_path = None;
                            while *data.get(pos)? != b'e' {
                                let fk = bencode_read_bytes(data, &mut pos)?;
                                match fk {
                                    b"length" => {
                                        len = bencode_read_int(data, &mut pos).and_then(|v| u64::try_from(v).ok())?;
                                    }
                                    b"path.utf-8" => {
                                        utf8_path = bencode_read_path_list(data, &mut pos);
                                    }
                                    b"path" => {
                                        plain_path = bencode_read_path_list(data, &mut pos);
                                    }
                                    _ => {
                                        bencode_skip(data, &mut pos, 2)?;
                                    }
                                }
                            }
                            pos += 1;
                            let p = utf8_path.or(plain_path)?;
                            if files.len() >= 100_000 {
                                return None;
                            }
                            files.push((p, len));
                        }
                        pos += 1;
                    }
                    _ => {
                        bencode_skip(data, &mut pos, 1)?;
                    }
                }
            }
            let name = utf8_name.or(plain_name).and_then(|n| safe_filename_component(&n))?;
            if has_files && !files.is_empty() {
                return Some((name, files));
            }
            if let Some(len) = single_len {
                return Some((name.clone(), vec![(name, len)]));
            }
            return None;
        }
        bencode_skip(data, &mut pos, 1)?;
    }
    None
}

/// Minimal, bounds-checked bencode reader that extracts `info.name` (or `info.name.utf-8`) from a `.torrent` file.
pub(crate) fn torrent_info_name(data: &[u8]) -> Option<String> {
    let read_bytes = bencode_read_bytes;
    let skip = bencode_skip;
    let mut pos = 0;
    if *data.get(pos)? != b'd' {
        return None;
    }
    pos += 1;
    while *data.get(pos)? != b'e' {
        let key = read_bytes(data, &mut pos)?;
        if key == b"info" {
            if *data.get(pos)? != b'd' {
                return None;
            }
            pos += 1;
            let mut plain = None;
            let mut utf8 = None;
            while *data.get(pos)? != b'e' {
                let ik = read_bytes(data, &mut pos)?;
                if ik == b"name.utf-8" {
                    utf8 = std::str::from_utf8(read_bytes(data, &mut pos)?).ok().map(str::to_string);
                } else if ik == b"name" {
                    plain = std::str::from_utf8(read_bytes(data, &mut pos)?).ok().map(str::to_string);
                } else {
                    skip(data, &mut pos, 1)?;
                }
            }
            return utf8.or(plain).and_then(|n| safe_filename_component(&n));
        }
        skip(data, &mut pos, 1)?;
    }
    None
}

/// Returns `Some(target_path)` when `dir.join(filename)` already exists as a regular file on disk (ignoring `.hdpart` resumes
/// and rejecting any traversal/absolute/drive-prefixed filename).
pub(crate) fn existing_file_conflict(dir: &Path, filename: &str) -> Option<PathBuf> {
    let name = safe_filename_component(filename)?;
    if name.contains("://") || name == "magnet" || name.to_ascii_lowercase().ends_with(".hdpart") {
        return None;
    }
    let candidate = dir.join(&name);
    if candidate.parent() != Some(dir) {
        return None;
    }
    candidate.is_file().then_some(candidate)
}

/// Detects an already-in-progress HyperDownload `.hdpart` file for `filename` in `dir`.
pub(crate) fn existing_active_download_conflict(dir: &Path, filename: &str) -> Option<PathBuf> {
    let name = safe_filename_component(filename)?;
    if name.contains("://") || name == "magnet" || name.to_ascii_lowercase().ends_with(".hdpart") {
        return None;
    }
    let part = dir.join(format!("{name}.hdpart"));
    if part.parent() != Some(dir) {
        return None;
    }
    part.is_file().then_some(part)
}

struct StandaloneChoiceBtn {
    label: &'static str,
    primary: bool,
    danger: bool,
    run: std::rc::Rc<dyn Fn(bool, &mut gpui::App)>,
}

struct StandaloneChoiceWindow {
    title: &'static str,
    message: String,
    remember_label: Option<&'static str>,
    remember: bool,
    buttons: Vec<StandaloneChoiceBtn>,
    on_cancel: std::rc::Rc<dyn Fn(&mut gpui::App)>,
    answered: std::rc::Rc<std::cell::Cell<bool>>,
    prev_fg: isize,
    guard: Option<StandaloneWindowGuard>,
    glass: crate::glass_watch::WindowGlass,
    focus: gpui::FocusHandle,
}

impl StandaloneChoiceWindow {
    fn press(&mut self, ix: usize, window: &mut gpui::Window, cx: &mut gpui::Context<Self>) {
        if let Some(btn) = self.buttons.get(ix)
            && !self.answered.replace(true)
        {
            let run = btn.run.clone();
            let remember = self.remember;
            run(remember, cx);
        }
        let prev_fg = self.prev_fg;
        let _ = self.guard.take();
        window.remove_window();
        if prev_fg != 0 && !standalone_window_open() {
            restore_foreground_hwnd(prev_fg);
        }
    }

    fn cancel(&mut self, window: &mut gpui::Window, cx: &mut gpui::Context<Self>) {
        if !self.answered.replace(true) {
            (self.on_cancel)(cx);
        }
        let prev_fg = self.prev_fg;
        let _ = self.guard.take();
        window.remove_window();
        if prev_fg != 0 && !standalone_window_open() {
            restore_foreground_hwnd(prev_fg);
        }
        cx.defer(|cx| crate::last_window::settle(cx, false));
    }
}

impl gpui::Render for StandaloneChoiceWindow {
    fn render(&mut self, window: &mut gpui::Window, cx: &mut gpui::Context<Self>) -> impl gpui::IntoElement {
        use rf_ui::IconName as L;
        use rf_ui::{Icon, h_flex, v_flex};
        use rf_ui::FluentBuilder as _;
        use gpui::*;

        let p = crate::theme::Palette::for_window(window);
        self.glass.sync(
            crate::theme::window_glass(),
            p.dark,
            crate::theme::cleartype_material(WindowBackgroundAppearance::MicaBackdrop),
            window,
            cx,
            |w: &mut StandaloneChoiceWindow| &mut w.glass,
        );
        let normal_hover = p.dialog_button_hover();
        let normal_pressed = p.dialog_button_pressed();
        let mut row = h_flex().gap_2().justify_end();
        for (ix, b) in self.buttons.iter().enumerate() {
            let (bg, fg) = if b.primary {
                (p.accent, p.accent_text)
            } else if b.danger {
                (p.danger, p.accent_text)
            } else {
                (p.hover, p.text)
            };
            row = row.child(
                div()
                    .id(("hd-sc-btn", ix))
                    .min_w(px(96.))
                    .h(px(32.))
                    .px_4()
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(crate::theme::RADIUS_SM)
                    .text_sm()
                    .cursor_pointer()
                    .bg(bg)
                    .text_color(fg)
                    .when(!b.primary && !b.danger, |d| d.border_1().border_color(p.border).hover(move |s| s.bg(normal_hover)).active(move |s| s.bg(normal_pressed)))
                    .when(b.primary, |d| d.hover(|s| p.dialog_primary_hover(s)).active(|s| s.bg(p.dialog_colored_button(p.accent, true))))
                    .when(b.danger, |d| d.hover(|s| s.bg(p.dialog_colored_button(bg, false))).active(|s| s.bg(p.dialog_colored_button(bg, true))))
                    .child(b.label)
                    .on_click(cx.listener(move |this, _, window, cx| this.press(ix, window, cx))),
            );
        }
        let rem = self.remember;
        v_flex()
            .size_full()
            .bg(p.content_bg)
            .text_color(p.text)
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| match ev.keystroke.key.as_str() {
                "escape" => {
                    cx.stop_propagation();
                    this.cancel(window, cx);
                }
                "enter" => {
                    cx.stop_propagation();
                    this.press(0, window, cx);
                }
                _ => {}
            }))
            .child(
                p.title_bar(
                    crate::theme::TITLEBAR_H,
                    h_flex().gap_2().items_center().text_xs().text_color(p.text_secondary).child("hyperdownload").into_any_element(),
                ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .p_5()
                    .gap_4()
                    .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child(self.title))
                    .child(div().flex_1().text_sm().text_color(p.text_secondary).child(self.message.clone()))
                    .when_some(self.remember_label, |d, label| {
                        d.child(
                            h_flex()
                                .id("hd-sc-remember")
                                .h(px(30.))
                                .px_2()
                                .gap_2()
                                .items_center()
                                .rounded(crate::theme::RADIUS_SM)
                                .border_1()
                                .border_color(p.border)
                                .bg(p.card_bg)
                                .cursor_pointer()
                                .hover(|s| s.bg(p.hover))
                                .child(
                                    div()
                                        .size(px(16.))
                                        .flex_shrink_0()
                                        .rounded(px(4.))
                                        .border_1()
                                        .border_color(if rem { p.accent } else { p.border })
                                        .when(rem, |d| d.bg(p.accent).flex().items_center().justify_center().child(Icon::new(L::Check).size(px(12.)).text_color(p.accent_text))),
                                )
                                .child(div().flex_1().min_w_0().truncate().text_sm().child(label))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.remember = !this.remember;
                                    cx.notify();
                                })),
                        )
                    })
                    .child(row),
            )
    }
}

fn open_standalone_choice(
    title: &'static str,
    message: String,
    remember_label: Option<&'static str>,
    buttons: Vec<StandaloneChoiceBtn>,
    on_cancel: std::rc::Rc<dyn Fn(&mut gpui::App)>,
    cx: &mut gpui::App,
) {
    use gpui::*;
    let prev_fg = current_external_foreground_hwnd();
    let answered = std::rc::Rc::new(std::cell::Cell::new(false));
    let ans_close = answered.clone();
    let ans_err = answered.clone();
    let cancel_close = on_cancel.clone();
    let cancel_err = on_cancel.clone();
    let guard = StandaloneWindowGuard::new();
    let height = if remember_label.is_some() { 275. } else { 230. };
    let bounds = WindowBounds::centered(None, size(px(540.), px(height)), cx);
    let options = WindowOptions {
        window_bounds: Some(bounds),
        window_min_size: Some(size(px(460.), px(200.))),
        is_resizable: false,
        focus: true,
        show: true,
        window_background: crate::theme::cleartype_material(WindowBackgroundAppearance::MicaBackdrop),
        ..rf_ui::title_bar::window_options()
    };
    let opened = cx.open_window(options, move |window, cx| {
        window.set_window_title("hyperdownload");
        crate::glass::keep_out_of_capture(crate::look::window::hwnd_of(window));
        window.on_window_should_close(cx, move |_, cx| {
            if !ans_close.replace(true) {
                cancel_close(cx);
            }
            cx.defer(move |cx| {
                if prev_fg != 0 && !standalone_window_open() {
                    restore_foreground_hwnd(prev_fg);
                }
                crate::last_window::settle(cx, false);
            });
            true
        });
        cx.new(|cx| {
            let focus = cx.focus_handle();
            window.focus(&focus, cx);
            StandaloneChoiceWindow {
                title,
                message,
                remember_label,
                remember: false,
                buttons,
                on_cancel,
                answered,
                prev_fg,
                guard: Some(guard),
                glass: Default::default(),
                focus,
            }
        })
    });
    cx.spawn(async move |cx| match opened.await {
        Ok(h) => {
            let _ = cx.update(|cx| {
                let _ = h.update(cx, |_, window, _| activate_popup_window(window));
            });
        }
        Err(e) => {
            log::warn!("standalone choice window: {e:#}");
            let _ = cx.update(|cx| {
                if !ans_err.replace(true) {
                    cancel_err(cx);
                }
            });
        }
    })
    .detach();
}

/// Checks if `dir.join(filename)` already exists on disk and honors `settings.hd_existing_file` (`ask`, `rename`, `replace`, `cancel`).
/// Never deletes the existing file inside the prompt: instead passes `Some(existing_path)` to `on_proceed` when the user
/// chooses "Replace existing", so deletion only happens at commit time if the confirmed destination matches.
fn check_existing_file_then(
    dir: &Path,
    filename: &str,
    on_proceed: impl Fn(Option<PathBuf>, &mut gpui::App) + 'static,
    on_cancel: impl Fn(&mut gpui::App) + 'static,
    cx: &mut gpui::App,
) {
    let (dir, filename) = (dir.to_path_buf(), filename.to_string());
    let starting = Starting::new();
    cx.spawn(async move |cx| {
        let _starting = starting;
        let look = (dir, filename.clone());
        let (existing, going) = cx
            .background_executor()
            .spawn(async move { (existing_file_conflict(&look.0, &look.1), existing_active_download_conflict(&look.0, &look.1).is_some()) })
            .await;
        cx.update(|cx| existing_file_then(existing, going, &filename, on_proceed, on_cancel, cx));
    })
    .detach();
}

/// [`check_existing_file_then`] once the disk has answered: the file that is there, and whether one is being downloaded there.
fn existing_file_then(
    existing: Option<PathBuf>,
    going: bool,
    filename: &str,
    on_proceed: impl Fn(Option<PathBuf>, &mut gpui::App) + 'static,
    on_cancel: impl Fn(&mut gpui::App) + 'static,
    cx: &mut gpui::App,
) {
    if let Some(existing) = existing {
        let pref = cx.global::<crate::settings::Settings>().hd_existing_file.clone();
        match pref.as_str() {
            "rename" => {
                on_proceed(None, cx);
                return;
            }
            "replace" => {
                on_proceed(Some(existing), cx);
                return;
            }
            "cancel" => {
                on_cancel(cx);
                return;
            }
            _ => {}
        }
        let msg = crate::t!("\"{name}\" zaten bu klasörde mevcut.\nNe yapmak istersiniz?").replace("{name}", filename);
        let on_proceed = std::rc::Rc::new(on_proceed);
        let on_cancel = std::rc::Rc::new(on_cancel);
        let (p_ren, p_rep, c_btn) = (on_proceed.clone(), on_proceed, on_cancel.clone());
        open_standalone_choice(
            crate::t!("Dosya zaten var"),
            msg,
            Some(crate::t!("Seçimimi hatırla (bir daha sorma)")),
            vec![
                StandaloneChoiceBtn {
                    label: crate::t!("Yeni adla indir"),
                    primary: true,
                    danger: false,
                    run: std::rc::Rc::new(move |rem, cx| {
                        if rem {
                            crate::settings::update(cx, |s| s.hd_existing_file = "rename".to_string());
                        }
                        p_ren(None, cx);
                    }),
                },
                StandaloneChoiceBtn {
                    label: crate::t!("Üzerine yaz"),
                    primary: false,
                    danger: true,
                    run: std::rc::Rc::new(move |rem, cx| {
                        if rem {
                            crate::settings::update(cx, |s| s.hd_existing_file = "replace".to_string());
                        }
                        p_rep(Some(existing.clone()), cx);
                    }),
                },
                StandaloneChoiceBtn {
                    label: crate::t!("İptal"),
                    primary: false,
                    danger: false,
                    run: std::rc::Rc::new(move |rem, cx| {
                        if rem {
                            crate::settings::update(cx, |s| s.hd_existing_file = "cancel".to_string());
                        }
                        c_btn(cx);
                    }),
                },
            ],
            on_cancel,
            cx,
        );
        return;
    }
    if going {
        let pref = cx.global::<crate::settings::Settings>().hd_existing_file.clone();
        if pref == "rename" {
            on_proceed(None, cx);
            return;
        }
        if pref == "cancel" {
            on_cancel(cx);
            return;
        }
        let msg = crate::t!("\"{name}\" zaten bu klasörde indiriliyor.\nNe yapmak istersiniz?").replace("{name}", filename);
        let on_proceed = std::rc::Rc::new(on_proceed);
        let on_cancel = std::rc::Rc::new(on_cancel);
        let (p_ren, c_btn) = (on_proceed, on_cancel.clone());
        open_standalone_choice(
            crate::t!("Dosya zaten var"),
            msg,
            None,
            vec![
                StandaloneChoiceBtn {
                    label: crate::t!("Yeni adla indir"),
                    primary: true,
                    danger: false,
                    run: std::rc::Rc::new(move |_, cx| p_ren(None, cx)),
                },
                StandaloneChoiceBtn {
                    label: crate::t!("İptal"),
                    primary: false,
                    danger: false,
                    run: std::rc::Rc::new(move |_, cx| c_btn(cx)),
                },
            ],
            on_cancel,
            cx,
        );
        return;
    }
    on_proceed(None, cx);
}

#[cfg(windows)]
fn restore_recycle_item_async(
    item: rf_win::recycle::RecycleItem,
    on_restore: std::rc::Rc<dyn Fn(&mut gpui::App)>,
    on_fresh: std::rc::Rc<dyn Fn(&mut gpui::App)>,
    on_cancel: std::rc::Rc<dyn Fn(&mut gpui::App)>,
    cx: &mut gpui::App,
) {
    cx.spawn(async move |cx| {
        let res = cx
            .background_executor()
            .spawn(async move { restore_recycle_item(&item) })
            .await;
        match res {
            Ok(()) => {
                let _ = cx.update(|cx| on_restore(cx));
            }
            Err(err) => {
                let cb_cancel_err = on_cancel.clone();
                let cb_fresh_err = on_fresh;
                let _ = cx.update(|cx| {
                    open_standalone_choice(
                        crate::t!("Geri yüklenemedi"),
                        err,
                        None,
                        vec![
                            StandaloneChoiceBtn {
                                label: crate::t!("Tekrar indir"),
                                primary: true,
                                danger: false,
                                run: std::rc::Rc::new(move |_, cx| cb_fresh_err(cx)),
                            },
                            StandaloneChoiceBtn {
                                label: crate::t!("İptal"),
                                primary: false,
                                danger: false,
                                run: std::rc::Rc::new(move |_, cx| cb_cancel_err(cx)),
                            },
                        ],
                        on_cancel,
                        cx,
                    );
                });
            }
        }
    })
    .detach();
}

/// Shared Recycle Bin prompt used for direct links, browser downloads, `.torrent` files, and magnet metadata.
/// Honors `settings.hd_recycle_bin_action` (`"ask"`, `"restore"`, `"redownload"`, `"cancel"`) and always opens
/// in its own standalone dialog window (never requires or launches a File Explorer window).
#[cfg(windows)]
fn prompt_recycle_bin_match(
    item: rf_win::recycle::RecycleItem,
    is_part: bool,
    on_restore: impl Fn(&mut gpui::App) + 'static,
    on_fresh: impl Fn(&mut gpui::App) + 'static,
    on_cancel: impl Fn(&mut gpui::App) + 'static,
    cx: &mut gpui::App,
) {
    let pref = cx.global::<crate::settings::Settings>().hd_recycle_bin_action.clone();
    let on_restore: std::rc::Rc<dyn Fn(&mut gpui::App)> = std::rc::Rc::new(on_restore);
    let on_fresh: std::rc::Rc<dyn Fn(&mut gpui::App)> = std::rc::Rc::new(on_fresh);
    let on_cancel: std::rc::Rc<dyn Fn(&mut gpui::App)> = std::rc::Rc::new(on_cancel);
    match pref.as_str() {
        "redownload" => {
            on_fresh(cx);
            return;
        }
        "cancel" => {
            on_cancel(cx);
            return;
        }
        "restore" => {
            restore_recycle_item_async(item, on_restore, on_fresh, on_cancel, cx);
            return;
        }
        _ => {}
    }
    let item_name = item.name.clone();
    let msg = if is_part {
        crate::t!("\"{name}\" Geri Dönüşüm Kutusu'nda bulundu.\nGeri yükleyip kaldığı yerden indirmeye devam edilsin mi?").replace("{name}", &item_name)
    } else {
        crate::t!("\"{name}\" zaten Geri Dönüşüm Kutusu'nda.\nTekrar indirmek yerine Geri Dönüşüm Kutusu'ndan geri yüklensin mi?").replace("{name}", &item_name)
    };
    let (cb_r, cb_f_btn, cb_c_btn) = (on_restore, on_fresh.clone(), on_cancel.clone());
    let (cb_f_err_src, cb_c_err_src) = (on_fresh, on_cancel.clone());
    open_standalone_choice(
        crate::t!("Geri Dönüşüm Kutusu'nda bulundu"),
        msg,
        Some(crate::t!("Seçimimi hatırla (bir daha sorma)")),
        vec![
            StandaloneChoiceBtn {
                label: if is_part { crate::t!("Geri yükle ve sürdür") } else { crate::t!("Geri yükle") },
                primary: true,
                danger: false,
                run: std::rc::Rc::new(move |rem, cx| {
                    if rem {
                        crate::settings::update(cx, |s| s.hd_recycle_bin_action = "restore".to_string());
                    }
                    restore_recycle_item_async(item.clone(), cb_r.clone(), cb_f_err_src.clone(), cb_c_err_src.clone(), cx);
                }),
            },
            StandaloneChoiceBtn {
                label: crate::t!("Tekrar indir"),
                primary: false,
                danger: false,
                run: std::rc::Rc::new(move |rem, cx| {
                    if rem {
                        crate::settings::update(cx, |s| s.hd_recycle_bin_action = "redownload".to_string());
                    }
                    cb_f_btn(cx);
                }),
            },
            StandaloneChoiceBtn {
                label: crate::t!("İptal"),
                primary: false,
                danger: false,
                run: std::rc::Rc::new(move |rem, cx| {
                    if rem {
                        crate::settings::update(cx, |s| s.hd_recycle_bin_action = "cancel".to_string());
                    }
                    cb_c_btn(cx);
                }),
            },
        ],
        on_cancel,
        cx,
    );
}

fn start_download_with_replace(
    s: Source,
    h: Option<String>,
    c: Option<String>,
    d: PathBuf,
    rp: Option<PathBuf>,
    lbl: String,
    cx: &mut gpui::App,
) {
    if let Some(rp) = rp {
        let d_bg = d.clone();
        let starting = Starting::new();
        cx.spawn(async move |cx| {
            let _starting = starting;
            cx.background_executor()
                .spawn(async move { recycle_replaced(Some(rp), &d_bg, &lbl) })
                .await;
            let _ = cx.update(|cx| download_source_with_hash_and_category(s, h, c, d, cx));
        })
        .detach();
    } else {
        download_source_with_hash_and_category(s, h, c, d, cx);
    }
}

/// Checks if a matching file (or resumable `.hdpart` with matching `.hdpart.json`) is in the Windows Recycle Bin before starting
/// `download_source_with_hash_and_category`. If found, applies `hd_recycle_bin_action` or prompts the user.
/// Deletes `replace_path` only when proceeding with a fresh download (never before a Recycle Bin restore/cancel).
#[cfg(windows)]
fn check_recycle_bin_then_download(
    source: Source,
    sha256: Option<String>,
    category_id: Option<String>,
    dir: PathBuf,
    replace_path: Option<PathBuf>,
    replace_label: String,
    cx: &mut gpui::App,
) {
    // Never bypass user-supplied SHA-256 checksum verification by restoring a file from the Recycle Bin.
    if sha256.is_some() || cx.global::<crate::settings::Settings>().hd_recycle_bin_action == "redownload" {
        start_download_with_replace(source, sha256, category_id, dir, replace_path, replace_label, cx);
        return;
    }
    let check_dir = dir.clone();
    let source_for_name = source.clone();
    let starting = Starting::new();
    cx.spawn(async move |cx| {
        let _starting = starting;
        let hit = cx
            .background_executor()
            .spawn(async move {
                let name = match &source_for_name {
                    Source::Link(u) if !u.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("magnet:")) => {
                        let n = label_of(u);
                        if n.is_empty() || n.contains("://") { String::new() } else { n }
                    }
                    _ => String::new(),
                };
                if name.is_empty() {
                    return None;
                }
                let target = check_dir.join(&name);
                let has_state = has_resume_state(&target);
                let items = list_recycle_bin_items();
                let idx = find_in_recycle_bin(&items, &name, &check_dir, true, has_state)?;
                items.into_iter().nth(idx)
            })
            .await;
        let _ = cx.update(|cx| {
            let Some(item) = hit else {
                start_download_with_replace(source, sha256, category_id, dir, replace_path, replace_label, cx);
                return;
            };
            let is_part = item.name.to_ascii_lowercase().ends_with(".hdpart");
            let part = item.clone();
            let (s_restore, h_restore, c_restore, d_restore) = (source.clone(), sha256.clone(), category_id.clone(), dir.clone());
            let (s_fresh, h_fresh, c_fresh, d_fresh, rp_fresh, lbl_fresh) = (source, sha256, category_id, dir, replace_path, replace_label);
            prompt_recycle_bin_match(
                item,
                is_part,
                move |cx| {
                    if is_part {
                        let (part, source, hash, category, dir) = (part.clone(), s_restore.clone(), h_restore.clone(), c_restore.clone(), d_restore.clone());
                        let starting = Starting::new();
                        cx.spawn(async move |cx| {
                            let _starting = starting;
                            let (link, to) = (source.clone(), dir.clone());
                            // added waiting, so that it takes the file over before anything of its own is written
                            let gid = cx
                                .background_executor()
                                .spawn(async move {
                                    let Source::Link(url) = link else { return None };
                                    let gid = connect().ok()?.call("aria2.addUri", vec![json!([url]), json!({ "dir": to.display().to_string(), "pause": true })]).ok()?;
                                    let gid = gid.as_str()?.to_string();
                                    go_on_with_restored(&gid, &part);
                                    Some(gid)
                                })
                                .await;
                            cx.update(|cx| download_source_with_hash_and_category(gid.map_or(source, Source::Follow), hash, category, dir, cx));
                        })
                        .detach();
                    } else {
                        cx.defer(|cx| crate::last_window::settle(cx, false));
                    }
                },
                move |cx| {
                    start_download_with_replace(s_fresh.clone(), h_fresh.clone(), c_fresh.clone(), d_fresh.clone(), rp_fresh.clone(), lbl_fresh.clone(), cx);
                },
                |cx| cx.defer(|cx| crate::last_window::settle(cx, false)),
                cx,
            );
        });
    })
    .detach();
}

/// Downloads `url` into `dir`, optionally verifying `sha256` after completion.
/// Auto-assigns a category when `url` matches a category URL/site rule.
pub fn download_checked(url: String, sha256: Option<String>, dir: PathBuf, cx: &mut gpui::App) {
    let cat = crate::hd_categories::load_arc().match_url_with_reason(&url).map(|(c, _)| c.id.clone());
    download_checked_with_category(url, sha256, cat, dir, cx);
}

/// Downloads `url` into `dir`, tagging it with `category_id` and optionally verifying `sha256`.
pub fn download_checked_with_category(url: String, sha256: Option<String>, category_id: Option<String>, dir: PathBuf, cx: &mut gpui::App) {
    let label = if url.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("magnet:")) { String::new() } else { label_of(&url) };
    let check_dir = dir.clone();
    let label_for_del = label.clone();
    let proceed_after_conflict = move |replace_path: Option<PathBuf>, cx: &mut gpui::App| {
        #[cfg(windows)]
        {
            check_recycle_bin_then_download(
                Source::Link(url.clone()),
                sha256.clone(),
                category_id.clone(),
                dir.clone(),
                replace_path,
                label_for_del.clone(),
                cx,
            );
        }
        #[cfg(not(windows))]
        {
            if let Some(rp) = replace_path {
                let d_bg = dir.clone();
                let f_bg = label_for_del.clone();
                let url_c = url.clone();
                let sha_c = sha256.clone();
                let cat_c = category_id.clone();
                let dir_c = dir.clone();
                cx.spawn(async move |cx| {
                    cx.background_executor()
                        .spawn(async move { recycle_replaced(Some(rp), &d_bg, &f_bg) })
                        .await;
                    let _ = cx.update(|cx| download_source_with_hash_and_category(Source::Link(url_c), sha_c, cat_c, dir_c, cx));
                })
                .detach();
            } else {
                download_source_with_hash_and_category(Source::Link(url.clone()), sha256.clone(), category_id.clone(), dir.clone(), cx);
            }
        }
    };
    check_existing_file_then(&check_dir, &label, proceed_after_conflict, |_| {}, cx);
}

/// Reads `HostUrl=` and `ReferrerUrl=` from a downloaded `.torrent` file's NTFS `:Zone.Identifier` stream.
#[cfg(windows)]
fn read_zone_identifier_urls(path: &Path) -> Vec<String> {
    use std::io::Read;
    let mut stream = path.as_os_str().to_owned();
    stream.push(":Zone.Identifier");
    let Ok(f) = std::fs::File::open(stream) else { return Vec::new() };
    let mut buf = Vec::new();
    if f.take(16 * 1024).read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&buf);
    let mut out = Vec::new();
    for line in text.lines() {
        let l = line.trim();
        let val = l.strip_prefix("HostUrl=").or_else(|| l.strip_prefix("ReferrerUrl="));
        if let Some(v) = val.map(str::trim).filter(|s| !s.is_empty()) {
            out.push(v.to_string());
        }
    }
    out
}

#[cfg(not(windows))]
fn read_zone_identifier_urls(_path: &Path) -> Vec<String> {
    Vec::new()
}

/// Extracts top-level HTTP/HTTPS/UDP URLs (`comment`, `announce`, `announce-list`, `url-list`) from a `.torrent` bencode.
fn torrent_bencode_urls(data: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let push_if_url = |raw: &[u8], out: &mut Vec<String>| {
        let Ok(s) = std::str::from_utf8(raw) else { return };
        let t = s.trim();
        if t.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("http://"))
            || t.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("https://"))
            || t.get(..6).is_some_and(|p| p.eq_ignore_ascii_case("udp://"))
        {
            out.push(t.to_string());
        }
    };
    let mut pos = 0;
    if data.get(pos) != Some(&b'd') {
        return out;
    }
    pos += 1;
    while let Some(&ch) = data.get(pos) {
        if ch == b'e' {
            break;
        }
        let Some(key) = bencode_read_bytes(data, &mut pos) else { break };
        match key {
            b"comment" | b"announce" => {
                if let Some(val) = bencode_read_bytes(data, &mut pos) {
                    push_if_url(val, &mut out);
                } else {
                    break;
                }
            }
            b"announce-list" => {
                if data.get(pos) != Some(&b'l') {
                    if bencode_skip(data, &mut pos, 1).is_none() {
                        break;
                    }
                    continue;
                }
                pos += 1;
                while let Some(&t) = data.get(pos) {
                    if t == b'e' {
                        pos += 1;
                        break;
                    }
                    if t == b'l' {
                        pos += 1;
                        while let Some(&u) = data.get(pos) {
                            if u == b'e' {
                                pos += 1;
                                break;
                            }
                            if let Some(val) = bencode_read_bytes(data, &mut pos) {
                                push_if_url(val, &mut out);
                            } else if bencode_skip(data, &mut pos, 2).is_none() {
                                return out;
                            }
                        }
                    } else if bencode_skip(data, &mut pos, 2).is_none() {
                        return out;
                    }
                }
            }
            b"url-list" => match data.get(pos).copied() {
                Some(b'l') => {
                    pos += 1;
                    while let Some(&u) = data.get(pos) {
                        if u == b'e' {
                            pos += 1;
                            break;
                        }
                        if let Some(val) = bencode_read_bytes(data, &mut pos) {
                            push_if_url(val, &mut out);
                        } else if bencode_skip(data, &mut pos, 2).is_none() {
                            return out;
                        }
                    }
                }
                Some(b'0'..=b'9') => {
                    if let Some(val) = bencode_read_bytes(data, &mut pos) {
                        push_if_url(val, &mut out);
                    } else {
                        break;
                    }
                }
                _ => {
                    if bencode_skip(data, &mut pos, 1).is_none() {
                        break;
                    }
                }
            },
            _ => {
                if bencode_skip(data, &mut pos, 1).is_none() {
                    break;
                }
            }
        }
    }
    out
}

/// A `.torrent` file's download, into `dir`. Matches category URL/site rules from `:Zone.Identifier`,
/// originating browser page (`source_page`), and `.torrent` bencode URLs before falling back to `match_extension()`.
pub fn download_torrent(file: PathBuf, dir: PathBuf, cx: &mut gpui::App) {
    download_torrent_with_ref(file, dir, None, cx);
}

/// Starts a torrent of one file. The old file goes to the Recycle Bin first when it is to be replaced; else, when a file of that name
/// is there, the torrent gets a folder of its own beside it: a torrent cannot rename its file, and would write into the old one.
fn start_one_file_torrent(file: PathBuf, category: Option<String>, dir: PathBuf, name: String, replace: Option<PathBuf>, skip_ask: bool, cx: &mut gpui::App) {
    let starting = Starting::new();
    cx.spawn(async move |cx| {
        let _starting = starting;
        let dir = cx
            .background_executor()
            .spawn(async move {
                recycle_replaced(replace, &dir, &name);
                folder_for_one_file(&dir, &name)
            })
            .await;
        cx.update(|cx| {
            if brings_to_front(cx) {
                reveal_downloads(cx);
            }
            download_source_with_options_and_files(Source::TorrentFile(file), None, category, dir, false, skip_ask, None, cx);
        });
    })
    .detach();
}

/// `dir`, or the first free `name (1)`, `name (2)`... in it when it has a file called `name`.
fn folder_for_one_file(dir: &Path, name: &str) -> PathBuf {
    if existing_file_conflict(dir, name).is_none() {
        return dir.to_path_buf();
    }
    let stem = Path::new(name).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    (1..1000).map(|n| dir.join(format!("{stem} ({n})"))).find(|p| !p.exists()).unwrap_or_else(|| dir.to_path_buf())
}

fn download_torrent_with_ref(file: PathBuf, dir: PathBuf, source_page: Option<String>, cx: &mut gpui::App) {
    let bring_front = brings_to_front(cx);
    let ask_folder = cx.global::<crate::settings::Settings>().hd_ask_folder;
    let recycle_pref = cx.global::<crate::settings::Settings>().hd_recycle_bin_action.clone();
    let file_bg = file.clone();
    let check_dir = dir.clone();
    cx.spawn(async move |cx| {
        let (bytes, url_cat, url_reason, bin_hit) = cx
            .background_executor()
            .spawn(async move {
                const MAX_TORRENT_BYTES: u64 = 32 * 1024 * 1024;
                let bytes = std::fs::File::open(&file_bg).ok().and_then(|f| {
                    use std::io::Read;
                    let mut buf = Vec::new();
                    f.take(MAX_TORRENT_BYTES + 1).read_to_end(&mut buf).ok()?;
                    (buf.len() as u64 <= MAX_TORRENT_BYTES).then_some(buf)
                });
                let mut cand_urls: Vec<String> = Vec::new();
                if let Some(ref sp) = source_page {
                    cand_urls.push(sp.clone());
                }
                cand_urls.extend(read_zone_identifier_urls(&file_bg));
                if let Some(ref b) = bytes {
                    cand_urls.extend(torrent_bencode_urls(b));
                }
                let cat_store = crate::hd_categories::load_arc();
                let url_hit = if !cand_urls.is_empty() {
                    let refs: Vec<&str> = cand_urls.iter().map(String::as_str).collect();
                    cat_store.match_any_url_with_reason(&refs).map(|(c, r)| (c.clone(), r))
                } else {
                    None
                };
                let url_cat = url_hit.as_ref().map(|(c, _)| c.clone());
                let url_reason = url_hit.map(|(_, r)| r);
                #[cfg(windows)]
                let bin_hit = if recycle_pref != "redownload" {
                    bytes
                        .as_deref()
                        .and_then(torrent_info_name)
                        .filter(|n| !n.is_empty())
                        .and_then(|tname| {
                            let mut check_dirs = Vec::new();
                            if let Some(folder) = url_cat
                                .as_ref()
                                .and_then(|c| c.folder.clone())
                                .or_else(|| cat_store.match_extension(&tname).and_then(|c| c.folder.clone()))
                            {
                                check_dirs.push(folder);
                            }
                            check_dirs.push(check_dir);
                            let items = list_recycle_bin_items();
                            find_in_recycle_bin_dirs(&items, &tname, &check_dirs, false)
                        })
                } else {
                    None
                };
                #[cfg(not(windows))]
                let bin_hit: Option<()> = {
                    let _ = (&recycle_pref, &check_dir);
                    None
                };
                (bytes, url_cat, url_reason, bin_hit)
            })
            .await;
        let bytes: Option<std::sync::Arc<[u8]>> = bytes.map(Into::into);
        let _ = cx.update(|cx| {
            let start_torrent = move |cx: &mut gpui::App| {
                let file = file.clone();
                let dir = dir.clone();
                let url_cat = url_cat.clone();
                let url_reason = url_reason.clone();
                let parsed = bytes.as_deref().and_then(torrent_file_list);
                let parsed_ok = parsed.is_some();
                if let Some((name, files)) = parsed
                    && files.len() > 1
                {
                    let auto_cat = url_cat.clone().or_else(|| {
                        let cat_store = crate::hd_categories::load_arc();
                        cat_store
                            .match_keyword(&name)
                            .map(|(c, _)| c.clone())
                            .or_else(|| files.iter().max_by_key(|(_, b)| *b).and_then(|(p, _)| cat_store.match_extension(p).cloned()))
                    });
                    let chosen_dir = auto_cat.as_ref().and_then(|c| c.folder.clone()).unwrap_or_else(|| dir.clone());
                    if !ask_folder {
                        let dir_for_start = chosen_dir.clone();
                        let start_now = move |cx: &mut gpui::App| {
                            if bring_front {
                                reveal_downloads(cx);
                            }
                            download_source_with_options_and_files(
                                Source::TorrentFile(file.clone()),
                                None,
                                auto_cat.clone().map(|c| c.id),
                                dir_for_start.clone(),
                                false,
                                true,
                                None,
                                cx,
                            );
                        };
                        if !name.is_empty()
                            && chosen_dir.join(&name).exists()
                            && cx.global::<crate::settings::Settings>().hd_existing_file == "ask"
                        {
                            let msg = crate::t!("\"{name}\" zaten bu klasörde mevcut.\nDevam edilip mevcut dosyalar doğrulansın mı?").replace("{name}", &name);
                            open_standalone_choice(
                                crate::t!("Klasör zaten var"),
                                msg,
                                None,
                                vec![
                                    StandaloneChoiceBtn {
                                        label: crate::t!("Devam et ve doğrula"),
                                        primary: true,
                                        danger: false,
                                        run: std::rc::Rc::new(move |_, cx| start_now(cx)),
                                    },
                                    StandaloneChoiceBtn {
                                        label: crate::t!("İptal"),
                                        primary: false,
                                        danger: false,
                                        run: std::rc::Rc::new(|_, cx| cx.defer(|cx| crate::last_window::settle(cx, false))),
                                    },
                                ],
                                std::rc::Rc::new(|cx| cx.defer(|cx| crate::last_window::settle(cx, false))),
                                cx,
                            );
                            return;
                        }
                        start_now(cx);
                        return;
                    }
                    let suggested: Vec<usize> = (0..files.len()).collect();
                    let (tx, rx) = std::sync::mpsc::channel();
                    let (otx, orx) = futures::channel::oneshot::channel();
                    std::thread::spawn(move || {
                        let _ = otx.send(rx.recv().ok().flatten());
                    });
                    let init_cat = url_cat.as_ref().map(|c| c.id.clone());
                    let init_dir = url_cat.as_ref().and_then(|c| c.folder.clone()).unwrap_or(dir);
                    crate::torrent_choice::open_window(name, files, suggested, init_cat, url_reason, init_dir, tx, cx);
                    let starting = Starting::new();
                    cx.spawn(async move |cx| {
                        let _starting = starting;
                        let answer = orx.await.ok().flatten();
                        let _ = cx.update(|cx| {
                            if let Some((chosen, cat, chosen_dir)) = answer {
                                if brings_to_front(cx) {
                                    reveal_downloads(cx);
                                }
                                download_source_with_options_and_files(
                                    Source::TorrentFile(file),
                                    None,
                                    cat,
                                    chosen_dir,
                                    false,
                                    true,
                                    Some(chosen),
                                    cx,
                                );
                            } else if !crate::workspace::any_main_window(cx) && !crate::torrent_choice::window_open(cx) && !standalone_window_open() {
                                crate::last_window::settle(cx, false);
                            }
                        });
                    })
                    .detach();
                    return;
                }
                let parsed_name = bytes.as_deref().and_then(torrent_info_name);
                // When a single-file `.torrent` matches a URL/site category rule WITH a save folder, save directly into it.
                if let Some(ref cat) = url_cat
                    && cat.folder.is_some()
                {
                    let chosen_dir = cat.folder.clone().unwrap_or(dir);
                    let cat_id = cat.id.clone();
                    let tname = parsed_name.clone().unwrap_or_default();
                    let dir_go = chosen_dir.clone();
                    let tname_del = tname.clone();
                    check_existing_file_then(
                        &chosen_dir,
                        &tname,
                        move |replace_path, cx| {
                            start_one_file_torrent(file.clone(), Some(cat_id.clone()), dir_go.clone(), tname_del.clone(), replace_path, parsed_ok, cx);
                        },
                        |cx| cx.defer(|cx| crate::last_window::settle(cx, false)),
                        cx,
                    );
                    return;
                }
                if ask_folder {
                    let tname = parsed_name.clone().unwrap_or_default();
                    let label = parsed_name
                        .or_else(|| file.file_name().map(|n| n.to_string_lossy().into_owned()))
                        .unwrap_or_default();
                    ask_exists_then_folder(
                        label,
                        tname.clone(),
                        dir,
                        url_cat.map(|c| c.id),
                        url_reason,
                        std::rc::Rc::new(move |chosen, cat, replace, cx| {
                            start_one_file_torrent(file.clone(), cat, chosen, tname.clone(), replace, parsed_ok, cx);
                        }),
                        std::rc::Rc::new(|cx| {
                            if !crate::workspace::any_main_window(cx) && !crate::torrent_choice::window_open(cx) && !standalone_window_open() {
                                crate::last_window::settle(cx, false);
                            }
                        }),
                        cx,
                    );
                    return;
                }
                let auto_cat = parsed_name.as_deref().and_then(|n| {
                    let store = crate::hd_categories::load_arc();
                    store.match_keyword(n).map(|(c, _)| c.clone()).or_else(|| store.match_extension(n).cloned())
                });
                let chosen_dir = auto_cat.as_ref().and_then(|c| c.folder.clone()).unwrap_or(dir);
                let tname = parsed_name.unwrap_or_default();
                let dir_go = chosen_dir.clone();
                let tname_del = tname.clone();
                let cat_id = auto_cat.map(|c| c.id);
                check_existing_file_then(
                    &chosen_dir,
                    &tname,
                    move |replace_path, cx| {
                        start_one_file_torrent(file.clone(), cat_id.clone(), dir_go.clone(), tname_del.clone(), replace_path, parsed_ok, cx);
                    },
                    |cx| cx.defer(|cx| crate::last_window::settle(cx, false)),
                    cx,
                );
            };
            #[cfg(windows)]
            if let Some(item) = bin_hit {
                let is_part = item.name.to_ascii_lowercase().ends_with(".hdpart");
                prompt_recycle_bin_match(
                    item,
                    is_part,
                    |cx| cx.defer(|cx| crate::last_window::settle(cx, false)),
                    start_torrent,
                    |cx| cx.defer(|cx| crate::last_window::settle(cx, false)),
                    cx,
                );
                return;
            }
            start_torrent(cx);
        });
    })
    .detach();
}

pub fn download_source(source: Source, dir: PathBuf, cx: &mut gpui::App) {
    download_source_with_options_and_files(source, None, None, dir, false, false, None, cx)
}

/// Re-adds a previously downloaded torrent to HyperDownload without prompting so it verifies existing files and resumes seeding.
/// `kept` is what was downloaded: a single file lies in `dir` itself, and hyperdownload would look for it in a folder of the torrent's.
pub fn resume_seeding(source: String, kept: PathBuf, dir: PathBuf, category: Option<String>, cx: &mut gpui::App) {
    resume_seeding_with_files(source, kept, dir, category, None, cx);
}

/// Re-adds a previously downloaded torrent directly via RPC (without creating a fake Status Center card or clobbering `finished_ms`).
pub fn resume_seeding_with_files(
    source: String,
    kept: PathBuf,
    dir: PathBuf,
    category: Option<String>,
    preselected_files: Option<Vec<usize>>,
    cx: &mut gpui::App,
) {
    let s = source.trim().to_string();
    if s.is_empty() {
        return;
    }
    let link = is_link(&s);
    if !link && !Path::new(&s).is_file() {
        return;
    }
    cx.background_executor()
        .spawn(async move {
            let Ok(rpc) = connect() else { return };
            let mut options = json!({
                "dir": dir.display().to_string(),
                "hd-ask-files": "false",
            });
            if kept.is_file() {
                options["hd-own-folder"] = json!("false");
            }
            if let Some(ref pre) = preselected_files
                && !pre.is_empty()
            {
                let sel = pre.iter().map(|i| (i + 1).to_string()).collect::<Vec<_>>().join(",");
                options["select-file"] = json!(sel);
            }
            let res = if link {
                rpc.call("aria2.addUri", vec![json!([s]), options])
            } else {
                match std::fs::read(&s) {
                    Ok(bytes) => rpc.call("aria2.addTorrent", vec![json!(base64(&bytes)), json!([]), options]),
                    Err(_) => return,
                }
            };
            if let Ok(v) = res
                && let Some(gid) = v.as_str()
                && !gid.is_empty()
                && let Some(ref cat_id) = category
            {
                crate::hd_categories::assign_gid(gid, Some(cat_id));
            }
        })
        .detach();
}

fn download_source_with_hash_and_category(source: Source, sha256: Option<String>, initial_category: Option<String>, dir: PathBuf, cx: &mut gpui::App) {
    download_source_with_options_and_files(source, sha256, initial_category, dir, false, false, None, cx)
}

fn download_source_with_options(source: Source, sha256: Option<String>, initial_category: Option<String>, dir: PathBuf, ask_dir: bool, skip_ask: bool, cx: &mut gpui::App) {
    download_source_with_options_and_files(source, sha256, initial_category, dir, ask_dir, skip_ask, None, cx)
}

#[allow(clippy::too_many_arguments)]
fn download_source_with_options_and_files(
    source: Source,
    sha256: Option<String>,
    initial_category: Option<String>,
    dir: PathBuf,
    ask_dir: bool,
    skip_ask: bool,
    preselected_files: Option<Vec<usize>>,
    cx: &mut gpui::App,
) {
    let initial_follow = if let Source::Follow(ref g) = source {
        if !try_claim_follow(g) {
            return;
        }
        Some(g.clone())
    } else {
        None
    };
    let label = match &source {
        Source::Link(u) => label_of(u),
        Source::TorrentFile(p) => p.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        Source::Follow(_) => crate::t!("tarayıcıdan").to_string(),
    };
    let url = match &source {
        Source::Link(u) => u.clone(),
        Source::TorrentFile(p) => p.display().to_string(),
        Source::Follow(g) => g.clone(),
    };
    let title = format!("{} {}", crate::t!("İndiriliyor:"), label);
    let follow_guard = FollowGuard(initial_follow);
    // a torrent's file list is chosen in a window: the download's thread asks the window through this
    let (ask_tx, mut ask_rx) = futures::channel::mpsc::unbounded::<Ask>();
    let (reveal_tx, mut reveal_rx) = futures::channel::mpsc::unbounded::<()>();
    {
        cx.spawn(async move |cx| {
            use futures::StreamExt;
            while reveal_rx.next().await.is_some() {
                let _ = cx.update(|cx| {
                    if brings_to_front(cx) {
                        reveal_downloads(cx);
                    }
                });
            }
        })
        .detach();
    }
    // a video of a torrent can be watched while it downloads: the card gets an "İzle" button (its id is known once it is made)
    let card = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let (watch_tx, mut watch_rx) = futures::channel::mpsc::unbounded::<(PathBuf, String, usize)>();
    let (pause_sync_tx, mut pause_sync_rx) = futures::channel::mpsc::unbounded::<bool>();
    {
        let card = card.clone();
        cx.spawn(async move |cx| {
            use futures::StreamExt;
            while let Some((path, live, file)) = watch_rx.next().await {
                let mut id = card.load(std::sync::atomic::Ordering::Acquire);
                for _ in 0..10 {
                    if id != 0 {
                        break;
                    }
                    cx.background_executor().timer(Duration::from_millis(10)).await;
                    id = card.load(std::sync::atomic::Ordering::Acquire);
                }
                if id != 0 {
                    let _ = cx.update(|cx| {
                        let p = path.clone();
                        let run: std::rc::Rc<dyn Fn(&mut gpui::App)> = std::rc::Rc::new(move |cx| watch(&live, file, p.clone(), cx));
                        crate::status_center::set_live_action(cx, id, (crate::t!("İzle").to_string(), run));
                    });
                }
            }
        })
        .detach();
    }
    {
        let card = card.clone();
        cx.spawn(async move |cx| {
            use futures::StreamExt;
            while let Some(is_paused) = pause_sync_rx.next().await {
                let mut id = card.load(std::sync::atomic::Ordering::Acquire);
                for _ in 0..10 {
                    if id != 0 {
                        break;
                    }
                    cx.background_executor().timer(Duration::from_millis(10)).await;
                    id = card.load(std::sync::atomic::Ordering::Acquire);
                }
                if id != 0 {
                    let _ = cx.update(|cx| crate::status_center::set_paused(cx, id, is_paused));
                }
            }
        })
        .detach();
    }
    cx.spawn(async move |cx| {
        use futures::StreamExt;
        while let Some((name, tdir, files, suggested, initial_cat, reply)) = ask_rx.next().await {
            let _ = cx.update(|cx| ask_files(name, tdir, files, suggested, initial_cat, reply, cx));
        }
    })
    .detach();
    // (read here, on the interface thread: the download's own thread has no settings of its own)
    let notices = cx.global::<crate::settings::Settings>().hd_torrent_notices;
    let card_of_thread = card.clone();
    let was_duplicate = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let dup_flag = was_duplicate.clone();
    let extract_slot: Arc<std::sync::Mutex<Option<(PathBuf, bool, Option<String>)>>> = Arc::new(std::sync::Mutex::new(None));
    let extract_slot_thread = extract_slot.clone();
    let card_on_done = card.clone();
    let initial_gid_for_cancel = match &source {
        Source::Follow(g) => g.clone(),
        _ => String::new(),
    };
    let initial_url_for_cancel = match &source {
        Source::Link(u) => u.clone(),
        _ => String::new(),
    };
    let cancel_meta: Arc<std::sync::Mutex<(String, String, String, bool)>> = Arc::new(std::sync::Mutex::new((
        initial_gid_for_cancel,
        initial_url_for_cancel,
        label.clone(),
        matches!(source, Source::TorrentFile(_)),
    )));
    let cancel_meta_thread = cancel_meta.clone();
    let id = crate::status_center::start_with_id(
        cx,
        title,
        move |t: Arc<rf_win::fileops::Tracker>| {
            let card = card_of_thread;
            struct ShapeGuard(Arc<std::sync::atomic::AtomicU64>);
            impl Drop for ShapeGuard {
                fn drop(&mut self) {
                    let id = self.0.load(std::sync::atomic::Ordering::Relaxed);
                    if id != 0 {
                        crate::downloads_view::set_shape(id, None);
                    }
                }
            }
            let _shape_guard = ShapeGuard(card.clone());
            let mut follow_guard = follow_guard;
            let mut rpc = match connect() {
                Ok(r) => r,
                Err(Unavailable::NotInstalled) => anyhow::bail!("{}", crate::t!("hyperdownload kurulu değil: Ayarlar › Eklentiler'den kurabilirsiniz")),
                Err(Unavailable::NoAnswer(e)) => anyhow::bail!("{e}"),
            };
            let mut options = json!({ "dir": dir.display().to_string() });
            if ask_dir {
                options["hd-ask"] = json!("true");
            }
            if skip_ask {
                options["hd-ask-files"] = json!("false");
                if saves_flat(initial_category.as_deref()) {
                    options["hd-own-folder"] = json!("false");
                }
            }
            if let Some(h) = &sha256 {
                options["checksum"] = json!(format!("sha-256={h}"));
            }
            if let Some(ref pre) = preselected_files
                && !pre.is_empty()
            {
                let sel = pre.iter().map(|i| (i + 1).to_string()).collect::<Vec<_>>().join(",");
                options["select-file"] = json!(sel);
            }
            let gid = match &source {
                Source::Link(u) => rpc.call("aria2.addUri", vec![json!([u]), options]),
                Source::TorrentFile(p) => {
                    let bytes = std::fs::read(p).map_err(|e| anyhow::anyhow!("{}: {e}", p.display()))?;
                    room_for_torrent(&bytes, preselected_files.as_deref(), &dir)?;
                    rpc.call("aria2.addTorrent", vec![json!(base64(&bytes)), json!([]), options])
                }
                Source::Follow(g) => Ok(json!(g)),
            }
            .map_err(anyhow::Error::msg)?;
            let gid = gid.as_str().unwrap_or_default().to_string();
            if !follow_guard.claim(&gid) {
                // Another Status Center card is already tracking this exact GID: silently drop the duplicate card.
                dup_flag.store(true, std::sync::atomic::Ordering::Relaxed);
                return Ok(false);
            }
            if let Some(ref cat_id) = initial_category {
                crate::hd_categories::assign_gid(&gid, Some(cat_id));
            }
            let mut tracked_gid = gid.clone();
            {
                let mut m = cancel_meta_thread.lock().unwrap_or_else(|e| e.into_inner());
                m.0 = tracked_gid.clone();
            }
            let mut active_category = initial_category.clone();
            let mut paused = false;
            let mut pause_grace_until: Option<Instant> = None;
            let mut asked = false;
            let mut offered = false;
            // (one that had begun before this card, at rustyfiles' start, is not announced as a new one; `None` until it is looked at)
            let mut told_start: Option<bool> = None;
            let mut watch_path: Option<(PathBuf, String, usize)> = None;
            let mut last_title = String::new();
            let mut last_shape: Option<Option<crate::downloads_view::Shape>> = None;
            let mut last_progress: (u64, u64, String, Option<String>) = (u64::MAX, u64::MAX, String::new(), None);
            let mut mark = PartMark(None);
            // since when the add-on has not answered
            let mut silent: Option<Instant> = None;
            let loop_started = Instant::now();
            loop {
                if t.cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    let _ = rpc.call("aria2.remove", vec![json!(tracked_gid)]);
                    let _ = rpc.call("aria2.removeDownloadResult", vec![json!(tracked_gid)]);
                    return Ok(false);
                }
                let want_pause = t.paused.load(std::sync::atomic::Ordering::Relaxed);
                if want_pause != paused {
                    // (asked again the next time round when it did not get through)
                    if rpc.call(if want_pause { "aria2.pause" } else { "aria2.unpause" }, vec![json!(tracked_gid)]).is_ok() {
                        paused = want_pause;
                        pause_grace_until = Some(Instant::now() + Duration::from_millis(1800));
                    }
                }
                let v = match rpc.call("aria2.tellStatus", vec![json!(tracked_gid)]) {
                    Ok(v) => v,
                    // taken off its list elsewhere (its own window, another rustyfiles): nothing left to follow
                    Err(e) if is_forgotten(&e) => return Ok(false),
                    Err(_) => {
                        // It ended, or was started again with another port and secret: the card asked the old one for ever.
                        let since = *silent.get_or_insert_with(Instant::now);
                        if since.elapsed() >= GONE_AFTER {
                            match running() {
                                Some(r) => rpc = r,
                                None => anyhow::bail!("{}", crate::t!("hyperdownload kapandı")),
                            }
                            silent = None;
                        }
                        std::thread::sleep(Duration::from_millis(300));
                        continue;
                    }
                };
                silent = None;
                let s = seen(&v);
                if s.status == "paused" || s.status == "active" {
                    let remote_paused = s.status == "paused";
                    if remote_paused == paused {
                        pause_grace_until = None;
                    } else if pause_grace_until.is_none_or(|until| Instant::now() >= until) {
                        paused = remote_paused;
                        pause_grace_until = None;
                        let _ = pause_sync_tx.unbounded_send(remote_paused);
                    }
                }
                if let Some(live) = v.get("gid").and_then(Value::as_str).filter(|s| !s.is_empty() && *s != tracked_gid.as_str()) {
                    if !follow_guard.claim(live) {
                        dup_flag.store(true, std::sync::atomic::Ordering::Relaxed);
                        return Ok(false);
                    }
                    crate::hd_categories::rename_gid(&tracked_gid, live);
                    tracked_gid = live.to_string();
                    let mut m = cancel_meta_thread.lock().unwrap_or_else(|e| e.into_inner());
                    m.0 = tracked_gid.clone();
                }
                if v.get("hdKind").and_then(Value::as_str) == Some("torrent") {
                    let mut m = cancel_meta_thread.lock().unwrap_or_else(|e| e.into_inner());
                    m.3 = true;
                } else if let Some(u) = v.pointer("/files/0/uris/0/uri").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    let mut m = cancel_meta_thread.lock().unwrap_or_else(|e| e.into_inner());
                    if m.1.is_empty() {
                        m.1 = u.to_string();
                    }
                }
                t.bytes.set(s.done, s.total.max(s.done));
                // the card shows this same speed as the Downloads page (issue 5687)
                t.bytes.report_speed(s.speed);
                // the unfinished file's icon in its folder shows how far it is (an HTTP download's, whose size is known)
                if let Some(p) = s.path.as_ref().filter(|_| s.total > 0 && v.get("hdKind").and_then(Value::as_str) != Some("torrent")) {
                    mark.set(p, s.done, s.total);
                }
                // the card's molten bar (the connections' pieces, or a torrent's piece map)
                let card_id = card.load(std::sync::atomic::Ordering::Relaxed);
                if card_id != 0 {
                    let shape = (s.status == "active" || s.status == "paused").then(|| crate::downloads_view::shape_of(&v));
                    if last_shape.as_ref() != Some(&shape) {
                        crate::downloads_view::set_shape(card_id, shape.clone());
                        last_shape = Some(shape);
                    }
                }
                let raw_name = s
                    .path
                    .as_ref()
                    .filter(|_| v.get("hdKind").and_then(Value::as_str) != Some("torrent"))
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().into_owned())
                    .or_else(|| v.pointer("/bittorrent/info/name").and_then(Value::as_str).map(str::to_string));
                // Replace the initial "from the browser" label with the real file/torrent name as soon as it is known.
                if let Some(real) = raw_name.as_deref().filter(|n| !n.is_empty())
                    && real != last_title
                {
                    last_title = real.to_string();
                    {
                        let mut m = cancel_meta_thread.lock().unwrap_or_else(|e| e.into_inner());
                        m.2 = real.to_string();
                    }
                    if let Some(retitle) = &t.retitle {
                        retitle(format!("{} {real}", crate::t!("İndiriliyor:")));
                    }
                }
                // a magnet still getting its file list says so, instead of standing at 0 with nothing going on
                let name = if crate::downloads_view::is_searching(&v) {
                    Some(match raw_name {
                        Some(n) if !n.is_empty() => format!("{n} · {}", crate::t!("Eşler aranıyor…")),
                        _ => crate::t!("Eşler aranıyor…").to_string(),
                    })
                } else if v.get("hdReconnecting").and_then(Value::as_bool) == Some(true) {
                    let label = crate::t!("Yeniden bağlanıyor…").to_string();
                    Some(match raw_name {
                        Some(n) if !n.is_empty() => format!("{n} · {label}"),
                        _ => label,
                    })
                } else {
                    raw_name
                };
                if last_progress.0 != s.done || last_progress.1 != s.total || last_progress.2 != s.status || last_progress.3 != name {
                    last_progress = (s.done, s.total, s.status.clone(), name.clone());
                    (t.on_progress)(1, 0, name);
                }
                // a torrent whose file list waits for the user's choice
                if s.status == "waiting" && v.get("hdChoice").and_then(Value::as_bool) == Some(true) && !asked {
                    let choices = rpc.call("hd.choices", vec![]).unwrap_or(Value::Null);
                    let mine = choices.as_array().and_then(|a| a.iter().find(|c| c.get("gid").and_then(Value::as_str) == Some(tracked_gid.as_str()))).cloned();
                    if let Some(c) = mine {
                        asked = true;
                        let n = |v: &Value| v.as_str().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
                        let files: Vec<(String, u64)> = c["files"].as_array().map(|a| a.iter().map(|f| (f["path"].as_str().unwrap_or_default().to_string(), n(&f["length"]))).collect()).unwrap_or_default();
                        let count = files.len();
                        let suggested: Vec<usize> = (0..count).collect();
                        let (tx, rx) = std::sync::mpsc::channel();
                        let name = c["name"].as_str().unwrap_or_default().to_string();
                        let tdir = v.get("dir").and_then(Value::as_str).filter(|s| !s.is_empty()).map(PathBuf::from).unwrap_or_else(|| dir.clone());
                        let cur_cat = crate::hd_categories::for_gid(&tracked_gid).or_else(|| active_category.clone());
                        let _ = ask_tx.unbounded_send((name.clone(), tdir, files, suggested, cur_cat, tx));
                        let answer = loop {
                            if t.cancel.load(std::sync::atomic::Ordering::Relaxed) {
                                break None;
                            }
                            match rx.recv_timeout(Duration::from_millis(300)) {
                                Ok(a) => break a,
                                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                                Err(_) => break None,
                            }
                        };
                        match answer {
                            Some((files, chosen_cat, chosen_dir)) => {
                                active_category = chosen_cat.clone();
                                crate::hd_categories::assign_gid(&tracked_gid, chosen_cat.as_deref());
                                let list: Vec<Value> = files.iter().map(|i| json!((i + 1).to_string())).collect();
                                rpc.call("hd.choose", vec![json!(tracked_gid), json!(list), torrent_dir_options(&chosen_dir, &name, count)]).map_err(anyhow::Error::msg)?;
                                let _ = reveal_tx.unbounded_send(());
                            }
                            None => {
                                let _ = rpc.call("aria2.remove", vec![json!(tracked_gid)]);
                                return Ok(false);
                            }
                        }
                    } else {
                        std::thread::sleep(Duration::from_millis(400));
                    }
                    continue;
                }
                // a torrent's video: offered for watching while it downloads (from the add-on's local stream)
                if !offered && s.status == "active" && v.get("hdKind").and_then(Value::as_str) == Some("torrent") {
                    let main = v.get("hdMainFile").and_then(Value::as_str).and_then(|m| m.parse::<usize>().ok());
                    let file = main
                        .and_then(|m| m.checked_sub(1))
                        .and_then(|idx| v["files"].as_array().and_then(|f| f.get(idx)).and_then(|f| f["path"].as_str()).map(str::to_string));
                    // (a magnet, or a torrent whose files were chosen, gets a GID of its own once it runs: `tellStatus` names it and
                    // `hd.streamUrl` takes only that one; with the GID it was added under it said "only a torrent's files stream" and
                    // Watch never came. Seen on the Mac with HyperDownload 0.2.0, the add-on's rpc.rs works the same way here.)
                    let live = v.get("gid").and_then(Value::as_str).unwrap_or(gid.as_str());
                    if let (Some(m), Some(file)) = (main, file)
                        && rf_player::can_open(Path::new(&file))
                        && let Ok(url) = rpc.call("hd.streamUrl", vec![json!(live), json!(m.to_string())])
                        && let Some(url) = url.as_str()
                    {
                        let name = Path::new(&file).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        let place = (crate::look::stream::path(url, &name), live.to_string(), m);
                        let _ = watch_tx.unbounded_send(place.clone());
                        watch_path = Some(place);
                        offered = true;
                    }
                }
                let seeding = v.get("hdSeeding").and_then(Value::as_bool) == Some(true);
                // a torrent says it started, once, as a Windows notification (with Watch when its main file plays)
                let begun = *told_start.get_or_insert(matches!(source, Source::Follow(_)) && s.done > 0);
                if notices && !begun && !seeding && s.status == "active" && v.get("hdKind").and_then(Value::as_str) == Some("torrent") && !crate::downloads_view::is_searching(&v) {
                    told_start = Some(true);
                    let tname = v.get("hdTitle").and_then(Value::as_str).filter(|n| !n.is_empty()).or_else(|| v.pointer("/bittorrent/info/name").and_then(Value::as_str)).unwrap_or_default().to_string();
                    torrent_notice(&gid, crate::t!("Torrent indiriliyor"), &tname, watch_path.clone(), None);
                }
                match (s.status.as_str(), seeding) {
                    ("complete", _) | (_, true) => {
                        // the Downloads page's "Finished" list (only clear non-seeding entries from the add-on so seeding continues)
                        let torrent = v.get("hdKind").and_then(Value::as_str) == Some("torrent");
                        let resolved = if torrent {
                            let roots = excluded_torrent_roots(Some(&dir));
                            resolve_torrent_place(&v, s.path.as_ref(), &roots)
                        } else {
                            s.path.as_ref().map(|p| {
                                let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                                (p.clone(), name)
                            })
                        };
                        if let Some((place, name)) = resolved {
                            if notices && torrent {
                                torrent_notice(&gid, crate::t!("Torrent indirildi"), &name, None, Some(place.clone()));
                            }
                            let category = if seeding {
                                if let Some(ref cid) = active_category
                                    && crate::hd_categories::for_gid(&tracked_gid).is_none()
                                {
                                    crate::hd_categories::assign_gid(&tracked_gid, Some(cid));
                                }
                                crate::hd_categories::copy_gid_to_path(&tracked_gid, &place)
                                    .or_else(|| (tracked_gid != gid).then(|| crate::hd_categories::copy_gid_to_path(&gid, &place)).flatten())
                                    .or_else(|| active_category.clone())
                            } else {
                                crate::hd_categories::carry_gid_to_path(&tracked_gid, &place)
                                    .or_else(|| (tracked_gid != gid).then(|| crate::hd_categories::carry_gid_to_path(&gid, &place)).flatten())
                                    .or_else(|| active_category.clone())
                            };
                            let extract_cat = category.clone();
                            let extract_place = place.clone();
                            crate::hd_history::record(crate::hd_history::Entry {
                                name,
                                path: place,
                                size: s.total.max(s.done),
                                source: history_source(&source, &url, &v),
                                torrent,
                                finished_ms: crate::hd_history::now_ms(),
                                category,
                            });
                            *extract_slot_thread.lock().unwrap_or_else(|e| e.into_inner()) = Some((extract_place, torrent, extract_cat));
                        }
                        if !seeding {
                            let _ = rpc.call("aria2.removeDownloadResult", vec![json!(tracked_gid)]);
                        }
                        if let Some(p) = s.path {
                            t.results.lock().unwrap_or_else(|e| e.into_inner()).push((PathBuf::from(&url), p));
                        }
                        (t.on_progress)(1, 1, None);
                        return Ok(true);
                    }
                    ("error", _) => anyhow::bail!("{}", s.error),
                    ("removed", _) => return Ok(false),
                    _ => {}
                }
                let wait_ms = if last_progress.2.is_empty() || last_progress.2 == "waiting" {
                    if loop_started.elapsed() < Duration::from_secs(5) { 50 } else { 150 }
                } else {
                    600
                };
                std::thread::sleep(Duration::from_millis(wait_ms));
            }
        },
        Some(Box::new(move |ok, cx| {
            if was_duplicate.load(std::sync::atomic::Ordering::Relaxed) {
                let cid = card_on_done.load(std::sync::atomic::Ordering::Relaxed);
                if cid != 0 {
                    crate::status_center::remove(cx, cid);
                }
            }
            if ok
                && let Some((place, is_torrent, cat)) = extract_slot.lock().unwrap_or_else(|e| e.into_inner()).take()
            {
                maybe_auto_extract(place, is_torrent, cat, cx);
            }
            if !crate::workspace::any_main_window(cx) && !crate::torrent_choice::window_open(cx) && !standalone_window_open() {
                crate::last_window::settle(cx, false);
            }
        })),
    );
    card.store(id, std::sync::atomic::Ordering::Release);
    let cancel_prompt_open = Arc::new(std::sync::atomic::AtomicBool::new(false));
    crate::status_center::set_on_cancel(cx, id, move |target_win: Option<gpui::AnyWindowHandle>, cx: &mut gpui::App| {
        if cancel_prompt_open.swap(true, std::sync::atomic::Ordering::AcqRel) {
            return;
        }
        let (gid, url_hint, disp_name, is_torrent) = cancel_meta.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if gid.is_empty() {
            cancel_prompt_open.store(false, std::sync::atomic::Ordering::Release);
            crate::status_center::cancel_op_by_id(cx, id);
            return;
        }
        let name = if disp_name.is_empty() { gid.clone() } else { disp_name };
        let open_reset = cancel_prompt_open.clone();
        let shown_on_main = target_win.is_some_and(|wh| {
            let gid = gid.clone();
            let url_hint = url_hint.clone();
            let name = name.clone();
            let open_reset_btn = open_reset.clone();
            let open_reset_dis = open_reset.clone();
            wh.update(cx, |_, window, cx| {
                window.activate_window();
                if is_torrent {
                    let pref = crate::downloads_view::load_delete_pref();
                    let save_toggle = std::rc::Rc::new(std::cell::Cell::new(pref.save));
                    let save_a = save_toggle.clone();
                    let save_b = save_toggle.clone();
                    let (g_a, g_b) = (gid.clone(), gid);
                    let (open_a, open_b) = (open_reset_btn.clone(), open_reset_btn.clone());
                    let msg = crate::t!("\"{name}\" kaldırılsın mı?\nYalnızca torrent kaydını mı yoksa indirilen dosyaları da mı silmek istediğinizi seçin.").replace("{name}", &name);
                    let check = crate::prompt::Check {
                        label: crate::t!("Son seçimimi hatırla").into(),
                        note: gpui::SharedString::default(),
                        on: save_toggle,
                    };
                    let only_kind = if pref.save && pref.delete_files { crate::prompt::Kind::Normal } else { crate::prompt::Kind::Primary };
                    let files_kind = if pref.save && pref.delete_files { crate::prompt::Kind::Primary } else { crate::prompt::Kind::Normal };
                    crate::prompt::show_with_checks_and_dismiss(
                        crate::t!("Torrenti sil"),
                        Some(msg),
                        Vec::new(),
                        vec![check],
                        vec![
                            crate::prompt::Button::new(crate::t!("Yalnızca torrent"), only_kind, move |_, _, cx| {
                                let p = crate::downloads_view::DeletePref { save: save_a.get(), delete_files: false };
                                let g = g_a.clone();
                                let open = open_a.clone();
                                cx.spawn(async move |cx| {
                                    cx.background_executor()
                                        .spawn(async move {
                                            crate::downloads_view::save_delete_pref(p);
                                            stop_and_remove_gids_mode(&[g], false);
                                        })
                                        .await;
                                    let _ = cx.update(|cx| {
                                        crate::status_center::cancel_op_by_id(cx, id);
                                        open.store(false, std::sync::atomic::Ordering::Release);
                                    });
                                })
                                .detach();
                                Ok(())
                            }),
                            crate::prompt::Button::new(crate::t!("Torrent ve dosyalar"), files_kind, move |_, _, cx| {
                                let p = crate::downloads_view::DeletePref { save: save_b.get(), delete_files: true };
                                let g = g_b.clone();
                                let open = open_b.clone();
                                cx.spawn(async move |cx| {
                                    cx.background_executor()
                                        .spawn(async move {
                                            crate::downloads_view::save_delete_pref(p);
                                            stop_and_remove_gids_mode(&[g], true);
                                        })
                                        .await;
                                    let _ = cx.update(|cx| {
                                        crate::status_center::cancel_op_by_id(cx, id);
                                        open.store(false, std::sync::atomic::Ordering::Release);
                                    });
                                })
                                .detach();
                                Ok(())
                            }),
                            crate::prompt::Button::new(crate::t!("İptal"), crate::prompt::Kind::Normal, move |_, _, _| {
                                open_reset_btn.store(false, std::sync::atomic::Ordering::Release);
                                Ok(())
                            }),
                        ],
                        None,
                        move |_| open_reset_dis.store(false, std::sync::atomic::Ordering::Release),
                        window,
                        cx,
                    );
                } else {
                    let msg = crate::t!("\"{name}\" şu anda indiriliyor. İndirme durdurulup listeden kaldırılsın mı?").replace("{name}", &name);
                    let item = (gid, url_hint, name);
                    let open_yes = open_reset_btn.clone();
                    crate::prompt::show_with_checks_and_dismiss(
                        crate::t!("Etkin indirme durdurulsun mu?"),
                        Some(msg),
                        Vec::new(),
                        Vec::new(),
                        vec![
                            crate::prompt::Button::new(crate::t!("Durdur ve kaldır"), crate::prompt::Kind::Primary, move |_, _, cx| {
                                let item = item.clone();
                                let open = open_yes.clone();
                                cx.spawn(async move |cx| {
                                    cx.background_executor()
                                        .spawn(async move { stop_and_remove_http_gids_with_hints(&[item]) })
                                        .await;
                                    let _ = cx.update(|cx| {
                                        crate::status_center::cancel_op_by_id(cx, id);
                                        open.store(false, std::sync::atomic::Ordering::Release);
                                    });
                                })
                                .detach();
                                Ok(())
                            }),
                            crate::prompt::Button::new(crate::t!("İptal"), crate::prompt::Kind::Normal, move |_, _, _| {
                                open_reset_btn.store(false, std::sync::atomic::Ordering::Release);
                                Ok(())
                            }),
                        ],
                        None,
                        move |_| open_reset_dis.store(false, std::sync::atomic::Ordering::Release),
                        window,
                        cx,
                    );
                }
            })
            .is_ok()
        });
        if shown_on_main {
            return;
        }
        // No main browser window available: fall back to a standalone prompt window.
        let on_cancel_win: std::rc::Rc<dyn Fn(&mut gpui::App)> = {
            let open = cancel_prompt_open.clone();
            std::rc::Rc::new(move |_| open.store(false, std::sync::atomic::Ordering::Release))
        };
        if is_torrent {
            let pref = crate::downloads_view::load_delete_pref();
            let (g_a, g_b) = (gid.clone(), gid);
            let (open_a, open_b) = (cancel_prompt_open.clone(), cancel_prompt_open.clone());
            let open_c = cancel_prompt_open.clone();
            let msg = crate::t!("\"{name}\" kaldırılsın mı?\nYalnızca torrent kaydını mı yoksa indirilen dosyaları da mı silmek istediğinizi seçin.").replace("{name}", &name);
            open_standalone_choice(
                crate::t!("Torrenti sil"),
                msg,
                Some(crate::t!("Son seçimimi hatırla")),
                vec![
                    StandaloneChoiceBtn {
                        label: crate::t!("Yalnızca torrent"),
                        primary: !(pref.save && pref.delete_files),
                        danger: false,
                        run: std::rc::Rc::new(move |rem, cx| {
                            let p = crate::downloads_view::DeletePref { save: rem, delete_files: false };
                            let g = g_a.clone();
                            let open = open_a.clone();
                            cx.spawn(async move |cx| {
                                cx.background_executor()
                                    .spawn(async move {
                                        crate::downloads_view::save_delete_pref(p);
                                        stop_and_remove_gids_mode(&[g], false);
                                    })
                                    .await;
                                let _ = cx.update(|cx| {
                                    crate::status_center::cancel_op_by_id(cx, id);
                                    open.store(false, std::sync::atomic::Ordering::Release);
                                });
                            })
                            .detach();
                        }),
                    },
                    StandaloneChoiceBtn {
                        label: crate::t!("Torrent ve dosyalar"),
                        primary: pref.save && pref.delete_files,
                        danger: false,
                        run: std::rc::Rc::new(move |rem, cx| {
                            let p = crate::downloads_view::DeletePref { save: rem, delete_files: true };
                            let g = g_b.clone();
                            let open = open_b.clone();
                            cx.spawn(async move |cx| {
                                cx.background_executor()
                                    .spawn(async move {
                                        crate::downloads_view::save_delete_pref(p);
                                        stop_and_remove_gids_mode(&[g], true);
                                    })
                                    .await;
                                let _ = cx.update(|cx| {
                                    crate::status_center::cancel_op_by_id(cx, id);
                                    open.store(false, std::sync::atomic::Ordering::Release);
                                });
                            })
                            .detach();
                        }),
                    },
                    StandaloneChoiceBtn {
                        label: crate::t!("İptal"),
                        primary: false,
                        danger: false,
                        run: std::rc::Rc::new(move |_, _| open_c.store(false, std::sync::atomic::Ordering::Release)),
                    },
                ],
                on_cancel_win,
                cx,
            );
        } else {
            let msg = crate::t!("\"{name}\" şu anda indiriliyor. İndirme durdurulup listeden kaldırılsın mı?").replace("{name}", &name);
            let item = (gid, url_hint, name);
            let open_yes = cancel_prompt_open.clone();
            let open_c = cancel_prompt_open.clone();
            open_standalone_choice(
                crate::t!("Etkin indirme durdurulsun mu?"),
                msg,
                None,
                vec![
                    StandaloneChoiceBtn {
                        label: crate::t!("Durdur ve kaldır"),
                        primary: true,
                        danger: false,
                        run: std::rc::Rc::new(move |_, cx| {
                            let item = item.clone();
                            let open = open_yes.clone();
                            cx.spawn(async move |cx| {
                                cx.background_executor()
                                    .spawn(async move { stop_and_remove_http_gids_with_hints(&[item]) })
                                    .await;
                                let _ = cx.update(|cx| {
                                    crate::status_center::cancel_op_by_id(cx, id);
                                    open.store(false, std::sync::atomic::Ordering::Release);
                                });
                            })
                            .detach();
                        }),
                    },
                    StandaloneChoiceBtn {
                        label: crate::t!("İptal"),
                        primary: false,
                        danger: false,
                        run: std::rc::Rc::new(move |_, _| open_c.store(false, std::sync::atomic::Ordering::Release)),
                    },
                ],
                on_cancel_win,
                cx,
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A torrent whose files are there, whole or in part, asks room only for the rest (the question on hyperdownload's PR 48).
    #[test]
    fn a_torrents_files_on_the_disk_need_no_room() {
        let dir = std::env::temp_dir().join(format!("rf-torrent-there-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("Show").join("S1")).unwrap();
        std::fs::write(dir.join("Show").join("S1").join("a.mkv"), vec![1u8; 300_000]).unwrap();
        std::fs::write(dir.join("Show").join("b.mkv"), vec![1u8; 100_000]).unwrap();
        // the same name beside the torrent's folder is another file
        std::fs::write(dir.join("c.mkv"), vec![1u8; 100_000]).unwrap();
        let files = [("S1/a.mkv".to_string(), 300_000), ("b.mkv".to_string(), 400_000), ("c.mkv".to_string(), 100_000)];
        assert_eq!(torrent_bytes_there("Show", &files, &dir), [300_000, 100_000, 0]);
        assert_eq!(torrent_bytes_there("Other", &files, &dir), [0, 0, 0]);
        assert_eq!(torrent_bytes_in(&files, &dir.join("Show")), [300_000, 100_000, 0]);
        // a torrent of one file lies in the folder itself; a longer file counts for no more than the torrent's
        assert_eq!(torrent_bytes_there("c.mkv", &[("c.mkv".to_string(), 60_000)], &dir), [60_000]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stopping_a_download_leaves_an_older_file_of_its_name_alone() {
        let of = |status: &str, kind: &str, path: &str| finished_file(&json!({ "status": status, "hdKind": kind, "files": [{ "path": path }] }));
        assert_eq!(of("complete", "http", r"D:\a.zip"), Some(PathBuf::from(r"D:\a.zip")));
        for unfinished in ["paused", "active", "waiting", "error"] {
            assert_eq!(of(unfinished, "http", r"D:\a.zip"), None, "{unfinished}");
        }
        assert_eq!(of("complete", "torrent", r"D:\a.zip"), None);
        assert_eq!(of("complete", "http", ""), None);
    }

    #[test]
    fn a_torrent_gets_its_folder_once() {
        let opts = |root: &str, count| torrent_dir_options(Path::new(root), "Show", count);
        assert_eq!(opts(r"D:\TV\Show", 3), json!({ "dir": r"D:\TV" }), "hyperdownload adds the name");
        assert_eq!(opts(r"D:\TV\Mine", 3), json!({ "dir": r"D:\TV\Mine", "hd-own-folder": "false" }));
        assert_eq!(opts(r"D:\TV", 3), json!({ "dir": r"D:\TV", "hd-own-folder": "false" }));
        assert_eq!(opts(r"D:\TV\Show", 1), json!({ "dir": r"D:\TV\Show" }), "one file gets no folder");
    }

    #[test]
    fn a_busy_add_on_is_not_a_dead_one() {
        assert!(super::is_there(&Ok(json!({}))));
        assert!(super::is_there(&Err("timeout: global".into())));
        assert!(!super::is_there(&Err("io: Connection refused".into())));
        assert!(!super::is_there(&Err("Unauthorized".into())), "another program has the port now");
    }

    /// A download taken from the browser keeps its address, not its GID; a link or a torrent file keeps what it was started with.
    #[test]
    fn a_browsers_old_entry_does_not_hide_the_one_that_is_there() {
        let (old, new) = (PathBuf::from("/user/BraveSoftware/brave.exe"), PathBuf::from("/pc/BraveSoftware/brave.exe"));
        let there = |p: &std::path::Path| p.starts_with("/pc");
        assert_eq!(super::first_program([old.clone(), new.clone()], None, there), Some(new.clone()));
        assert_eq!(super::first_program([old.clone()], None, there), None);
        // `browser.exe` of another program is not Yandex Browser, and the next place is still looked at
        let yandex = PathBuf::from("/pc/Yandex/YandexBrowser/browser.exe");
        assert_eq!(super::first_program([PathBuf::from("/pc/Other/browser.exe"), yandex.clone()], Some("yandex"), there), Some(yandex));
    }

    #[test]
    fn a_download_from_the_browser_keeps_its_address_not_its_id() {
        let status = json!({ "files": [{ "uris": [{ "uri": "https://example.com/a/photo.jpg", "status": "used" }] }] });
        let follow = Source::Follow("0000000000000006".into());
        assert_eq!(history_source(&follow, "0000000000000006", &status), "https://example.com/a/photo.jpg");
        assert_eq!(history_source(&follow, "0000000000000006", &json!({ "hdKind": "torrent" })), "");
        let link = Source::Link("https://example.com/b.zip".into());
        assert_eq!(history_source(&link, "https://example.com/b.zip", &status), "https://example.com/b.zip");
    }

    /// The store's extension can only talk to the program when the manifest names its id: a manifest an older rustyfiles wrote
    /// (the unpacked id alone) is found wanting, one with every id is not.
    #[test]
    fn a_manifest_without_a_known_extension_id_is_written_again() {
        let old = json!({ "allowed_origins": ["chrome-extension://pbnficneolckhnkmpagjimjbhjahcepa/"] });
        assert!(!manifest_allows_all(&old));
        let all: Vec<String> = EXTENSION_IDS.iter().map(|id| format!("chrome-extension://{id}/")).collect();
        assert!(manifest_allows_all(&json!({ "allowed_origins": all })));
        assert!(!manifest_allows_all(&json!({})));
        assert!(EXTENSION_IDS.iter().all(|id| id.len() == 32 && id.bytes().all(|b| (b'a'..=b'p').contains(&b))), "an extension id is 32 letters a to p");
    }

    /// HyperDownload issue 1: the host file says the folder the settings HAVE, not the one a file read back a moment later had.
    #[test]
    fn the_host_file_names_the_folder_chosen_in_settings() {
        let data = Path::new("data-folder");
        let mut s = crate::settings::Settings::default();
        s.hd_downloads = "chosen-folder".into();
        let host = host_file(&s, data, Some(Path::new("rustyfiles.exe")));
        assert_eq!(host["downloads"], json!("chosen-folder"));
        assert_eq!(host["data"], json!("data-folder"));
        assert_eq!(host["rustyfiles"], json!("rustyfiles.exe"));
        // the add-on lets rustyfiles look at every download first, also when nothing is asked: a category may have its own folder
        s.hd_ask_folder = false;
        let host = host_file(&s, data, None);
        assert_eq!((&host["askFirst"], &host["opensLinks"]), (&json!(true), &json!(true)));
        // none chosen: Windows' Downloads folder (or the data folder where Windows names none), never an empty text
        s.hd_downloads = "  ".into();
        let host = host_file(&s, data, None);
        assert!(host["downloads"].as_str().is_some_and(|d| !d.trim().is_empty()));
        assert_ne!(host["downloads"], json!("chosen-folder"));
    }

    #[test]
    fn a_status_is_read_from_arias_strings() {
        let v = json!({ "status": "active", "totalLength": "1000", "completedLength": "250", "downloadSpeed": "50",
                        "files": [{ "path": "C:\\d\\a.zip" }], "errorMessage": "" });
        let s = seen(&v);
        assert_eq!((s.status.as_str(), s.total, s.done, s.speed), ("active", 1000, 250, 50));
        assert_eq!(s.path, Some(PathBuf::from("C:\\d\\a.zip")));
        assert_eq!(seen(&json!({ "files": [{ "path": "" }] })).path, None);
    }

    #[test]
    fn an_add_on_that_started_but_cannot_be_reached_says_so() {
        assert_eq!(not_reached(None), "hyperdownload did not start");
        let text = not_reached(Some("io: Connection refused"));
        assert!(text.contains("started, but") && text.contains("io: Connection refused"), "{text}");
    }

    #[test]
    fn a_busy_add_on_is_not_taken_for_a_dead_one() {
        assert!(super::is_there(&Ok(serde_json::json!({ "version": "1.37.0" }))));
        assert!(super::is_there(&Err(ureq::Error::Timeout(ureq::Timeout::Global).to_string())));
        assert!(!super::is_there(&Err(ureq::Error::ConnectionFailed.to_string())));
    }

    #[test]
    fn a_download_the_add_on_forgot_is_told_from_one_that_cannot_be_asked_about_now() {
        assert!(super::is_forgotten("no such download"));
        assert!(!super::is_forgotten(&ureq::Error::Timeout(ureq::Timeout::Global).to_string()));
        assert!(!super::is_forgotten(&ureq::Error::ConnectionFailed.to_string()));
    }

    #[test]
    fn base64_is_the_standard_one() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64(&[0xff, 0xfe, 0xfd]), "//79");
    }

    #[test]
    fn a_plain_browser_exe_counts_only_from_yandex_s_folder() {
        use std::path::Path;
        assert!(super::in_folder(Path::new(r"C:\Program Files\Yandex\YandexBrowser\Application\browser.exe"), Some("yandex")));
        assert!(super::in_folder(Path::new(r"C:\Users\a\AppData\Local\Yandex\YandexBrowser\Application\browser.exe"), Some("yandex")));
        assert!(!super::in_folder(Path::new(r"C:\Program Files\Other\browser.exe"), Some("yandex")), "another program called browser.exe");
        assert!(super::in_folder(Path::new(r"C:\Program Files\Google\Chrome\Application\chrome.exe"), None));
    }

    #[test]
    fn opera_gx_is_told_from_opera_by_its_folder() {
        use std::path::Path;
        assert_eq!(super::opera_name("Opera", Path::new(r"C:\Users\a\AppData\Local\Programs\Opera GX\opera.exe")), "Opera GX");
        assert_eq!(super::opera_name("Opera", Path::new(r"D:\Browsers\OperaGX\opera.exe")), "Opera GX");
        assert_eq!(super::opera_name("Opera", Path::new(r"C:\Users\a\AppData\Local\Programs\Opera\opera.exe")), "Opera");
        assert_eq!(super::opera_name("Vivaldi", Path::new(r"D:\Opera GX\vivaldi.exe")), "Vivaldi");
    }

    #[test]
    fn links_and_their_names() {
        assert!(is_link("https://example.com/a.zip"));
        assert!(is_link(" magnet:?xt=urn:btih:abc&dn=Big+Buck+Bunny "));
        assert!(!is_link("C:\\folder"));
        assert!(!is_link("https://a b"));
        assert_eq!(label_of("https://example.com/files/a%20b.zip?x=1"), "a b.zip");
        assert_eq!(label_of("magnet:?xt=urn:btih:abc&dn=Big+Buck+Bunny"), "Big Buck Bunny");
    }

    #[test]
    fn unfinished_downloads_are_found_by_the_list_and_the_state_beside_the_file() {
        let dir = std::env::temp_dir().join(format!("rf-hd-unfinished-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("torrent/session")).unwrap();
        let target = dir.join("game.zip");
        let list = |status: &str| std::fs::write(dir.join("jobs.json"), json!([{ "status": status, "target": target }]).to_string()).unwrap();
        assert!(!jobs_have_unfinished(&dir, false), "nothing there");
        list("paused");
        assert!(!jobs_have_unfinished(&dir, false), "no state file: nothing to go on from");
        std::fs::write(dir.join("game.zip.hdpart.json"), b"{}").unwrap();
        assert!(jobs_have_unfinished(&dir, false));
        list("complete");
        assert!(!jobs_have_unfinished(&dir, false), "a left-over state file does not start the add-on");

        std::fs::write(dir.join("torrent/session/session.json"), r#"{"torrents":{"0":{"info_hash":"abcd","is_paused":false}}}"#).unwrap();
        assert!(!jobs_have_unfinished(&dir, false), "torrents only with their switch on");
        assert!(jobs_have_unfinished(&dir, true));
        std::fs::write(dir.join("torrent/paused.json"), r#"["ABCD"]"#).unwrap();
        assert!(!jobs_have_unfinished(&dir, true), "a paused torrent does not start it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn limits_are_read_from_the_answer_and_from_the_file() {
        use super::{LIMITS, clock_text, limits_of, minutes_of};
        assert_eq!(limits_of(&json!({}), LIMITS), LIMITS);
        let rpc = json!({ "max-overall-download-limit": "2097152", "hd-slow-mode": "true", "hd-slow-schedule-start": "60", "max-concurrent-downloads": "3" });
        let file = json!({ "max-overall-download-limit": 2097152, "hd-slow-mode": true, "hd-slow-schedule-start": 60, "max-concurrent-downloads": 3 });
        let got = limits_of(&rpc, LIMITS);
        assert_eq!(got, limits_of(&file, LIMITS));
        assert_eq!((got.down, got.slow, got.from, got.at_once), (2048, true, 60, 3));
        // (less than one KB/s is a limit, not "none")
        assert_eq!(limits_of(&json!({ "max-overall-upload-limit": "500" }), LIMITS).up, 1);
        assert_eq!((minutes_of("09:05"), minutes_of("24:00"), minutes_of("9:60"), minutes_of("nine")), (Some(545), None, None, None));
        assert_eq!(clock_text(545), "09:05");
    }

    #[test]
    fn how_videos_are_watched_is_read_from_the_answer_and_from_the_file() {
        use super::{Watching, is_language, watching_of};
        assert_eq!(watching_of(&json!({}), Watching::default()), Watching::default());
        let rpc = json!({ "hd-player": "vlc", "hd-subtitle-language": "en", "hd-remember-position": "false", "hd-directlook": "true" });
        let file = json!({ "hd-player": "vlc", "hd-subtitle-language": "en", "hd-remember-position": false, "hd-directlook": true });
        let known = Watching { players: Some(vec![("vlc".into(), "VLC".into())]), ..Watching::default() };
        let got = watching_of(&rpc, known.clone());
        assert_eq!(got, watching_of(&file, known.clone()));
        assert_eq!((got.player.as_str(), got.language.as_str(), got.remember, got.passthrough, got.directlook), ("vlc", "en", false, false, true));
        assert_eq!(got.players, known.players);
        assert!(is_language("tr") && is_language("eng") && !is_language("t") && !is_language("1a") && !is_language("english"));
    }

    #[cfg(windows)]
    #[test]
    fn a_drop_gives_its_links_and_torrents_and_leaves_the_rest() {
        let dir = std::env::temp_dir().join(format!("rf-hd-drop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = |name: &str, text: &str| {
            let p = dir.join(name);
            std::fs::write(&p, text).unwrap();
            p
        };
        let paths = [
            file("Page.url", "[InternetShortcut]\r\nURL=https://example.com/a.zip\r\n"),
            file("Magnet.URL", "[InternetShortcut]\r\nURL=magnet:?xt=urn:btih:abc\r\n"),
            file("Mail.url", "[InternetShortcut]\r\nURL=mailto:a@example.com\r\n"),
            file("Film.torrent", "d4:infode"),
            file("photo.png", "x"),
            dir.join("gone.torrent"),
        ];
        let (torrents, links) = super::sort_dropped(&paths);
        assert_eq!(torrents, [dir.join("Film.torrent")]);
        assert_eq!(links, ["https://example.com/a.zip", "magnet:?xt=urn:btih:abc"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn each_of_several_links_goes_to_its_own_place() {
        let mut store = crate::hd_categories::Store::default_seeded();
        store.categories.iter_mut().find(|c| c.id == "videos").unwrap().folder = Some("V".into());
        let to = |url: &str, chosen: Option<&str>| super::place_of_link(&store, url, chosen.map(Path::new), Path::new("Down"));
        assert_eq!(to("https://a.example/film.mkv", None), (Some("videos".into()), "V".into()));
        assert_eq!(to("https://a.example/pack.zip", None), (Some("archives".into()), "Down".into()), "a category without a folder");
        assert_eq!(to("https://a.example/data.bin", None), (None, "Down".into()), "no category");
        assert_eq!(to("https://a.example/film.mkv", Some("Mine")), (Some("videos".into()), "Mine".into()), "the folder picked in the form");
    }

    #[test]
    fn link_lines_parse_bulk_and_optional_sha256() {
        let h = "a".repeat(64);
        let parsed = parse_link_lines(&format!("https://example.com/a.zip\n  https://example.com/b.iso sha256:{h}\n")).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0], ("https://example.com/a.zip".into(), None));
        assert_eq!(parsed[1], ("https://example.com/b.iso".into(), Some(h)));
        assert!(parse_link_lines("https://example.com/a.zip sha256:bad").is_err());
        assert!(parse_link_lines("   ").is_err());
    }

    #[test]
    fn duplicate_gid_blocks_only_active_links() {
        let list = vec![
            json!({ "gid": "0001", "status": "complete", "files": [{ "uris": [{ "uri": "https://example.com/done.zip" }] }] }),
            json!({ "gid": "0002", "status": "paused", "files": [{ "uris": [{ "uri": "https://example.com/paused.zip" }] }] }),
            json!({ "gid": "0003", "status": "active", "files": [{ "uris": [{ "uri": "https://example.com/live.zip" }] }] }),
        ];
        assert_eq!(find_duplicate_gid(&list, "https://example.com/live.zip").as_deref(), Some("0003"));
        assert_eq!(find_duplicate_gid(&list, "https://example.com/paused.zip"), None);
        assert_eq!(find_duplicate_gid(&list, "https://example.com/done.zip"), None);
    }

    #[cfg(windows)]
    #[test]
    fn recycle_bin_lookup_prefers_partial_file() {
        let mk = |name: &str, dir: &str| rf_win::recycle::RecycleItem {
            name: name.into(),
            parsing_path: String::new(),
            original_location: dir.into(),
            size: 0,
            deleted_ms: 0,
            is_dir: false,
        };
        let dl = Path::new(r"C:\Users\me\Downloads");
        let items = vec![
            mk("game.zip", r"C:\Users\me\Desktop"),
            mk("game.zip.hdpart", r"C:\Users\me\Downloads"),
            mk("game.zip", r"C:\Users\me\Downloads"),
        ];
        // With state file: prefers .hdpart in the matching folder.
        assert_eq!(find_in_recycle_bin(&items, "GAME.ZIP", dl, true, true), Some(1));
        // Without state file: skips dead .hdpart and matches exact file in the same folder.
        assert_eq!(find_in_recycle_bin(&items, "game.zip", dl, true, false), Some(2));
        // Different folder does not match.
        assert_eq!(find_in_recycle_bin(&items[..1], "game.zip", dl, true, true), None);
        assert_eq!(find_in_recycle_bin(&items, "other.zip", dl, true, true), None);
        // The resume data went to the bin with it: of the two, the one deleted with it.
        let mut binned = items.clone();
        binned.push(rf_win::recycle::RecycleItem { deleted_ms: 900, ..mk("game.zip.hdpart.json", r"C:\Users\me\Downloads") });
        binned.push(rf_win::recycle::RecycleItem { deleted_ms: 1, ..mk("game.zip.hdpart.json", r"C:/Users/me/Downloads/") });
        assert_eq!(find_in_recycle_bin(&binned, "game.zip", dl, true, false), Some(1));
        assert_eq!(find_in_recycle_bin(&binned, "game.zip", dl, false, false), Some(2), "a torrent has no such file");
        assert_eq!(super::resume_data_in_bin(&binned, &items[1]).unwrap().deleted_ms, 1);
        assert_eq!(super::target_of_part(&items[1]), Some(dl.join("game.zip")));
        assert_eq!(super::target_of_part(&items[2]), None);
    }

    #[test]
    fn torrent_info_name_parses_bencode_safely() {
        let b = b"d8:announce10:http://a/x4:infod6:lengthi123e4:name11:Ubuntu.24.0ee";
        assert_eq!(torrent_info_name(b).as_deref(), Some("Ubuntu.24.0"));
        assert_eq!(torrent_info_name(b"garbage"), None);
        let utf = b"d4:infod4:name5:plain10:name.utf-87:foo.mkvee";
        assert_eq!(torrent_info_name(utf).as_deref(), Some("foo.mkv"));
        let multi = b"d4:infod5:filesld6:lengthi10e4:pathl5:a.mkveed6:lengthi20e4:pathl5:b.mkveee4:name4:Showee";
        let (name, files) = torrent_file_list(multi).unwrap();
        assert_eq!(name, "Show");
        assert_eq!(files, vec![("a.mkv".to_string(), 10), ("b.mkv".to_string(), 20)]);
        let (sname, sfiles) = torrent_file_list(b).unwrap();
        assert_eq!(sname, "Ubuntu.24.0");
        assert_eq!(sfiles, vec![("Ubuntu.24.0".to_string(), 123)]);
        assert_eq!(torrent_file_list(b"garbage"), None);
    }

    #[cfg(windows)]
    #[test]
    fn the_folder_dialog_opens_with_the_category_that_fits() {
        use crate::hd_categories::{Category, Store};
        let docs = Category { id: "d".into(), folder: Some("C:/Docs".into()), extensions: vec!["pdf".into()], ..Default::default() };
        let site = Category { id: "s".into(), ..Default::default() };
        let mut store = Store { categories: vec![docs, site], ..Default::default() };
        let start = |store: &Store, name: &str, given: Option<&str>| {
            let (cat, _, dir) = super::save_dialog_start(store, name, Path::new("C:/In"), given.map(Into::into), None);
            (cat, dir)
        };
        assert_eq!(start(&store, "a.pdf", None), (Some("d".into()), PathBuf::from("C:/Docs")));
        // the site's category goes before the file type, and has no folder of its own
        assert_eq!(start(&store, "a.pdf", Some("s")), (Some("s".into()), PathBuf::from("C:/In")));
        assert_eq!(start(&store, "a.xyz", None), (None, PathBuf::from("C:/In")));
        store.last_category = Some("d".into());
        assert_eq!(start(&store, "a.xyz", None), (Some("d".into()), PathBuf::from("C:/Docs")));
    }

    #[test]
    fn an_unfinished_file_goes_to_the_bin_with_its_resume_data() {
        let p = |s: &str| PathBuf::from(s);
        assert_eq!(super::with_resume_data(vec![p("a.iso.hdpart"), p("b.txt")], |_| true), [p("a.iso.hdpart"), p("b.txt"), p("a.iso.hdpart.json")]);
        // chosen already, or not there
        assert_eq!(super::with_resume_data(vec![p("a.iso.hdpart"), p("a.iso.hdpart.json")], |_| true).len(), 2);
        assert_eq!(super::with_resume_data(vec![p("a.iso.hdpart")], |_| false).len(), 1);
    }

    #[test]
    fn a_download_about_to_start_keeps_the_program_open() {
        let gid = "test-starting";
        assert!(super::try_claim_asking(gid));
        let asked = super::AskGuard(gid.into());
        let starting = super::Starting::new();
        assert!(super::starting() >= 2);
        drop(starting);
        drop(asked);
        assert!(!super::is_asking(gid));
    }

    #[test]
    fn a_pasted_link_finds_its_category_by_site_then_by_file_type() {
        let mut store = crate::hd_categories::Store::default_seeded();
        let of = |s: &crate::hd_categories::Store, u: &str| super::category_of_link(s, u).map(|c| c.id.clone());
        assert_eq!(of(&store, "https://example.com/a/film.mkv?x=1").as_deref(), Some("videos"));
        assert_eq!(of(&store, "https://example.com/page"), None);
        assert_eq!(of(&store, "film.mkv"), None, "half a link is not one yet");
        let music = store.categories.iter_mut().find(|c| c.id == "music").unwrap();
        music.urls.push("example.com".into());
        assert_eq!(of(&store, "https://example.com/a/film.mkv").as_deref(), Some("music"), "the site comes before the file type");
    }

    #[test]
    fn a_restore_stays_on_the_bins_own_drive() {
        let at = |a: &str, b: &str| same_drive(Path::new(a), Path::new(b));
        assert!(at("C:/Users/me/a.zip", "c:/$Recycle.Bin/S-1/$RA.zip"));
        assert!(!at("D:/a.zip", "C:/$Recycle.Bin/S-1/$RA.zip"));
        assert!(!at("C:/Users/../Windows/a.dll", "C:/$Recycle.Bin/S-1/$RA.dll"));
        assert!(!at("//server/share/a.zip", "//server/share/$RA.zip"));
    }

    #[test]
    fn a_torrent_of_one_file_does_not_write_into_another_file_of_that_name() {
        let dir = std::env::temp_dir().join(format!("rf-hd-one-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(folder_for_one_file(&dir, "film.mkv"), dir);
        std::fs::write(dir.join("film.mkv"), b"mine").unwrap();
        assert_eq!(folder_for_one_file(&dir, "film.mkv"), dir.join("film (1)"));
        std::fs::create_dir(dir.join("film (1)")).unwrap();
        assert_eq!(folder_for_one_file(&dir, "film.mkv"), dir.join("film (2)"));
        // the file to replace is not the one in the way: nothing is touched
        recycle_replaced(Some(dir.join("other.mkv")), &dir, "film.mkv");
        assert_eq!(std::fs::read(dir.join("film.mkv")).unwrap(), b"mine");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn follow_guard_deduplicates_active_gid_and_releases_on_drop() {
        let gid = "test-follow-dedup-0001";
        assert!(!is_following(gid));
        let mut g1 = FollowGuard(None);
        assert!(g1.claim(gid));
        assert!(is_following(gid));
        let mut g2 = FollowGuard(None);
        assert!(!g2.claim(gid), "second card must not claim the same active GID");
        drop(g1);
        assert!(!is_following(gid), "releasing guard frees GID for future tracking");
        assert!(g2.claim(gid));
    }

    #[test]
    fn existing_file_conflict_detects_regular_files_only() {
        let dir = std::env::temp_dir().join(format!("rf-hd-exist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(existing_file_conflict(&dir, "movie.mkv"), None);
        std::fs::write(dir.join("movie.mkv"), b"data").unwrap();
        assert_eq!(existing_file_conflict(&dir, "movie.mkv"), Some(dir.join("movie.mkv")));
        assert_eq!(existing_file_conflict(&dir, "movie.mkv.hdpart"), None);
        assert_eq!(existing_file_conflict(&dir, "magnet"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_torrent_place_handles_partial_wrapped_subfolder_and_flat_root() {
        let tmp = std::env::temp_dir().join(format!("rf-hd-place-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let downloads = tmp.join("Downloads");
        let sub = downloads.join("MyPack");
        let wrapped = downloads.join("WrappedShow");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&wrapped).unwrap();
        let ep1 = downloads.join("ep01.mkv");
        let ep2 = downloads.join("ep02.mkv");
        std::fs::write(&ep1, b"x").unwrap();
        std::fs::write(&ep2, b"x").unwrap();
        let sub_a = sub.join("a.mkv");
        let sub_b = sub.join("b.mkv");
        std::fs::write(&sub_a, b"x").unwrap();
        std::fs::write(&sub_b, b"x").unwrap();
        std::fs::write(wrapped.join("w1.mkv"), b"x").unwrap();
        std::fs::write(wrapped.join("w2.mkv"), b"x").unwrap();
        let roots = vec![downloads.clone()];

        // (a) Single selected file in multi-file flat torrent resolves to that exact file
        let v_partial = json!({
            "dir": downloads.display().to_string(),
            "bittorrent": { "info": { "name": "Naruto Pack" } },
            "files": [
                { "path": "ep01.mkv", "selected": "true" },
                { "path": "ep02.mkv", "selected": "false" }
            ]
        });
        assert_eq!(resolve_torrent_place(&v_partial, None, &roots), Some((ep1.clone(), "ep01.mkv".to_string())));

        // (b) Multi-file torrent inside a dedicated subfolder resolves to that subfolder
        let v_sub = json!({
            "dir": sub.display().to_string(),
            "bittorrent": { "info": { "name": "MyPack" } },
            "files": [
                { "path": "a.mkv", "selected": "true" },
                { "path": "b.mkv", "selected": "true" }
            ]
        });
        assert_eq!(resolve_torrent_place(&v_sub, None, &roots), Some((sub.clone(), "MyPack".to_string())));

        // (c) Multi-file torrent with wrapping root folder resolves to that folder
        let v_wrap = json!({
            "dir": downloads.display().to_string(),
            "bittorrent": { "info": { "name": "WrappedShow" } },
            "files": [
                { "path": "WrappedShow/w1.mkv", "selected": "true" },
                { "path": "WrappedShow/w2.mkv", "selected": "true" }
            ]
        });
        assert_eq!(resolve_torrent_place(&v_wrap, None, &roots), Some((wrapped.clone(), "WrappedShow".to_string())));

        // (d) Flat multi-file torrent directly in Downloads root must NOT return Downloads itself
        let v_flat = json!({
            "dir": downloads.display().to_string(),
            "bittorrent": { "info": { "name": "FlatPack" } },
            "files": [
                { "path": "ep01.mkv", "selected": "true" },
                { "path": "ep02.mkv", "selected": "true" }
            ]
        });
        let flat_res = resolve_torrent_place(&v_flat, None, &roots).unwrap();
        assert_ne!(flat_res.0, downloads);
        assert_eq!(flat_res.0, ep1);
        assert_eq!(flat_res.1, "FlatPack");

        // (e) A folder of another name is the torrent's while nothing else lies in it: the user's own folder is never moved along
        let named = tmp.join("Named");
        std::fs::create_dir_all(&named).unwrap();
        std::fs::write(named.join("ep01.mkv"), b"x").unwrap();
        std::fs::write(named.join("ep02.mkv"), b"x").unwrap();
        let mut v_named = v_flat.clone();
        v_named["dir"] = json!(named.display().to_string());
        assert_eq!(resolve_torrent_place(&v_named, None, &roots).unwrap().0, named);
        std::fs::write(named.join("my thesis.docx"), b"x").unwrap();
        assert_eq!(resolve_torrent_place(&v_named, None, &roots).unwrap().0, named.join("ep01.mkv"));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}

/// Manual, end to end: the add-on installed from a zip (`HD_TEST_ZIP`, a zip with hyperdownload.exe), started by `connect`, a file
/// downloaded from a server of the test's own through the JSON-RPC, then the add-on asked to end.
/// Note: `aria2.addUri` blocks loopback addresses by default for SSRF protection, so point at a non-loopback test server to run.
/// `HD_TEST_ZIP=<zip> cargo test -p rf-app --lib hyperdownload::e2e -- --ignored --nocapture`
#[cfg(test)]
mod e2e {
    use super::*;
    use std::io::{BufRead, BufReader, Write};

    #[test]
    #[ignore]
    fn a_link_is_downloaded_through_the_installed_add_on() {
        let zip = PathBuf::from(std::env::var("HD_TEST_ZIP").expect("HD_TEST_ZIP"));
        let tmp = std::env::temp_dir().join(format!("rf-hd-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("out")).unwrap();
        unsafe { std::env::set_var("RUSTYFILES_CONFIG_DIR", tmp.join("cfg")) };
        // the add-on, installed as the Add-ons page does it
        use sha2::Digest;
        let sha: String = sha2::Sha256::digest(std::fs::read(&zip).unwrap()).iter().map(|b| format!("{b:02x}")).collect();
        let mut info = crate::addons::AddonInfo { id: ID.into(), name: "hyperdownload".into(), version: "0.1.0".into(), license: "MIT".into(), source: String::new(), extension: None, files: Default::default(), experimental: false, by: None, author: None, icon: None, summary: None, description: None, usage: None, locales: Default::default(), screenshots: Vec::new(), uninstall: None };
        info.files.insert(crate::addons::arch().into(), crate::addons::FileRef { url: zip.display().to_string(), sha256: sha, size: 0 });
        crate::addons::install(&info, &|_, _| {}, &|| false).unwrap();
        // a server: 3 MB with ranges
        let body: Vec<u8> = (0..3_000_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let served = std::sync::Arc::new(body.clone());
        std::thread::spawn(move || {
            for c in listener.incoming().flatten() {
                let b = served.clone();
                std::thread::spawn(move || {
                    let mut r = BufReader::new(c.try_clone().unwrap());
                    let (mut range, mut line) = (None, String::new());
                    loop {
                        line.clear();
                        if r.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                            break;
                        }
                        if let Some(v) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
                            let (a, z) = v.trim().split_once('-').unwrap();
                            range = Some((a.parse::<usize>().unwrap(), z.parse::<usize>().ok()));
                        }
                    }
                    let mut c = c;
                    let n = b.len();
                    let (a, z) = range.map_or((0, n - 1), |(a, z)| (a, z.unwrap_or(n - 1).min(n - 1)));
                    let head = if range.is_some() {
                        format!("HTTP/1.1 206 P\r\nContent-Length: {}\r\nContent-Range: bytes {a}-{z}/{n}\r\nConnection: close\r\n\r\n", z + 1 - a)
                    } else {
                        format!("HTTP/1.1 200 OK\r\nContent-Length: {n}\r\nConnection: close\r\n\r\n")
                    };
                    let _ = c.write_all(head.as_bytes());
                    let _ = c.write_all(&b[a..=z]);
                });
            }
        });
        let started = Instant::now();
        let rpc = connect().unwrap_or_else(|e| panic!("{e:?}"));
        eprintln!("the add-on answered after {:?}", started.elapsed());
        let gid = rpc.call("aria2.addUri", vec![json!([format!("http://127.0.0.1:{port}/e2e.bin")]), json!({ "dir": tmp.join("out").display().to_string() })]).unwrap();
        let mut last = Seen::default();
        for _ in 0..200 {
            std::thread::sleep(Duration::from_millis(100));
            last = seen(&rpc.call("aria2.tellStatus", vec![gid.clone()]).unwrap());
            if last.status == "complete" || last.status == "error" {
                break;
            }
        }
        assert_eq!(last.status, "complete", "{last:?}");
        assert_eq!(std::fs::read(tmp.join("out").join("e2e.bin")).unwrap(), body);
        // a second connect finds the running one
        assert!(connect().is_ok());
        let _ = rpc.call("aria2.shutdown", vec![]);
        std::thread::sleep(Duration::from_millis(800));
        unsafe { std::env::remove_var("RUSTYFILES_CONFIG_DIR") };
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
