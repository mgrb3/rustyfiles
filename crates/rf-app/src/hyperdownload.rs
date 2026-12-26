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
/// Dedicated Windows AppUserModelID for HyperDownload toast notifications (shows "HyperDownload" + icon instead of "Unknown app").
pub const HD_APP_ID: &str = "GelenMedya.HyperDownload";

/// The browser extension's ids: while it is loaded unpacked (from the key in its manifest), and as the Chrome Web Store's item
/// (made 2026-12-05; the store signs it with a key of its own, which gives it another id). The host talks to these only.
const EXTENSION_IDS: &[&str] = &["pbnficneolckhnkmpagjimjbhjahcepa", "leelanjmdoobhhnljlciednenkgkbjjd"];
const HOST_NAME: &str = "com.gelenmedya.hyperdownload";

/// Where the browsers look for native messaging hosts (current user only).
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
    register_host_with(&crate::settings::Settings::load())
}

/// What `host.json` says: the add-on's data folder, the folder downloads go to (`settings`' own, else Windows' Downloads) and
/// the rustyfiles that shows them.
fn host_file(settings: &crate::settings::Settings, data: &Path, me: Option<&Path>) -> Value {
    let downloads = download_folder(settings).unwrap_or_else(|| data.to_path_buf());
    json!({
        "data": data,
        "downloads": downloads,
        "rustyfiles": me,
        "askFolder": settings.hd_ask_folder,
        "existingFile": settings.hd_existing_file,
        "recycleBinAction": settings.hd_recycle_bin_action,
        "bringToFront": settings.hd_bring_to_front,
        "notify": settings.hd_notify_enabled,
        "notifySound": settings.hd_notify_sound,
        "notifyOnlyBackground": settings.hd_notify_only_background,
    })
}

pub const TOAST_ARG_PREFIX: &str = "--hd-toast=";
pub const TOAST_IPC_PREFIX: &str = "hd-toast:";

#[cfg(windows)]
fn foreground_is_downloads_window() -> bool {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetForegroundWindow() -> isize;
        fn GetWindowThreadProcessId(hwnd: isize, pid: *mut u32) -> u32;
        fn GetWindowTextW(hwnd: isize, buf: *mut u16, max_count: i32) -> i32;
    }
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd == 0 {
            return false;
        }
        let mut fg_pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut fg_pid);
        if fg_pid == 0 {
            return false;
        }
        let is_rf = if fg_pid == std::process::id() {
            true
        } else {
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
                fn QueryFullProcessImageNameW(proc: *mut std::ffi::c_void, flags: u32, buf: *mut u16, len: *mut u32) -> i32;
                fn CloseHandle(h: *mut std::ffi::c_void) -> i32;
            }
            let h = OpenProcess(0x1000, 0, fg_pid);
            if h.is_null() {
                false
            } else {
                let mut buf = [0u16; 260];
                let mut len = buf.len() as u32;
                let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len);
                CloseHandle(h);
                ok != 0 && String::from_utf16_lossy(&buf[..len as usize]).to_ascii_lowercase().ends_with("\\rustyfiles.exe")
            }
        };
        if !is_rf {
            return false;
        }
        // Only suppress notifications when the actual HyperDownload / Downloads window is focused —
        // NOT when RustyFiles is acting as the Windows Shell (taskbar/desktop) or showing a normal folder.
        let mut title = [0u16; 256];
        let n = GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32);
        if n <= 0 {
            return false;
        }
        let text = String::from_utf16_lossy(&title[..n as usize]).to_ascii_lowercase();
        text.contains("hyperdownload") || text.contains("downloads") || text.contains("indirilenler")
    }
}

#[cfg(windows)]
fn play_notification_sound() {
    #[link(name = "winmm")]
    unsafe extern "system" {
        fn PlaySoundW(sound: *const u16, hmod: isize, flags: u32) -> i32;
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn MessageBeep(kind: u32) -> i32;
    }
    const SND_ALIAS: u32 = 0x0001_0000;
    const SND_ASYNC: u32 = 0x0001;
    const SND_NODEFAULT: u32 = 0x0002;
    const MB_ICONASTERISK: u32 = 0x40;
    let alias: Vec<u16> = "Notification.Default".encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: NUL-terminated UTF-16 string valid for the call; SND_ASYNC plays without blocking.
    let ok = unsafe { PlaySoundW(alias.as_ptr(), 0, SND_ALIAS | SND_ASYNC | SND_NODEFAULT) };
    if ok == 0 {
        unsafe {
            let _ = MessageBeep(MB_ICONASTERISK);
        }
    }
}

#[cfg(not(windows))]
fn foreground_is_downloads_window() -> bool {
    false
}

fn base64url_decode(s: &str) -> Option<Vec<u8>> {
    let val = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'-' => Some(62),
            b'_' => Some(63),
            _ => None,
        }
    };
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    let mut acc: u32 = 0;
    let mut bits: u8 = 0;
    for &b in bytes {
        if b == b'=' {
            break;
        }
        acc = (acc << 6) | u32::from(val(b)?);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1u32 << bits) - 1;
        }
    }
    Some(out)
}

#[cfg(windows)]
fn validate_toast_local_path(raw: &str) -> Option<PathBuf> {
    if raw.is_empty() || raw != raw.trim() || raw.starts_with('"') || raw.ends_with('"') || raw.chars().any(char::is_control) {
        return None;
    }
    let norm = raw.replace('/', "\\");
    if norm.starts_with(r"\\") || norm.starts_with(r"\??\") {
        return None;
    }
    let bytes = norm.as_bytes();
    if bytes.len() < 3 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' || bytes[2] != b'\\' {
        return None;
    }
    let path = PathBuf::from(raw);
    if path.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return None;
    }
    Some(path)
}

#[cfg(windows)]
fn handle_toast_activation(act: &str) {
    if let Some(p) = act.strip_prefix("folder:").filter(|s| !s.is_empty()) {
        // Strictly validate local drive-letter paths (rejecting leading spaces, quotes, UNC/device prefixes, and `..`).
        let Some(path) = validate_toast_local_path(p) else { return };
        if path.is_dir() {
            if let Ok(me) = std::env::current_exe() {
                if std::process::Command::new(me).arg(&path).spawn().is_ok() {
                    return;
                }
            }
            let _ = rf_win::shell::open(&path);
            return;
        }
        if let Ok(me) = std::env::current_exe() {
            if std::process::Command::new(me).arg("--select").arg(&path).spawn().is_ok() {
                return;
            }
        }
        if let Some(parent) = path.parent() {
            let _ = rf_win::shell::open(parent);
        }
    } else if let Some(p) = act.strip_prefix("file:").filter(|s| !s.is_empty()) {
        let Some(path) = validate_toast_local_path(p) else { return };
        let key = norm_root_key(&path);
        let in_history = crate::hd_history::load().iter().any(|e| norm_root_key(&e.path) == key);
        if path.is_file() && in_history {
            let _ = rf_win::shell::open(&path);
        } else if let Ok(me) = std::env::current_exe() {
            let _ = std::process::Command::new(me).arg("--select").arg(&path).spawn();
        }
    } else if let Some(g) = act.strip_prefix("pause:").filter(|s| !s.is_empty()) {
        if let Some(r) = running() {
            let _ = r.call("aria2.pause", vec![json!(g)]);
        }
    } else if act.starts_with("open:") {
        if let Ok(me) = std::env::current_exe() {
            let _ = std::process::Command::new(me).arg(crate::downloads_view::LAUNCH_ARG).spawn();
        }
    }
}

#[cfg(windows)]
fn hd_icon_png() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(exe) = crate::addons::program(ID) {
        if let Some(parent) = exe.parent() {
            candidates.push(parent.join("extension").join("icons").join("128.png"));
            if let Some(gp) = parent.parent() {
                candidates.push(gp.join("extension").join("icons").join("128.png"));
            }
        }
    }
    if let Some(local) = dirs::data_local_dir() {
        candidates.push(local.join("rustyfiles-addons").join("hyperdownload").join("extension").join("icons").join("128.png"));
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// Wraps a PNG (128×128) in a valid 22-byte single-entry ICO container so Start menu shortcuts and AUMID display it cleanly.
#[cfg(windows)]
fn ensure_hd_ico(png_path: &Path) -> Option<PathBuf> {
    let ico_path = dirs::data_local_dir()?.join("rustyfiles-addons").join("hyperdownload").join("hyperdownload.ico");
    let png = std::fs::read(png_path).ok()?;
    if png.len() < 24 || &png[..8] != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let expected_len = 22usize.saturating_add(png.len());
    let fresh = std::fs::read(&ico_path).ok().is_some_and(|cur| cur.len() == expected_len && cur.len() > 22 && cur[22..] == png[..]);
    if fresh {
        return Some(ico_path);
    }
    let mut buf = Vec::with_capacity(expected_len);
    // ICONDIR (6 bytes): reserved=0, type=1 (ICO), count=1
    buf.extend_from_slice(&[0, 0, 1, 0, 1, 0]);
    // ICONDIRENTRY (16 bytes): 128x128, 0 colors, reserved=0, planes=1, bpp=32, size, offset=22
    buf.extend_from_slice(&[128, 128, 0, 0, 1, 0, 32, 0]);
    buf.extend_from_slice(&(png.len() as u32).to_le_bytes());
    buf.extend_from_slice(&22u32.to_le_bytes());
    buf.extend_from_slice(&png);
    if let Some(parent) = ico_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = write_atomic(&ico_path, &buf);
    ico_path.is_file().then_some(ico_path)
}

#[cfg(windows)]
fn file_uri_of(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    let s = s.trim_start_matches('/');
    let mut out = String::with_capacity(s.len() + 8);
    out.push_str("file:///");
    for ch in s.chars() {
        match ch {
            ' ' => out.push_str("%20"),
            '%' => out.push_str("%25"),
            '#' => out.push_str("%23"),
            '?' => out.push_str("%3F"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(windows)]
fn ensure_toast_aumid() {
    static DONE: std::sync::Once = std::sync::Once::new();
    DONE.call_once(|| {
        let png = hd_icon_png();
        let ico = png.as_deref().and_then(ensure_hd_ico);
        let icon_for_reg = ico.as_deref().or(png.as_deref());
        if let Ok(k) = windows_registry::CURRENT_USER.create(format!(r"Software\Classes\AppUserModelId\{HD_APP_ID}")) {
            let _ = k.set_string("DisplayName", "HyperDownload");
            let _ = k.set_string("IconBackgroundColor", "0");
            let _ = k.set_u32("ShowInSettings", 1);
            if let Some(ic) = icon_for_reg {
                let _ = k.set_string("IconUri", ic.to_string_lossy().as_ref());
            }
        }
        // Windows requires a Start menu .lnk carrying the AppUserModelID for desktop toasts to display
        // the app's proper name and icon instead of "Unknown app".
        if let (Some(programs), Ok(me)) = (dirs::data_dir().map(|d| d.join(r"Microsoft\Windows\Start Menu\Programs")), std::env::current_exe()) {
            let lnk = programs.join("HyperDownload.lnk");
            let need = match rf_win::shortcut::resolve(&lnk) {
                Ok(info) => {
                    let target_same = info.target.to_string_lossy().eq_ignore_ascii_case(&me.to_string_lossy());
                    let icon_same = match icon_for_reg {
                        Some(ic) => info.icon.eq_ignore_ascii_case(&ic.to_string_lossy()),
                        None => true,
                    };
                    !target_same || !icon_same || info.args != crate::downloads_view::LAUNCH_ARG
                }
                Err(_) => true,
            };
            if need {
                let _ = rf_win::shortcut::create_with_aumid(&lnk, &me, crate::downloads_view::LAUNCH_ARG, icon_for_reg, HD_APP_ID);
            }
        }
    });
}

#[cfg(windows)]
fn post_toast_from_b64(b64: &str, in_process: bool) {
    if b64.len() > 8192 {
        return;
    }
    ensure_toast_aumid();
    let Some(bytes) = base64url_decode(b64) else { return };
    let Ok(v) = serde_json::from_slice::<Value>(&bytes) else { return };
    let only_bg = v.get("onlyBackground").and_then(Value::as_bool).unwrap_or(true);
    if only_bg && foreground_is_downloads_window() {
        return;
    }
    let tag = v.get("tag").and_then(Value::as_str).unwrap_or("hd");
    let kind = v.get("kind").and_then(Value::as_str).unwrap_or("start");
    let fallback_title = v.get("title").and_then(Value::as_str).unwrap_or("HyperDownload");
    let title = match kind {
        "done" => crate::t!("İndirme tamamlandı"),
        "fail" => crate::t!("İndirme başarısız"),
        "resumed" => crate::t!("İndirme sürdürüldü"),
        "start" => crate::t!("İndirme başladı"),
        "left" => crate::t!("Tarayıcıya bırakıldı"),
        _ => fallback_title,
    };
    let body = v.get("body").and_then(Value::as_str).unwrap_or("");
    let gid = v.get("gid").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    let path = v
        .get("path")
        .and_then(Value::as_str)
        .filter(|s| validate_toast_local_path(s).is_some())
        .map(str::to_string)
        .or_else(|| {
            if matches!(kind, "done" | "start" | "resumed") {
                download_folder(&crate::settings::Settings::load()).map(|d| d.to_string_lossy().into_owned())
            } else {
                None
            }
        });
    let silent = !v.get("sound").and_then(Value::as_bool).unwrap_or(false);
    let app_logo = hd_icon_png().map(|p| file_uri_of(&p));
    let mut buttons = Vec::new();
    let launch = match (kind, &path, &gid) {
        ("done", Some(p), _) => {
            buttons.push(rf_win::toast_post::Button { label: crate::t!("Klasörde göster").into(), argument: format!("folder:{p}") });
            if Path::new(p).is_file() {
                buttons.push(rf_win::toast_post::Button { label: crate::t!("Dosyayı aç").into(), argument: format!("file:{p}") });
            }
            format!("folder:{p}")
        }
        ("fail", _, Some(g)) => {
            buttons.push(rf_win::toast_post::Button { label: crate::t!("HyperDownload'u aç").into(), argument: format!("open:{g}") });
            format!("open:{g}")
        }
        ("left", _, _) => "open:".into(),
        (_, Some(p), Some(g)) => {
            buttons.push(rf_win::toast_post::Button { label: crate::t!("Klasörü aç").into(), argument: format!("folder:{p}") });
            buttons.push(rf_win::toast_post::Button { label: crate::t!("HyperDownload'u aç").into(), argument: format!("open:{g}") });
            buttons.push(rf_win::toast_post::Button { label: crate::t!("Duraklat").into(), argument: format!("pause:{g}") });
            format!("open:{g}")
        }
        (_, _, Some(g)) => {
            buttons.push(rf_win::toast_post::Button { label: crate::t!("HyperDownload'u aç").into(), argument: format!("open:{g}") });
            buttons.push(rf_win::toast_post::Button { label: crate::t!("Duraklat").into(), argument: format!("pause:{g}") });
            format!("open:{g}")
        }
        _ => "open:".into(),
    };
    let lines = [body];
    let toast = rf_win::toast_post::Toast { tag, title, lines: &lines, launch: &launch, buttons: &buttons, stays: false };
    if in_process {
        let res = rf_win::toast_post::show_with_options(
            HD_APP_ID,
            &toast,
            silent,
            app_logo.as_deref(),
            |act| handle_toast_activation(&act),
            None,
        );
        if let Err(e) = res {
            log::warn!("HyperDownload toast failed for {HD_APP_ID}: {e}; falling back to main app id");
            let fallback_id = crate::installer::APP_ID;
            if let Err(e2) = rf_win::toast_post::show_with_options(
                fallback_id,
                &toast,
                silent,
                app_logo.as_deref(),
                |act| handle_toast_activation(&act),
                None,
            ) {
                log::warn!("HyperDownload fallback toast failed for {fallback_id}: {e2}");
            }
        }
        if !silent {
            play_notification_sound();
        }
    } else {
        let (act_tx, act_rx) = std::sync::mpsc::channel::<String>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let done_tx_act = done_tx.clone();
        let show_with = |app_id: &str| {
            let act_tx = act_tx.clone();
            let done_tx_act = done_tx_act.clone();
            let done_tx = done_tx.clone();
            rf_win::toast_post::show_with_options(
                app_id,
                &toast,
                silent,
                app_logo.as_deref(),
                move |act| {
                    let _ = act_tx.send(act);
                    let _ = done_tx_act.send(());
                },
                Some(Box::new(move || {
                    let _ = done_tx.send(());
                })),
            )
        };
        let shown = match show_with(HD_APP_ID) {
            Ok(()) => true,
            Err(e) => {
                log::warn!("HyperDownload toast failed for {HD_APP_ID}: {e}; falling back to main app id");
                let fallback_id = crate::installer::APP_ID;
                match show_with(fallback_id) {
                    Ok(()) => true,
                    Err(e2) => {
                        log::warn!("HyperDownload fallback toast failed for {fallback_id}: {e2}");
                        false
                    }
                }
            }
        };
        if !silent {
            play_notification_sound();
        }
        if shown {
            // Exit immediately when the user clicks or dismisses the toast, with a 60 s safety cap.
            let _ = done_rx.recv_timeout(Duration::from_secs(60));
            if let Ok(act) = act_rx.try_recv() {
                handle_toast_activation(&act);
            }
        }
    }
}

/// Handles a toast forwarded over the single-instance IPC pipe while rustyfiles is already running.
#[cfg(windows)]
pub fn handle_toast_ipc(b64: &str, cx: &mut gpui::App) {
    let payload = b64.to_string();
    cx.background_executor()
        .spawn(async move { post_toast_from_b64(&payload, true) })
        .detach();
}

#[cfg(not(windows))]
pub fn handle_toast_ipc(_b64: &str, _cx: &mut gpui::App) {}

/// One-shot handler for `rustyfiles.exe --hd-toast=<b64-json>` started by HyperDownload's native host so
/// native Windows toasts work even when rustyfiles itself is closed (reusing rustyfiles' registered AppUserModelID).
/// When rustyfiles is already running, forwards the toast over IPC so no extra process lingers.
#[cfg(windows)]
pub fn handle_toast_arg(arg: &str) -> bool {
    let Some(b64) = arg.strip_prefix(TOAST_ARG_PREFIX) else { return false };
    if b64.len() > 8192 {
        return true;
    }
    if rf_win::handover::try_send_followup(&format!("{TOAST_IPC_PREFIX}{b64}")) {
        return true;
    }
    crate::i18n::set(crate::settings::Settings::load().language);
    post_toast_from_b64(b64, false);
    true
}

#[cfg(not(windows))]
pub fn handle_toast_arg(arg: &str) -> bool {
    arg.starts_with(TOAST_ARG_PREFIX)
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
        Unavailable::NotInstalled => "HyperDownload is not installed".to_string(),
        Unavailable::NoAnswer(m) => m,
    })?;
    rpc.call("hd.setProxy", vec![cfg]).map(|_| ())
}

/// Tests `cfg` through HyperDownload's HTTP/SOCKS5 engine. Returns `(http_status, elapsed_ms, effective_proxy)`.
pub fn proxy_test(cfg: Value) -> Result<(u16, u64, String), String> {
    let rpc = connect().map_err(|e| match e {
        Unavailable::NotInstalled => "HyperDownload is not installed".to_string(),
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
/// Writes `host.json` beside HyperDownload's executable without spawning `--register` (fast, safe for frequent settings toggles).
pub fn write_host_config(settings: &crate::settings::Settings) {
    let (Some(exe), Some(data)) = (crate::addons::program(ID), data_dir()) else { return };
    let Some(dir) = exe.parent() else { return };
    let me = std::env::current_exe().ok().map(|e| rf_win::package::launch_path(&e));
    let host = host_file(settings, &data, me.as_deref());
    let host_bytes = serde_json::to_vec_pretty(&host).unwrap_or_default();
    write_atomic(&dir.join("host.json"), &host_bytes);
}

pub fn register_host_with(settings: &crate::settings::Settings) {
    #[cfg(windows)]
    ensure_toast_aumid();
    let Some(exe) = crate::addons::program(ID) else { return };
    let Some(dir) = exe.parent() else { return };
    write_host_config(settings);
    let origins: Vec<String> = EXTENSION_IDS.iter().map(|id| format!("chrome-extension://{id}/")).collect();
    let manifest = json!({ "name": HOST_NAME, "description": "HyperDownload, the download manager of rustyfiles", "path": exe, "type": "stdio", "allowed_origins": origins });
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
            // (a few registry writes and one small file: done long before this; kill if stuck so it never lingers)
            let until = Instant::now() + Duration::from_secs(3);
            while Instant::now() < until && matches!(child.try_wait(), Ok(None)) {
                std::thread::sleep(Duration::from_millis(30));
            }
            if matches!(child.try_wait(), Ok(None)) {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
    if !write_atomic(&manifest_path, &serde_json::to_vec_pretty(&manifest).unwrap_or_default()) || test_copy {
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
    let current = std::fs::read(dir.join("native-host.json")).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    if !current.is_some_and(|m| manifest_allows_all(&m)) {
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
    const KNOWN: [(&str, &str, Option<&str>); 6] = [
        ("Chrome", "chrome.exe", None),
        ("Edge", "msedge.exe", None),
        ("Brave", "brave.exe", None),
        ("Yandex Browser", "browser.exe", Some("yandex")),
        ("Vivaldi", "vivaldi.exe", None),
        ("Opera", "opera.exe", None),
    ];
    KNOWN
        .iter()
        .filter_map(|&(name, exe, folder)| app_path(exe).filter(|p| in_folder(p, folder)).map(|exe| Browser { name: opera_name(name, &exe), exe }))
        .collect()
}

/// Opera GX is `opera.exe` too, and Windows keeps one entry for the name: the one installed last. Its folder tells which. Pure.
fn opera_name(name: &'static str, exe: &Path) -> &'static str {
    if name == "Opera" && (in_folder(exe, Some("opera gx")) || in_folder(exe, Some("operagx"))) { "Opera GX" } else { name }
}

/// Whether a program's path has a folder named like `folder` (any case), or `folder` is none. Pure.
fn in_folder(path: &Path, folder: Option<&str>) -> bool {
    folder.is_none_or(|f| path.components().any(|c| c.as_os_str().to_string_lossy().to_lowercase().starts_with(f)))
}

/// A program's path from Windows' "App Paths" (the user's entry first, then the machine's), when the file is there.
#[cfg(windows)]
fn app_path(exe: &str) -> Option<PathBuf> {
    let key = format!(r"Software\Microsoft\Windows\CurrentVersion\App Paths\{exe}");
    [windows_registry::CURRENT_USER, windows_registry::LOCAL_MACHINE]
        .iter()
        .find_map(|root| root.open(&key).ok()?.get_string("").ok())
        .map(|p| PathBuf::from(p.trim().trim_matches('"')))
        .filter(|p| p.is_file())
}

#[cfg(not(windows))]
fn app_path(_exe: &str) -> Option<PathBuf> {
    None
}

/// Brings an existing main window to the front, opening a new one in front when none is open (e.g. closed to background).
fn ensure_main_window_in_front(cx: &mut gpui::App) {
    if !crate::workspace::bring_forward_open_window(cx) {
        let _ = crate::open_main_window_in_front(None, cx);
    }
}

/// Returns the current foreground window HWND if it belongs to another process (e.g. the user's browser), or `0`.
#[cfg(windows)]
/// Shared activation/reveal helper for standalone HyperDownload popup windows.
pub(crate) fn activate_popup_window(window: &mut gpui::Window) {
    let hwnd = crate::look::window::hwnd_of(window);
    rf_win::window::reveal_workspace(hwnd);
    if hwnd == 0 || rf_win::switcher::activate::activate(&mut rf_win::switcher::activate::Win32Ops, hwnd) == rf_win::switcher::activate::Outcome::Gone {
        window.activate_window();
    }
}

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

/// Shows a download HyperDownload already has (handed over by the browser or magnet/torrent handler) as a card, into the
/// Downloads folder, bringing the window to the front. If waiting for folder confirmation (`hdAwaitingDir`), opens the
/// "Where to save?" dialog first.
pub fn follow(gid: String, cx: &mut gpui::App) {
    let bring = cx.global::<crate::settings::Settings>().hd_bring_to_front;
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
        let bring = cx.global::<crate::settings::Settings>().hd_bring_to_front;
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
    let path_strings: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
    if let Ok(Value::Array(arr)) = r.call("hd.matchPaths", vec![json!(path_strings)]) {
        return arr
            .into_iter()
            .filter_map(|v| {
                let gid = v.get("gid").and_then(Value::as_str).filter(|s| !s.is_empty())?.to_string();
                let name = v.get("name").and_then(Value::as_str).unwrap_or(&gid).to_string();
                let seeding = v.get("seeding").and_then(Value::as_bool).unwrap_or(false);
                Some((gid, name, seeding))
            })
            .collect();
    }
    // Fallback for older daemons without `hd.matchPaths`.
    let list = match r.call("hd.list", vec![json!(Vec::<String>::new())]) {
        Ok(Value::Array(arr)) => arr,
        _ => {
            let mut combined = Vec::new();
            for (m, params) in [("aria2.tellActive", vec![]), ("aria2.tellWaiting", vec![json!(0), json!(1000)])] {
                if let Ok(Value::Array(arr)) = r.call(m, params) {
                    combined.extend(arr);
                }
            }
            combined
        }
    };
    let mut matches = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for v in list {
        let status = v.get("status").and_then(Value::as_str).unwrap_or_default();
        if matches!(status, "complete" | "error" | "removed") {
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
                let was_complete = v.get("status").and_then(Value::as_str) == Some("complete");
                let is_http = v.get("hdKind").and_then(Value::as_str) != Some("torrent");
                if is_http
                    && let Some(p) = v.pointer("/files/0/path").and_then(Value::as_str).filter(|s| !s.is_empty()).map(PathBuf::from)
                {
                    let is_final = !p.to_string_lossy().to_ascii_lowercase().ends_with(".hdpart");
                    if was_complete || (is_final && p.is_file()) {
                        completed_paths.push(p);
                    }
                }
            }
            None => {
                if !url.is_empty() || !name.is_empty() {
                    missing_hints.push((url.as_str(), name.as_str()));
                }
            }
        }
    }
    if !missing_hints.is_empty() {
        let now = crate::hd_history::now_ms();
        let hist = crate::hd_history::load();
        for (url, name) in missing_hints {
            let matched = if !url.is_empty() && !name.is_empty() {
                hist.iter()
                    .filter(|e| !e.torrent && now.saturating_sub(e.finished_ms) <= 180_000 && e.source == url && e.name.eq_ignore_ascii_case(name))
                    .max_by_key(|e| e.finished_ms)
                    .or_else(|| {
                        hist.iter()
                            .filter(|e| !e.torrent && now.saturating_sub(e.finished_ms) <= 120_000 && e.name.eq_ignore_ascii_case(name))
                            .max_by_key(|e| e.finished_ms)
                    })
            } else if !name.is_empty() {
                hist.iter()
                    .filter(|e| !e.torrent && now.saturating_sub(e.finished_ms) <= 120_000 && e.name.eq_ignore_ascii_case(name))
                    .max_by_key(|e| e.finished_ms)
            } else {
                hist.iter()
                    .filter(|e| !e.torrent && now.saturating_sub(e.finished_ms) <= 180_000 && e.source == url)
                    .max_by_key(|e| e.finished_ms)
            };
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
            if p.exists() {
                #[cfg(windows)]
                {
                    let tracker = Arc::new(rf_win::fileops::Tracker::new(
                        Box::new(|_, _, _| {}),
                        Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    ));
                    let left = rf_win::fastrecycle::recycle(std::slice::from_ref(&p), &tracker);
                    if !left.is_empty() && p.exists() {
                        let _ = std::fs::remove_file(&p);
                    }
                }
                #[cfg(not(windows))]
                {
                    let _ = std::fs::remove_file(&p);
                }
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

fn unpause_remote_gid(gid: String, dir: Option<PathBuf>) -> Result<(), String> {
    let Some(r) = running() else {
        return Err("HyperDownload is not running".into());
    };
    if let Some(d) = dir {
        r.call("aria2.changeOption", vec![json!(gid), json!({ "dir": d.display().to_string() })])?;
    }
    r.call("aria2.unpause", vec![json!(gid)]).map(|_| ())
}

fn delete_if_matches(target: Option<PathBuf>, dir: &Path, filename: &str) {
    let Some(p) = target else { return };
    if let Some(clean) = safe_filename_component(filename) {
        let expected = dir.join(clean);
        if norm_root_key(&p) == norm_root_key(&expected) {
            let _ = std::fs::remove_file(&p);
        }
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
    let data = data_dir();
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
                let needed_bytes = num_u64(&v, "totalLength").saturating_sub(num_u64(&v, "completedLength"));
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
                    find_in_recycle_bin_dirs(&items, &name, &check_dirs, data.as_deref(), true)
                } else {
                    None
                };
                #[cfg(not(windows))]
                let bin_hit: Option<()> = {
                    let _ = (&recycle_pref, has_disk_conflict);
                    None
                };
                Some((awaiting, name, real_dir, url_cat, url_reason, bin_hit, needed_bytes))
            })
            .await;
        let Some((awaiting, name, real_dir, url_cat, url_reason, bin_hit, needed_bytes)) = info else {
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
                            cx.background_executor()
                                .spawn(async move {
                                    delete_if_matches(replace_path, &d2, &fname);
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
                    if needed_bytes > 0
                        && let Some(free) = free_disk_space(&check_dir)
                        && needed_bytes > free
                    {
                        drop(guard_cancel);
                        let g = g_cancel;
                        cx.background_executor().spawn(async move { remove_remote_gid(g) }).detach();
                        show_disk_space_error(&check_dir, needed_bytes, free, cx);
                        return;
                    }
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
            let dir_for_proceed = dir.clone();
            let name_for_proceed = name.clone();
            let g_save = gid.clone();
            let g_cancel = gid;
            let guard_save = guard.clone();
            let guard_cancel = guard;
            let init_cat_id = url_cat.map(|c| c.id);
            ask_save_folder_inner(
                name_for_proceed.clone(),
                dir_for_proceed,
                init_cat_id,
                url_reason,
                std::rc::Rc::new(move |chosen, cat_id, cx| {
                    let g_commit = g_save.clone();
                    let g_rm = g_save.clone();
                    let guard_commit = guard_save.clone();
                    let guard_rm = guard_save.clone();
                    let fname_commit = name_for_proceed.clone();
                    let chosen_commit = chosen.clone();
                    let cat_commit = cat_id.clone();
                    if needed_bytes > 0
                        && let Some(free) = free_disk_space(&chosen)
                        && needed_bytes > free
                    {
                        drop(guard_rm);
                        let g = g_rm;
                        cx.background_executor().spawn(async move { remove_remote_gid(g) }).detach();
                        show_disk_space_error(&chosen, needed_bytes, free, cx);
                        return;
                    }
                    check_existing_file_then(
                        &chosen,
                        &name_for_proceed,
                        move |final_replace, cx| {
                            let _g2 = guard_commit.clone();
                            let g2 = g_commit.clone();
                            let d2 = chosen_commit.clone();
                            let g_u = g_commit.clone();
                            let c_bg = cat_commit.clone();
                            let c_ui = cat_commit.clone();
                            let chosen_ui = chosen_commit.clone();
                            let fname_bg = fname_commit.clone();
                            cx.spawn(async move |cx| {
                                let res = cx
                                    .background_executor()
                                    .spawn(async move {
                                        delete_if_matches(final_replace, &d2, &fname_bg);
                                        if let Some(ref cid) = c_bg {
                                            crate::hd_categories::assign_gid(&g_u, Some(cid));
                                        }
                                        unpause_remote_gid(g_u, Some(d2))
                                    })
                                    .await;
                                if let Err(e) = res {
                                    log::warn!("unpause_remote_gid failed: {e}");
                                }
                                let _ = cx.update(|cx| {
                                    if force_front {
                                        reveal_downloads(cx);
                                    }
                                    download_source_with_hash_and_category(Source::Follow(g2), None, c_ui, chosen_ui, cx);
                                });
                            })
                            .detach();
                        },
                        move |cx| {
                            let _g = guard_rm.clone();
                            let g = g_rm.clone();
                            cx.background_executor().spawn(async move { remove_remote_gid(g) }).detach();
                            cx.defer(|cx| crate::last_window::settle(cx, false));
                        },
                        cx,
                    );
                }),
                std::rc::Rc::new(move |cx| {
                    let _g = guard_cancel.clone();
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
                            cx.spawn(async move |cx| {
                                let _g = guard_r;
                                let g_un = g.clone();
                                cx.background_executor()
                                    .spawn(async move {
                                        let _ = unpause_remote_gid(g_un, None);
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

/// Formats a speed limit in KB/s for display (`0` = `"Unlimited"`).
#[cfg(test)]
pub fn format_speed_limit(kbps: u64) -> String {
    if kbps == 0 {
        "Unlimited".to_string()
    } else if kbps >= 1024 && kbps % 1024 == 0 {
        format!("{} MB/s", kbps / 1024)
    } else {
        format!("{kbps} KB/s")
    }
}

/// Writes `bytes` to `path` via a process- and call-unique temp file and atomic rename (with Windows retry).
fn write_atomic(path: &Path, bytes: &[u8]) -> bool {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("file");
    let tmp = path.with_file_name(format!("{name}.{}.{n}.tmp", std::process::id()));
    if std::fs::write(&tmp, bytes).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    for attempt in 0..4u64 {
        match std::fs::rename(&tmp, path) {
            Ok(()) => return true,
            Err(e) if attempt < 3 && (e.kind() == std::io::ErrorKind::PermissionDenied || matches!(e.raw_os_error(), Some(5 | 32))) => {
                std::thread::sleep(Duration::from_millis(30 * (attempt + 1)));
            }
            Err(_) => break,
        }
    }
    let _ = std::fs::remove_file(&tmp);
    false
}

/// Reads the persisted torrent upload speed limit (KB/s) from `options.json`.
pub fn read_upload_limit_kbps() -> u64 {
    let Some(dir) = data_dir() else { return 0 };
    let Ok(bytes) = std::fs::read(dir.join("options.json")) else { return 0 };
    let Ok(v) = serde_json::from_slice::<Value>(&bytes) else { return 0 };
    v.get("maxUploadLimit").and_then(Value::as_u64).unwrap_or(0) / 1024
}

/// Reads persisted Turtle mode state `(enabled, dl_kbps, ul_kbps)` from `options.json` if present.
pub fn read_turtle_options() -> Option<(bool, u64, u64)> {
    let dir = data_dir()?;
    let bytes = std::fs::read(dir.join("options.json")).ok()?;
    let v = serde_json::from_slice::<Value>(&bytes).ok()?;
    let enabled = v.get("turtleEnabled")?.as_bool()?;
    let dl = v.get("turtleDownloadLimit").and_then(Value::as_u64).unwrap_or(512 * 1024) / 1024;
    let ul = v.get("turtleUploadLimit").and_then(Value::as_u64).unwrap_or(128 * 1024) / 1024;
    Some((enabled, dl, ul))
}

/// Updates one or more keys in `options.json` while preserving all other fields (such as `"proxy"` and its DPAPI-encrypted password).
/// Refuses to overwrite an existing unreadable/corrupt file so transient locks never wipe saved settings.
fn update_options_json_entries(dir: &Path, entries: &[(&str, Value)]) {
    static OPTIONS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = OPTIONS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _ = std::fs::create_dir_all(dir);
    let path = dir.join("options.json");
    let mut obj = if path.exists() {
        let Ok(bytes) = std::fs::read(&path) else {
            log::warn!("options.json could not be read; skipping update to preserve existing settings");
            return;
        };
        let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(&bytes) else {
            log::warn!("options.json could not be parsed; skipping update to preserve existing settings");
            return;
        };
        map
    } else {
        serde_json::Map::new()
    };
    for (k, v) in entries {
        obj.insert((*k).to_string(), v.clone());
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(&Value::Object(obj)) {
        write_atomic(&path, &bytes);
    }
}

fn update_options_json(dir: &Path, key: &str, value: u64) {
    update_options_json_entries(dir, &[(key, json!(value))]);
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

fn show_disk_space_error(dir: &Path, need: u64, free: u64, cx: &mut gpui::App) {
    let msg = crate::t!("{dir} konumunda yeterli alan yok: {need} gerekiyor, {free} boş.")
        .replace("{dir}", &dir.display().to_string())
        .replace("{need}", &rf_core::format::size(need))
        .replace("{free}", &rf_core::format::size(free));
    let target_win = crate::workspace::browser_windows(cx).into_iter().next();
    if let Some(handle) = target_win {
        let _ = handle.update(cx, |_, window, cx| {
            window.activate_window();
            crate::prompt::show_with_checks_and_dismiss(
                crate::t!("Yetersiz disk alanı"),
                Some(msg.clone()),
                vec![],
                vec![],
                vec![crate::prompt::Button::new(crate::t!("Tamam"), crate::prompt::Kind::Primary, |_, _, _| Ok(()))],
                None,
                |_| {},
                window,
                cx,
            );
        });
    } else {
        open_standalone_choice(
            crate::t!("Yetersiz disk alanı"),
            msg,
            None,
            vec![StandaloneChoiceBtn {
                label: crate::t!("Tamam"),
                primary: true,
                danger: false,
                run: std::rc::Rc::new(|_, _| {}),
            }],
            std::rc::Rc::new(|_| {}),
            cx,
        );
    }
}

/// Updates Turtle mode (alternative speed limits) in Settings, `options.json`, and the running daemon.
pub fn set_turtle_mode(enabled: bool, dl_kbps: u64, ul_kbps: u64, cx: &mut gpui::App) {
    crate::settings::update(cx, |s| {
        s.hd_turtle_enabled = enabled;
        s.hd_turtle_dl_kbps = dl_kbps;
        s.hd_turtle_ul_kbps = ul_kbps;
    });
    let dl_bps = dl_kbps.saturating_mul(1024);
    let ul_bps = ul_kbps.saturating_mul(1024);
    let data = data_dir();
    cx.background_executor()
        .spawn(async move {
            if let Some(dir) = data {
                update_options_json_entries(
                    &dir,
                    &[
                        ("turtleEnabled", json!(enabled)),
                        ("turtleDownloadLimit", json!(dl_bps)),
                        ("turtleUploadLimit", json!(ul_bps)),
                    ],
                );
            }
            if let Some(r) = running() {
                let _ = r.call(
                    "hd.setTurtle",
                    vec![json!({
                        "enabled": enabled,
                        "downloadLimit": dl_bps,
                        "uploadLimit": ul_bps,
                    })],
                );
            }
        })
        .detach();
}

/// Toggles Turtle mode (alternative speed limits) on or off using the saved Turtle limits.
pub fn toggle_turtle_mode(cx: &mut gpui::App) {
    let (on, dl, ul) = {
        let s = cx.global::<crate::settings::Settings>();
        (!s.hd_turtle_enabled, s.hd_turtle_dl_kbps, s.hd_turtle_ul_kbps)
    };
    set_turtle_mode(on, dl, ul, cx);
}

/// Pushes the Turtle mode schedule settings to `options.json` and the running daemon.
pub fn sync_turtle_schedule(cx: &mut gpui::App) {
    let (sched_on, start, end, days) = {
        let s = cx.global::<crate::settings::Settings>();
        (
            s.hd_turtle_schedule_enabled,
            s.hd_turtle_schedule_start.clone(),
            s.hd_turtle_schedule_end.clone(),
            s.hd_turtle_schedule_days,
        )
    };
    let data = data_dir();
    cx.background_executor()
        .spawn(async move {
            if let Some(dir) = data {
                update_options_json_entries(
                    &dir,
                    &[
                        ("turtleScheduleEnabled", json!(sched_on)),
                        ("turtleScheduleStart", json!(start)),
                        ("turtleScheduleEnd", json!(end)),
                        ("turtleScheduleDays", json!(days)),
                    ],
                );
            }
            if let Some(r) = running() {
                let _ = r.call(
                    "hd.setTurtle",
                    vec![json!({
                        "scheduleEnabled": sched_on,
                        "scheduleStart": start,
                        "scheduleEnd": end,
                        "scheduleDays": days,
                    })],
                );
            }
        })
        .detach();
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

// ------------------------------------------------------------------ new v0.3.0 RPC helpers (Features 2, 6, 7)

/// Replaces the URL of an expired/paused/error HTTP download while keeping `.hdpart` progress (`hd.setUrl`).
pub fn set_url(gid: &str, url: &str) -> Result<(), String> {
    let r = running().ok_or_else(|| crate::t!("HyperDownload çalışmıyor").to_string())?;
    r.call("hd.setUrl", vec![json!(gid), json!(url)]).map(|_| ())
}

/// Forces a queued or paused download to start immediately bypassing the concurrent limit (`aria2.forceStart`).
pub fn force_start(gid: &str) -> Result<(), String> {
    let r = running().ok_or_else(|| crate::t!("HyperDownload çalışmıyor").to_string())?;
    r.call("aria2.forceStart", vec![json!(gid)]).map(|_| ())
}

/// Sets a per-download speed cap in KB/s (`0` = unlimited) via `aria2.changeOption`.
pub fn set_item_download_limit(gid: &str, kbps: u64) -> Result<(), String> {
    let r = running().ok_or_else(|| crate::t!("HyperDownload çalışmıyor").to_string())?;
    let val = if kbps == 0 { "0".to_string() } else { format!("{kbps}K") };
    r.call("aria2.changeOption", vec![json!(gid), json!({ "max-download-limit": val })]).map(|_| ())
}

/// Returns connected peers for a torrent (`aria2.getPeers`).
pub fn get_peers(gid: &str) -> Result<Value, String> {
    let r = running().ok_or_else(|| crate::t!("HyperDownload çalışmıyor").to_string())?;
    r.call("aria2.getPeers", vec![json!(gid)])
}

/// Returns tracker list, DHT flag, and private flag for a torrent (`hd.torrentMeta`).
pub fn get_torrent_meta(gid: &str) -> Result<Value, String> {
    let r = running().ok_or_else(|| crate::t!("HyperDownload çalışmıyor").to_string())?;
    r.call("hd.torrentMeta", vec![json!(gid)])
}

/// Reannounces a torrent to its trackers (`hd.reannounce`).
pub fn reannounce(gid: &str) -> Result<(), String> {
    let r = running().ok_or_else(|| crate::t!("HyperDownload çalışmıyor").to_string())?;
    r.call("hd.reannounce", vec![json!(gid)]).map(|_| ())
}

/// Adds tracker URLs to a torrent (`hd.addTrackers`). Returns the count added.
pub fn add_trackers(gid: &str, urls: Vec<String>) -> Result<u64, String> {
    let r = running().ok_or_else(|| crate::t!("HyperDownload çalışmıyor").to_string())?;
    let v = r.call("hd.addTrackers", vec![json!(gid), json!(urls)])?;
    Ok(v.get("added").and_then(Value::as_u64).unwrap_or(0))
}

// ------------------------------------------------------------------ Feature 4: auto-extract archives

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
                        let _ = rf_win::fileops::delete(&to_bin, false);
                    }
                }
                Err(e) => {
                    log::warn!("auto-extract failed for {}: {e:#}", path.display());
                }
            }
        })
        .detach();
}

/// Updates the global download speed limit in KB/s (`0` = unlimited), persists it in Settings (and `options.json` so a
/// browser-started HyperDownload picks it up immediately), and applies it live when the daemon is running.
pub fn set_speed_limit_kbps(kbps: u64, cx: &mut gpui::App) {
    crate::settings::update(cx, |s| s.hd_speed_limit_kbps = kbps);
    let bps = kbps.saturating_mul(1024);
    let data = data_dir();
    cx.background_executor()
        .spawn(async move {
            if let Some(dir) = data {
                update_options_json(&dir, "maxDownloadLimit", bps);
            }
            if let Some(r) = running() {
                let _ = r.call("aria2.changeGlobalOption", vec![json!({ "max-overall-download-limit": bps.to_string() })]);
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
    cached_free: (PathBuf, Option<u64>),
    categories: Vec<crate::hd_categories::Category>,
    selected_cat: Option<String>,
    auto_reason: Option<gpui::SharedString>,
    dont_ask: bool,
    focus: gpui::FocusHandle,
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
        let (selected_cat, auto_reason) = if let Some(id) = initial_category.filter(|id| store.find(id).is_some()) {
            (Some(id), auto_reason)
        } else if let Some((cat, kw)) = store.match_keyword(&label) {
            (Some(cat.id.clone()), Some(kw))
        } else if let Some((cat, ext)) = store.match_extension_with_reason(&label) {
            (Some(cat.id.clone()), Some(ext))
        } else if let Some(last_id) = store.last_category.as_deref().filter(|id| store.find(id).is_some()) {
            (Some(last_id.to_string()), Some(crate::t!("Son kullanılan").to_string()))
        } else {
            (None, None)
        };
        let categories = store.categories.clone();
        let current_dir = selected_cat
            .as_deref()
            .and_then(|id| categories.iter().find(|c| c.id == id))
            .and_then(|c| c.folder.clone())
            .unwrap_or_else(|| default_dir.clone());
        let free = free_disk_space(&current_dir);
        let cached_free = (current_dir.clone(), free);
        Self { label, default_dir, current_dir, cached_free, categories, selected_cat, auto_reason: auto_reason.map(Into::into), dont_ask: false, focus: cx.focus_handle() }
    }

    fn free_bytes(&mut self) -> Option<u64> {
        if self.cached_free.0 != self.current_dir {
            self.cached_free = (self.current_dir.clone(), free_disk_space(&self.current_dir));
        }
        self.cached_free.1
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
                            .when_some(self.free_bytes(), |el, free| {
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
            let now = cx.global::<crate::settings::Settings>().clone();
            cx.background_executor().spawn(async move { write_host_config(&now) }).detach();
        }
    }

    fn finish_focus(confirmed: bool, prev_fg: isize, cx: &mut gpui::App) {
        let bring = confirmed && cx.global::<crate::settings::Settings>().hd_bring_to_front;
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
                    h_flex().gap_2().items_center().text_xs().text_color(p.text_secondary).child("HyperDownload").into_any_element(),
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
        window.set_window_title("HyperDownload");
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
fn data_dir() -> Option<PathBuf> {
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

#[cfg(windows)]
fn is_live_hyperdownload(pid: u32, expected_started: Option<u64>) -> bool {
    use std::ffi::c_void;
    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn GetExitCodeProcess(proc: *mut c_void, code: *mut u32) -> i32;
        fn QueryFullProcessImageNameW(proc: *mut c_void, flags: u32, buf: *mut u16, size: *mut u32) -> i32;
        fn GetProcessTimes(proc: *mut c_void, creation: *mut FileTime, exit: *mut FileTime, kernel: *mut FileTime, user: *mut FileTime) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    if pid == 0 || pid == std::process::id() {
        return false;
    }
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            // Never treat ERROR_ACCESS_DENIED (5) as alive: SYSTEM services reusing a stale PID after reboot return 5.
            return false;
        }
        let mut code: u32 = 0;
        let alive = GetExitCodeProcess(h, &mut code) != 0 && code == STILL_ACTIVE;
        let mut name_ok = false;
        if alive {
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            if QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) != 0 {
                let path = String::from_utf16_lossy(&buf[..len as usize]);
                let norm_path = path.strip_prefix(r"\\?\").unwrap_or(&path).replace('/', "\\").to_ascii_lowercase();
                if let Some(expected_exe) = crate::addons::program(ID) {
                    let exp = std::fs::canonicalize(&expected_exe).unwrap_or(expected_exe);
                    let exp_s = exp.to_string_lossy();
                    let exp_norm = exp_s.strip_prefix(r"\\?\").unwrap_or(&exp_s).replace('/', "\\").to_ascii_lowercase();
                    name_ok = norm_path == exp_norm;
                } else {
                    name_ok = norm_path.ends_with("\\hyperdownload.exe");
                }
            }
        }
        let mut time_ok = true;
        if alive && name_ok && let Some(exp) = expected_started {
            let mut creation = FileTime::default();
            let mut exit_t = FileTime::default();
            let mut kernel_t = FileTime::default();
            let mut user_t = FileTime::default();
            time_ok = GetProcessTimes(h, &mut creation, &mut exit_t, &mut kernel_t, &mut user_t) != 0
                && ((u64::from(creation.high) << 32) | u64::from(creation.low)) == exp;
        }
        CloseHandle(h);
        alive && name_ok && time_ok
    }
}

fn read_rpc(dir: &Path) -> Option<Rpc> {
    let v: Value = serde_json::from_slice(&std::fs::read(dir.join("rpc.json")).ok()?).ok()?;
    #[cfg(windows)]
    {
        let pid = v.get("pid").and_then(Value::as_u64).and_then(|p| u32::try_from(p).ok())?;
        let started = v.get("started").and_then(Value::as_u64);
        if !is_live_hyperdownload(pid, started) {
            return None;
        }
    }
    Some(Rpc { port: u16::try_from(v.get("port")?.as_u64()?).ok()?, token: v.get("token")?.as_str()?.to_string() })
}

fn answers(r: &Rpc) -> bool {
    r.call("aria2.getVersion", vec![]).is_ok()
}

/// The running add-on, if it is running (it is not started: a page that only looks must not start it). Blocking: off the UI thread.
pub fn running() -> Option<Rpc> {
    read_rpc(&data_dir()?).filter(answers)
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
    fn match_url_in_text(categories: &[crate::hd_categories::Category], text: &str) -> Option<String> {
        text.lines()
            .filter_map(|l| l.split_whitespace().next())
            .find_map(|u| crate::hd_categories::match_url_in(categories, u).map(|c| c.id.clone()))
    }

    fn new(
        initial: String,
        default_dir: PathBuf,
        initial_category: Option<String>,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) -> Self {
        use rf_ui::input::{InputEvent, InputState};
        let categories = crate::hd_categories::load_arc().categories.clone();
        let explicit_cat = initial_category.filter(|id| categories.iter().any(|c| &c.id == id));
        let user_picked_cat = explicit_cat.is_some();
        let selected_cat = explicit_cat.or_else(|| Self::match_url_in_text(&categories, &initial));
        let textarea = cx.new(|cx| {
            let mut s = InputState::new(window, cx).auto_grow(2, 8).placeholder("https://… / magnet:?…");
            s.set_value(initial, window, cx);
            s
        });
        let sub = cx.subscribe_in(&textarea, window, |this: &mut Self, state, ev: &InputEvent, _window, cx| {
            if let InputEvent::Change = ev {
                let mut changed = this.error.take().is_some();
                if !this.user_picked_cat {
                    let text = state.read(cx).value().to_string();
                    let auto = Self::match_url_in_text(&this.categories, &text);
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
    use crate::prompt::{Body, Button, Kind};
    use std::cell::RefCell;
    use std::rc::Rc;

    let initial = cx.read_from_clipboard().and_then(|c| c.text()).map(|t| t.trim().to_string()).filter(|t| is_link(t)).unwrap_or_default();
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
                let (text, eff_dir, chosen_cat, user_picked, has_custom_dir) = view.read_with(cx, |f, cx| {
                    let (d, _) = f.effective_dir();
                    (f.textarea.read(cx).value().to_string(), d, f.selected_cat.clone(), f.user_picked_cat, f.custom_dir.is_some())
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
                        } else if let Some(c) = cat_store.match_url(&u) {
                            let d = if has_custom_dir { eff_dir.clone() } else { c.folder.clone().unwrap_or_else(|| eff_dir.clone()) };
                            (Some(c.id.clone()), d)
                        } else {
                            (chosen_cat.clone(), eff_dir.clone())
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

/// Updates the global torrent upload speed limit in KB/s (`0` = unlimited) live and persists it to `options.json`.
pub fn set_upload_limit_kbps(kbps: u64, cx: &mut gpui::App) {
    let bps = kbps.saturating_mul(1024);
    let data = data_dir();
    cx.background_executor()
        .spawn(async move {
            if let Some(dir) = data {
                update_options_json(&dir, "maxUploadLimit", bps);
            }
            if let Some(r) = running() {
                let _ = r.call("aria2.changeGlobalOption", vec![json!({ "max-overall-upload-limit": bps.to_string() })]);
            }
        })
        .detach();
}

/// Updates max simultaneous active downloads (`0` = unlimited) in Settings, `options.json`, and the running daemon.
pub fn set_max_concurrent(n: u32, cx: &mut gpui::App) {
    crate::settings::update(cx, |s| s.hd_max_concurrent = n);
    let data = data_dir();
    cx.background_executor()
        .spawn(async move {
            if let Some(dir) = data {
                update_options_json(&dir, "maxConcurrent", u64::from(n));
            }
            if let Some(r) = running() {
                let _ = r.call("aria2.changeGlobalOption", vec![json!({ "max-concurrent-downloads": n.to_string() })]);
            }
        })
        .detach();
}

/// Reads global aria2/HyperDownload options from the running daemon, falling back to `options.json` when stopped.
pub fn get_global_options() -> Value {
    if let Some(v) = running().and_then(|r| r.call("aria2.getGlobalOption", vec![]).ok()) {
        return v;
    }
    let mut out = serde_json::Map::new();
    if let Some(dir) = data_dir()
        && let Ok(bytes) = std::fs::read(dir.join("options.json"))
        && let Ok(v) = serde_json::from_slice::<Value>(&bytes)
    {
        if let Some(sr) = v.get("seedRatio") {
            let s = sr.as_str().map(str::to_string).or_else(|| sr.as_f64().map(|n| n.to_string()));
            if let Some(s) = s {
                out.insert("seed-ratio".to_string(), json!(s));
            }
        }
        if let Some(st) = v.get("seedTime") {
            let s = st.as_str().map(str::to_string).or_else(|| st.as_u64().map(|n| n.to_string()));
            if let Some(s) = s {
                out.insert("seed-time".to_string(), json!(s));
            }
        }
    }
    Value::Object(out)
}

/// Persists global option updates (`seed-ratio`, `seed-time`, etc.) to `options.json` and applies them live if running.
pub fn set_global_options(opts: Value) -> Result<(), String> {
    if let Some(dir) = data_dir() {
        let mut entries = Vec::new();
        if let Some(sr) = opts.get("seed-ratio") {
            entries.push(("seedRatio", sr.clone()));
        }
        if let Some(st) = opts.get("seed-time") {
            entries.push(("seedTime", st.clone()));
        }
        if !entries.is_empty() {
            update_options_json_entries(&dir, &entries);
        }
    }
    if let Some(r) = running() {
        r.call("aria2.changeGlobalOption", vec![opts]).map(|_| ())
    } else {
        Ok(())
    }
}

/// Deterministic FNV-1a 64-bit hash of a normalized path, matching `hyperdownload::hub::stable_path_hash`.
pub(crate) fn stable_path_hash(path: &Path) -> u64 {
    let norm = path.to_string_lossy().replace('/', "\\");
    let norm = norm.trim_end_matches('\\').to_ascii_lowercase();
    let mut h: u64 = 0xcbf29ce484222325;
    for b in norm.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[cfg(windows)]
struct StartupGuard(*mut std::ffi::c_void);

#[cfg(windows)]
fn startup_mutex_name(data: &Path) -> Vec<u16> {
    format!("Local\\HyperDownload.Startup.{:016x}\0", stable_path_hash(data)).encode_utf16().collect()
}

#[cfg(windows)]
impl StartupGuard {
    fn acquire(data: &Path) -> Option<Self> {
        use std::ffi::c_void;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CreateMutexW(attrs: *const c_void, initial_owner: i32, name: *const u16) -> *mut c_void;
            fn WaitForSingleObject(handle: *mut c_void, ms: u32) -> u32;
            fn CloseHandle(handle: *mut c_void) -> i32;
        }
        let name = startup_mutex_name(data);
        unsafe {
            let h = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
            if h.is_null() {
                return None;
            }
            const WAIT_OBJECT_0: u32 = 0;
            const WAIT_ABANDONED: u32 = 0x80;
            let got = WaitForSingleObject(h, 35_000);
            if got != WAIT_OBJECT_0 && got != WAIT_ABANDONED {
                CloseHandle(h);
                return None;
            }
            Some(StartupGuard(h))
        }
    }
}

#[cfg(windows)]
impl Drop for StartupGuard {
    fn drop(&mut self) {
        use std::ffi::c_void;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn ReleaseMutex(handle: *mut c_void) -> i32;
            fn CloseHandle(handle: *mut c_void) -> i32;
        }
        unsafe {
            ReleaseMutex(self.0);
            CloseHandle(self.0);
        }
    }
}

/// The running add-on, started first when it is not running. Blocking (up to ~35 s the first time): call it off the UI thread.
pub fn connect() -> Result<Rpc, Unavailable> {
    let dir = data_dir().ok_or(Unavailable::NoAnswer("no data folder".into()))?;
    if let Some(r) = read_rpc(&dir).filter(answers) {
        return Ok(r);
    }
    #[cfg(windows)]
    let _guard = match StartupGuard::acquire(&dir) {
        Some(g) => g,
        None => {
            return read_rpc(&dir)
                .filter(answers)
                .ok_or_else(|| Unavailable::NoAnswer("HyperDownload is busy starting".into()));
        }
    };
    // Re-check after acquiring the startup lock so concurrent callers (or browser host) do not spawn duplicate daemons.
    if let Some(r) = read_rpc(&dir).filter(answers) {
        return Ok(r);
    }
    // Never delete rpc.json of a live HyperDownload daemon that is merely slow to answer (e.g. cold boot / AV scan).
    #[cfg(windows)]
    if let Ok(bytes) = std::fs::read(dir.join("rpc.json"))
        && let Ok(v) = serde_json::from_slice::<Value>(&bytes)
        && let Some(pid) = v.get("pid").and_then(Value::as_u64).and_then(|p| u32::try_from(p).ok())
    {
        let started = v.get("started").and_then(Value::as_u64);
        if is_live_hyperdownload(pid, started) {
            let wait_until = Instant::now() + Duration::from_secs(10);
            while Instant::now() < wait_until {
                std::thread::sleep(Duration::from_millis(200));
                if let Some(r) = read_rpc(&dir).filter(answers) {
                    return Ok(r);
                }
            }
            if is_live_hyperdownload(pid, started) {
                return Err(Unavailable::NoAnswer("HyperDownload is running but not responding yet".into()));
            }
        }
    }
    let exe = crate::addons::program(ID).ok_or(Unavailable::NotInstalled)?;
    let settings = crate::settings::Settings::load();
    register_host_with(&settings);
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::remove_file(dir.join("rpc.json"));
    let downloads = download_folder(&settings).unwrap_or_else(|| dir.clone());
    let spawn_with = |breakaway: bool| {
        let mut cmd = std::process::Command::new(&exe);
        cmd.arg("serve").arg("--data").arg(&dir).arg("--downloads").arg(&downloads);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // no console window; not tied to this process (it goes on with the downloads when rustyfiles closes)
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
            cmd.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS | if breakaway { CREATE_BREAKAWAY_FROM_JOB } else { 0 });
        }
        #[cfg(not(windows))]
        let _ = breakaway;
        cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        // (the variables of a test copy are not handed on: the add-on has its own folders by its arguments)
        cmd.env_remove("RUSTYFILES_CONFIG_DIR");
        cmd.spawn()
    };
    if let Err(e) = spawn_with(true) {
        if e.raw_os_error() != Some(5) {
            return Err(Unavailable::NoAnswer(format!("{}: {e}", exe.display())));
        }
        spawn_with(false).map_err(|e| Unavailable::NoAnswer(format!("{}: {e}", exe.display())))?;
    }
    let until = Instant::now() + Duration::from_secs(30);
    while Instant::now() < until {
        std::thread::sleep(Duration::from_millis(150));
        if let Some(r) = read_rpc(&dir).filter(answers) {
            let kbps = settings.hd_speed_limit_kbps;
            if kbps > 0 {
                let bps = kbps.saturating_mul(1024);
                let _ = r.call("aria2.changeGlobalOption", vec![json!({ "max-overall-download-limit": bps.to_string() })]);
            }
            return Ok(r);
        }
    }
    Err(Unavailable::NoAnswer("HyperDownload did not start".into()))
}

/// Pure check: whether `jobs.json` has any resumable unfinished download, or `downloads` has any orphaned `*.hdpart.json` file.
pub(crate) fn jobs_have_unfinished(data: &Path, downloads: Option<&Path>, check_torrents: bool) -> bool {
    // Check if the daemon is running and check `jobs.json` / state folder / legacy Downloads `*.hdpart.json`.
    if let Ok(entries) = std::fs::read_dir(data.join("state")) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !entry.file_name().to_str().is_some_and(|n| n.ends_with(".hdpart.json")) {
                continue;
            }
            if let Ok(bytes) = std::fs::read(&path)
                && let Ok(v) = serde_json::from_slice::<Value>(&bytes)
                && let (Some(dir), Some(name)) = (v.get("dir").and_then(Value::as_str).filter(|s| !s.is_empty()), v.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()))
            {
                let mut part = PathBuf::from(dir).join(name).into_os_string();
                part.push(".hdpart");
                if Path::new(&part).exists() {
                    return true;
                }
            }
        }
    }
    if let Ok(bytes) = std::fs::read(data.join("jobs.json"))
        && let Ok(Value::Array(items)) = serde_json::from_slice::<Value>(&bytes)
    {
        for item in items {
            let status = item.get("status").and_then(Value::as_str).unwrap_or_default();
            if !matches!(status, "active" | "paused" | "error") {
                continue;
            }
            if let Some(target) = item.get("target").and_then(Value::as_str) {
                let mut state = PathBuf::from(target).into_os_string();
                state.push(".hdpart.json");
                if Path::new(&state).exists() {
                    return true;
                }
            }
        }
    }
    if let Some(dir) = downloads
        && let Ok(entries) = std::fs::read_dir(dir)
    {
        for entry in entries.flatten() {
            if entry.file_name().to_str().is_some_and(|n| n.ends_with(".hdpart.json")) {
                return true;
            }
        }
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
    let settings = crate::settings::Settings::load();
    let downloads = download_folder(&settings);
    jobs_have_unfinished(&data, downloads.as_deref(), settings.hd_autostart_unfinished_torrents)
}

/// At rustyfiles startup: if HyperDownload is installed and unfinished `.hdpart.json` downloads (or optionally unfinished torrents)
/// exist on disk, starts the daemon in the background (which automatically resumes `"active"` downloads and keeps `"paused"` ones
/// visible with Resume) and attaches Status Center cards for active downloads.
pub fn resume_on_startup(cx: &mut gpui::App) {
    if crate::addons::installed(ID).is_none() {
        return;
    }
    let (sched_on, downloads, check_torrents) = {
        let settings = cx.global::<crate::settings::Settings>();
        (settings.hd_turtle_schedule_enabled, download_folder(settings), settings.hd_autostart_unfinished_torrents)
    };
    if sched_on {
        sync_turtle_schedule(cx);
    }
    let Some(data) = data_dir() else { return };
    cx.spawn(async move |cx| {
        let gids = cx
            .background_executor()
            .spawn(async move {
                if !jobs_have_unfinished(&data, downloads.as_deref(), check_torrents) {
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
    } else if let Some(d) = download_folder(&crate::settings::Settings::load()) {
        roots.push(d);
    }
    for cat in crate::hd_categories::load().categories {
        if let Some(f) = cat.folder {
            roots.push(f);
        }
    }
    roots
}

/// Replaces Windows-disallowed filename characters (`<>:"/\|?*`) and control chars with `_` for torrent display titles
/// so torrents whose info name contains `:` or `?` still resolve to their on-disk folder cleanly.
fn is_windows_reserved_device_name(name: &str) -> bool {
    let first = name.split('.').next().unwrap_or(name).trim_end().to_ascii_uppercase();
    matches!(first.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || (first.len() == 4
            && (first.starts_with("COM") || first.starts_with("LPT"))
            && first.as_bytes()[3].is_ascii_digit())
}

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
    if let Some(arr) = v.get("files").and_then(Value::as_array) {
        for f in arr {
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
        if !is_excluded_root && tdir.parent().is_some() && tdir_fname.is_some() && tdir.exists() {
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
/// the ticked ones, chosen category, and chosen folder (`torrent_choice`). For single-file magnets (paused via `hd-ask-dir`),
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

/// Checks if resume state (`<data>\state\<sha256-12>.hdpart.json` or legacy `<target>.hdpart.json`) exists for `target`.
pub(crate) fn has_resume_state(data: &Path, target: &Path) -> bool {
    use sha2::{Digest, Sha256};
    let legacy = {
        let mut s = target.as_os_str().to_os_string();
        s.push(".hdpart.json");
        PathBuf::from(s)
    };
    if legacy.exists() {
        return true;
    }
    let key = target.to_string_lossy().to_ascii_lowercase();
    let digest = Sha256::digest(key.as_bytes());
    let name: String = digest.iter().take(12).map(|b| format!("{b:02x}")).collect();
    data.join("state").join(format!("{name}.hdpart.json")).exists()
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

/// Restores a Recycle Bin item directly via `$R` rename + `$I` removal first (works even when RustyFiles is the shell
/// and `explorer.exe` is not running), falling back to the shell's undelete verb for cross-volume or occupied targets.
#[cfg(windows)]
fn restore_recycle_item(item: &rf_win::recycle::RecycleItem) -> Result<(), String> {
    let orig = Path::new(&item.original_location).join(&item.name);
    let bin = PathBuf::from(&item.parsing_path);
    let res = rf_win::recycle::restore_moved(&[(orig, bin)], &|| false);
    if !res.done.is_empty() {
        return Ok(());
    }
    if res.gone > 0 {
        return Err("The item is no longer in the Recycle Bin.".to_string());
    }
    rf_win::recycle::restore(&[item.clone()]).map_err(|e| e.to_string())
}

/// Finds a Recycle Bin item matching `filename` (or `<filename>.hdpart` when `has_state` is true) whose
/// original folder matches `target_dir`, preferring the most recently deleted match. Pure.
#[cfg(windows)]
pub(crate) fn find_in_recycle_bin(items: &[rf_win::recycle::RecycleItem], filename: &str, target_dir: &Path, has_state: bool) -> Option<usize> {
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
    if has_state {
        let part = format!("{want}.hdpart");
        if let Some((i, _)) = items
            .iter()
            .enumerate()
            .filter(|(_, it)| dir_matches(it) && it.name.eq_ignore_ascii_case(&part))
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
    data: Option<&Path>,
    allow_part: bool,
) -> Option<rf_win::recycle::RecycleItem> {
    let mut seen = std::collections::HashSet::new();
    for dir in dirs {
        let key = norm_root_key(dir);
        if key.is_empty() || !seen.insert(key) {
            continue;
        }
        let has_state = allow_part && data.is_some_and(|d| has_resume_state(d, &dir.join(filename)));
        if let Some(idx) = find_in_recycle_bin(items, filename, dir, has_state) {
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

/// Returns `true` when the `.torrent` bencode has an `info.files` list with 2 or more entries (multi-file/folder torrent).
#[cfg(test)]
pub(crate) fn torrent_has_multiple_files(data: &[u8]) -> bool {
    let mut pos = 0;
    if data.get(pos) != Some(&b'd') {
        return false;
    }
    pos += 1;
    while let Some(&ch) = data.get(pos) {
        if ch == b'e' {
            break;
        }
        let Some(key) = bencode_read_bytes(data, &mut pos) else { return false };
        if key == b"info" {
            if data.get(pos) != Some(&b'd') {
                return false;
            }
            pos += 1;
            while let Some(&ich) = data.get(pos) {
                if ich == b'e' {
                    break;
                }
                let Some(ik) = bencode_read_bytes(data, &mut pos) else { return false };
                if ik == b"files" {
                    if data.get(pos) != Some(&b'l') {
                        return false;
                    }
                    pos += 1;
                    let mut count = 0usize;
                    while let Some(&lch) = data.get(pos) {
                        if lch == b'e' {
                            break;
                        }
                        if bencode_skip(data, &mut pos, 1).is_none() {
                            return false;
                        }
                        count += 1;
                        if count >= 2 {
                            return true;
                        }
                    }
                    return false;
                }
                if bencode_skip(data, &mut pos, 1).is_none() {
                    return false;
                }
            }
            return false;
        }
        if bencode_skip(data, &mut pos, 1).is_none() {
            return false;
        }
    }
    false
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
                    h_flex().gap_2().items_center().text_xs().text_color(p.text_secondary).child("HyperDownload").into_any_element(),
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
        window.set_window_title("HyperDownload");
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
    if let Some(existing) = existing_file_conflict(dir, filename) {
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
                            let now = cx.global::<crate::settings::Settings>().clone();
                            cx.background_spawn(async move { write_host_config(&now) }).detach();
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
                            let now = cx.global::<crate::settings::Settings>().clone();
                            cx.background_spawn(async move { write_host_config(&now) }).detach();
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
                            let now = cx.global::<crate::settings::Settings>().clone();
                            cx.background_spawn(async move { write_host_config(&now) }).detach();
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
    if existing_active_download_conflict(dir, filename).is_some() {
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
        crate::t!("\"{name}\" Geri Dönüşüm Kutusunda bulundu.\nGeri yükleyip kaldığı yerden indirmeye devam edilsin mi?").replace("{name}", &item_name)
    } else {
        crate::t!("\"{name}\" zaten Geri Dönüşüm Kutusunda.\nTekrar indirmek yerine Geri Dönüşüm Kutusundan geri yüklensin mi?").replace("{name}", &item_name)
    };
    let (cb_r, cb_f_btn, cb_c_btn) = (on_restore, on_fresh.clone(), on_cancel.clone());
    let (cb_f_err_src, cb_c_err_src) = (on_fresh, on_cancel.clone());
    open_standalone_choice(
        crate::t!("Geri Dönüşüm Kutusunda bulundu"),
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
                        let now = cx.global::<crate::settings::Settings>().clone();
                        cx.background_spawn(async move { write_host_config(&now) }).detach();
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
                        let now = cx.global::<crate::settings::Settings>().clone();
                        cx.background_spawn(async move { write_host_config(&now) }).detach();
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
                        let now = cx.global::<crate::settings::Settings>().clone();
                        cx.background_spawn(async move { write_host_config(&now) }).detach();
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
        cx.spawn(async move |cx| {
            cx.background_executor()
                .spawn(async move { delete_if_matches(Some(rp), &d_bg, &lbl) })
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
    let data = data_dir();
    let check_dir = dir.clone();
    let source_for_name = source.clone();
    cx.spawn(async move |cx| {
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
                let has_state = data.as_deref().is_some_and(|d| has_resume_state(d, &target));
                let items = list_recycle_bin_items();
                let idx = find_in_recycle_bin(&items, &name, &check_dir, has_state)?;
                items.into_iter().nth(idx)
            })
            .await;
        let _ = cx.update(|cx| {
            let Some(item) = hit else {
                start_download_with_replace(source, sha256, category_id, dir, replace_path, replace_label, cx);
                return;
            };
            let is_part = item.name.to_ascii_lowercase().ends_with(".hdpart");
            let (s_restore, h_restore, c_restore, d_restore) = (source.clone(), sha256.clone(), category_id.clone(), dir.clone());
            let (s_fresh, h_fresh, c_fresh, d_fresh, rp_fresh, lbl_fresh) = (source, sha256, category_id, dir, replace_path, replace_label);
            prompt_recycle_bin_match(
                item,
                is_part,
                move |cx| {
                    if is_part {
                        download_source_with_hash_and_category(s_restore.clone(), h_restore.clone(), c_restore.clone(), d_restore.clone(), cx);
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
                        .spawn(async move { delete_if_matches(Some(rp), &d_bg, &f_bg) })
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

fn download_torrent_with_ref(file: PathBuf, dir: PathBuf, source_page: Option<String>, cx: &mut gpui::App) {
    let bring_front = cx.global::<crate::settings::Settings>().hd_bring_to_front;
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
                            find_in_recycle_bin_dirs(&items, &tname, &check_dirs, None, false)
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
                let total_torrent_bytes: u64 = parsed.as_ref().map(|(_, fs)| fs.iter().map(|(_, b)| *b).sum()).unwrap_or(0);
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
                        if total_torrent_bytes > 0
                            && let Some(free) = free_disk_space(&chosen_dir)
                            && total_torrent_bytes > free
                        {
                            show_disk_space_error(&chosen_dir, total_torrent_bytes, free, cx);
                            return;
                        }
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
                    cx.spawn(async move |cx| {
                        let answer = orx.await.ok().flatten();
                        let _ = cx.update(|cx| {
                            if let Some((chosen, cat, chosen_dir)) = answer {
                                if cx.global::<crate::settings::Settings>().hd_bring_to_front {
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
                    if total_torrent_bytes > 0
                        && let Some(free) = free_disk_space(&chosen_dir)
                        && total_torrent_bytes > free
                    {
                        show_disk_space_error(&chosen_dir, total_torrent_bytes, free, cx);
                        return;
                    }
                    let cat_id = cat.id.clone();
                    let tname = parsed_name.clone().unwrap_or_default();
                    let dir_go = chosen_dir.clone();
                    let tname_del = tname.clone();
                    check_existing_file_then(
                        &chosen_dir,
                        &tname,
                        move |replace_path, cx| {
                            delete_if_matches(replace_path, &dir_go, &tname_del);
                            if bring_front {
                                reveal_downloads(cx);
                            }
                            download_source_with_options_and_files(
                                Source::TorrentFile(file.clone()),
                                None,
                                Some(cat_id.clone()),
                                dir_go.clone(),
                                false,
                                parsed_ok,
                                None,
                                cx,
                            );
                        },
                        |cx| cx.defer(|cx| crate::last_window::settle(cx, false)),
                        cx,
                    );
                    return;
                }
                if ask_folder {
                    let tname_check = parsed_name.clone().unwrap_or_default();
                    let label = parsed_name
                        .or_else(|| file.file_name().map(|n| n.to_string_lossy().into_owned()))
                        .unwrap_or_default();
                    let init_cat_id = url_cat.map(|c| c.id);
                    ask_save_folder_inner(
                        label,
                        dir,
                        init_cat_id,
                        url_reason,
                        std::rc::Rc::new(move |chosen, cat, cx| {
                            if total_torrent_bytes > 0
                                && let Some(free) = free_disk_space(&chosen)
                                && total_torrent_bytes > free
                            {
                                show_disk_space_error(&chosen, total_torrent_bytes, free, cx);
                                return;
                            }
                            let file_go = file.clone();
                            let dir_go = chosen.clone();
                            let tname_del = tname_check.clone();
                            check_existing_file_then(
                                &chosen,
                                &tname_check,
                                move |replace_path, cx| {
                                    delete_if_matches(replace_path, &dir_go, &tname_del);
                                    if cx.global::<crate::settings::Settings>().hd_bring_to_front {
                                        reveal_downloads(cx);
                                    }
                                    download_source_with_options_and_files(Source::TorrentFile(file_go.clone()), None, cat.clone(), dir_go.clone(), false, parsed_ok, None, cx);
                                },
                                |cx| {
                                    if !crate::workspace::any_main_window(cx) && !crate::torrent_choice::window_open(cx) && !standalone_window_open() {
                                        crate::last_window::settle(cx, false);
                                    }
                                },
                                cx,
                            );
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
                if total_torrent_bytes > 0
                    && let Some(free) = free_disk_space(&chosen_dir)
                    && total_torrent_bytes > free
                {
                    show_disk_space_error(&chosen_dir, total_torrent_bytes, free, cx);
                    return;
                }
                let tname = parsed_name.unwrap_or_default();
                let dir_go = chosen_dir.clone();
                let tname_del = tname.clone();
                let cat_id = auto_cat.map(|c| c.id);
                check_existing_file_then(
                    &chosen_dir,
                    &tname,
                    move |replace_path, cx| {
                        delete_if_matches(replace_path, &dir_go, &tname_del);
                        if bring_front {
                            reveal_downloads(cx);
                        }
                        download_source_with_options_and_files(Source::TorrentFile(file.clone()), None, cat_id.clone(), dir_go.clone(), false, parsed_ok, None, cx);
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
pub fn resume_seeding(source: String, dir: PathBuf, category: Option<String>, cx: &mut gpui::App) {
    resume_seeding_with_files(source, dir, category, None, cx);
}

/// Re-adds a previously downloaded torrent directly via RPC (without creating a fake Status Center card or clobbering `finished_ms`).
pub fn resume_seeding_with_files(
    source: String,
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
                "hd-skip-ask": "true",
            });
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
                    if cx.global::<crate::settings::Settings>().hd_bring_to_front {
                        reveal_downloads(cx);
                    }
                });
            }
        })
        .detach();
    }
    // a video of a torrent can be watched while it downloads: the card gets an "İzle" button (its id is known once it is made)
    let card = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let (watch_tx, mut watch_rx) = futures::channel::mpsc::unbounded::<PathBuf>();
    let (pause_sync_tx, mut pause_sync_rx) = futures::channel::mpsc::unbounded::<bool>();
    {
        let card = card.clone();
        cx.spawn(async move |cx| {
            use futures::StreamExt;
            while let Some(path) = watch_rx.next().await {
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
                        let run: std::rc::Rc<dyn Fn(&mut gpui::App)> = std::rc::Rc::new(move |_cx| {
                            crate::look::ipc::send(crate::look::ipc::Msg::Show(p.clone(), crate::look::ShowOpts::default()), true);
                        });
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
                Err(Unavailable::NotInstalled) => anyhow::bail!("{}", crate::t!("HyperDownload kurulu değil: Ayarlar › Eklentiler'den kurabilirsiniz")),
                Err(Unavailable::NoAnswer(e)) => anyhow::bail!("{e}"),
            };
            let mut options = json!({ "dir": dir.display().to_string() });
            if ask_dir {
                options["hd-ask-dir"] = json!("true");
            }
            if skip_ask {
                options["hd-skip-ask"] = json!("true");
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
            let mut rpc_misses: u32 = 0;
            let mut last_title = String::new();
            let mut last_shape: Option<Option<crate::downloads_view::Shape>> = None;
            let mut last_progress: (u64, u64, String, Option<String>) = (u64::MAX, u64::MAX, String::new(), None);
            let mut mark = PartMark(None);
            let loop_started = Instant::now();
            loop {
                if t.cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    let _ = rpc.call("aria2.remove", vec![json!(tracked_gid)]);
                    let _ = rpc.call("aria2.removeDownloadResult", vec![json!(tracked_gid)]);
                    return Ok(false);
                }
                let want_pause = t.paused.load(std::sync::atomic::Ordering::Relaxed);
                if want_pause != paused {
                    let _ = rpc.call(if want_pause { "aria2.pause" } else { "aria2.unpause" }, vec![json!(tracked_gid)]);
                    paused = want_pause;
                    pause_grace_until = Some(Instant::now() + Duration::from_millis(1800));
                }
                let v = match rpc.call_detailed("aria2.tellStatus", vec![json!(tracked_gid)]) {
                    Ok(v) => {
                        rpc_misses = 0;
                        v
                    }
                    Err(RpcCallError::Remote(msg)) => {
                        // A removed/missing download returns a JSON-RPC error forever; stop polling instead of restarting the daemon.
                        if msg.eq_ignore_ascii_case("no such download") {
                            return Ok(false);
                        }
                        anyhow::bail!("{msg}");
                    }
                    Err(RpcCallError::Transport(_)) => {
                        rpc_misses = rpc_misses.saturating_add(1);
                        // if the daemon restarted or went offline briefly, re-read rpc.json (and restart it if gone) so the card resumes tracking
                        if rpc_misses >= 3 {
                            if let Some(next) = running() {
                                rpc = next;
                                rpc_misses = 0;
                            } else if rpc_misses >= 15 {
                                if let Ok(next) = connect() {
                                    rpc = next;
                                }
                                rpc_misses = 0;
                            }
                        }
                        std::thread::sleep(Duration::from_millis(600));
                        continue;
                    }
                };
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
                    let wait = v.get("hdRetryIn").and_then(Value::as_u64).filter(|&w| w > 0).map(|w| format!(" ({w}s)")).unwrap_or_default();
                    let label = format!("{}{wait}", crate::t!("Yeniden bağlanıyor…"));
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
                        let suggested: Vec<usize> = (0..files.len()).collect();
                        let (tx, rx) = std::sync::mpsc::channel();
                        let name = c["name"].as_str().unwrap_or_default().to_string();
                        let tdir = v.get("dir").and_then(Value::as_str).filter(|s| !s.is_empty()).map(PathBuf::from).unwrap_or_else(|| dir.clone());
                        let cur_cat = crate::hd_categories::for_gid(&tracked_gid).or_else(|| active_category.clone());
                        let _ = ask_tx.unbounded_send((name, tdir, files, suggested, cur_cat, tx));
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
                                rpc.call("hd.choose", vec![json!(tracked_gid), json!(list), json!(chosen_dir.display().to_string())]).map_err(anyhow::Error::msg)?;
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
                        let _ = watch_tx.unbounded_send(crate::look::stream::path(url, &name));
                        offered = true;
                    }
                }
                let seeding = v.get("hdSeeding").and_then(Value::as_bool) == Some(true);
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

    /// A download taken from the browser keeps its address, not its GID; a link or a torrent file keeps what it was started with.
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
        assert_eq!(host["askFolder"], json!(true));
        s.hd_ask_folder = false;
        let host2 = host_file(&s, data, None);
        assert_eq!(host2["askFolder"], json!(false));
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
    fn detects_unfinished_jobs_and_orphaned_hdpart_json() {
        let dir = std::env::temp_dir().join(format!("rf-hd-unfinished-{}", std::process::id()));
        let data = dir.join("data");
        let dl = dir.join("dl");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&dl).unwrap();
        assert!(!jobs_have_unfinished(&data, Some(&dl), false));

        let target = dl.join("game.zip");
        std::fs::write(data.join("jobs.json"), serde_json::to_vec(&json!([{ "status": "complete", "target": target }])).unwrap()).unwrap();
        assert!(!jobs_have_unfinished(&data, Some(&dl), false));

        std::fs::write(data.join("jobs.json"), serde_json::to_vec(&json!([{ "status": "paused", "target": target }])).unwrap()).unwrap();
        assert!(!jobs_have_unfinished(&data, Some(&dl), false), "missing .hdpart.json is not resumable");

        std::fs::write(dl.join("game.zip.hdpart.json"), b"{}").unwrap();
        assert!(jobs_have_unfinished(&data, Some(&dl), false));

        let _ = std::fs::remove_file(data.join("jobs.json"));
        assert!(jobs_have_unfinished(&data, Some(&dl), false), "orphaned .hdpart.json in Downloads is detected");
        let _ = std::fs::remove_file(dl.join("game.zip.hdpart.json"));
        std::fs::create_dir_all(data.join("state")).unwrap();
        let state_json = data.join("state").join("deadbeef.hdpart.json");
        std::fs::write(&state_json, serde_json::to_vec(&json!({ "dir": dl, "name": "game.zip" })).unwrap()).unwrap();
        assert!(!jobs_have_unfinished(&data, Some(&dl), false), "state json without matching .hdpart file does not auto-start");
        std::fs::write(dl.join("game.zip.hdpart"), b"partial").unwrap();
        assert!(jobs_have_unfinished(&data, Some(&dl), false), "state json with matching .hdpart file triggers auto-start");
        let _ = std::fs::remove_file(dl.join("game.zip.hdpart"));
        let _ = std::fs::remove_file(&state_json);

        let sess_dir = data.join("torrent").join("session");
        std::fs::create_dir_all(&sess_dir).unwrap();
        std::fs::write(sess_dir.join("session.json"), r#"{"torrents":{"0":{"info_hash":"abcd","is_paused":false}}}"#).unwrap();
        assert!(!jobs_have_unfinished(&data, Some(&dl), false), "torrents ignored when toggle is off");
        assert!(jobs_have_unfinished(&data, Some(&dl), true), "active torrent triggers auto-start when toggle is on");
        std::fs::write(data.join("torrent").join("paused.json"), r#"["abcd"]"#).unwrap();
        assert!(!jobs_have_unfinished(&data, Some(&dl), true), "paused torrent does not trigger auto-start");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn speed_limit_formats_cleanly() {
        assert_eq!(format_speed_limit(0), "Unlimited");
        assert_eq!(format_speed_limit(512), "512 KB/s");
        assert_eq!(format_speed_limit(1024), "1 MB/s");
        assert_eq!(format_speed_limit(1536), "1536 KB/s");
        assert_eq!(format_speed_limit(10240), "10 MB/s");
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
        assert_eq!(find_in_recycle_bin(&items, "GAME.ZIP", dl, true), Some(1));
        // Without state file: skips dead .hdpart and matches exact file in the same folder.
        assert_eq!(find_in_recycle_bin(&items, "game.zip", dl, false), Some(2));
        // Different folder does not match.
        assert_eq!(find_in_recycle_bin(&items[..1], "game.zip", dl, true), None);
        assert_eq!(find_in_recycle_bin(&items, "other.zip", dl, true), None);
    }

    #[test]
    fn torrent_info_name_parses_bencode_safely() {
        let b = b"d8:announce10:http://a/x4:infod6:lengthi123e4:name11:Ubuntu.24.0ee";
        assert_eq!(torrent_info_name(b).as_deref(), Some("Ubuntu.24.0"));
        assert!(!torrent_has_multiple_files(b));
        assert_eq!(torrent_info_name(b"garbage"), None);
        assert!(!torrent_has_multiple_files(b"garbage"));
        let utf = b"d4:infod4:name5:plain10:name.utf-87:foo.mkvee";
        assert_eq!(torrent_info_name(utf).as_deref(), Some("foo.mkv"));
        let multi = b"d4:infod5:filesld6:lengthi10e4:pathl5:a.mkveed6:lengthi20e4:pathl5:b.mkveee4:name4:Showee";
        assert!(torrent_has_multiple_files(multi));
        let single_in_list = b"d4:infod5:filesld6:lengthi10e4:pathl5:a.mkveee4:name4:Showee";
        assert!(!torrent_has_multiple_files(single_in_list));
        let (name, files) = torrent_file_list(multi).unwrap();
        assert_eq!(name, "Show");
        assert_eq!(files, vec![("a.mkv".to_string(), 10), ("b.mkv".to_string(), 20)]);
        let (sname, sfiles) = torrent_file_list(b).unwrap();
        assert_eq!(sname, "Ubuntu.24.0");
        assert_eq!(sfiles, vec![("Ubuntu.24.0".to_string(), 123)]);
        assert_eq!(torrent_file_list(b"garbage"), None);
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
    fn update_options_json_preserves_proxy_config() {
        let dir = std::env::temp_dir().join(format!("rf-hd-opts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let initial = json!({
            "maxDownloadLimit": 1000,
            "maxUploadLimit": 2000,
            "proxy": { "mode": "manual", "url": "socks5h://127.0.0.1:7897", "password": "dpapi:abc" }
        });
        std::fs::write(dir.join("options.json"), serde_json::to_vec_pretty(&initial).unwrap()).unwrap();
        update_options_json(&dir, "maxDownloadLimit", 4096);
        update_options_json(&dir, "maxUploadLimit", 512);
        let after: Value = serde_json::from_slice(&std::fs::read(dir.join("options.json")).unwrap()).unwrap();
        assert_eq!(after["maxDownloadLimit"], 4096);
        assert_eq!(after["maxUploadLimit"], 512);
        assert_eq!(after["proxy"]["mode"], "manual");
        assert_eq!(after["proxy"]["password"], "dpapi:abc");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stable_path_hash_normalizes_slashes_and_case() {
        assert_eq!(stable_path_hash(Path::new(r"C:\Users\Test\HD\")), stable_path_hash(Path::new("c:/users/test/hd")));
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
        let mut info = crate::addons::AddonInfo { id: ID.into(), name: "HyperDownload".into(), version: "0.1.0".into(), license: "MIT".into(), source: String::new(), extension: None, files: Default::default(), experimental: false, by: None, author: None, icon: None, summary: None, description: None, usage: None, screenshots: Vec::new(), uninstall: None };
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
