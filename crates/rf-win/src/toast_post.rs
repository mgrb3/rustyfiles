//! Our own toast notifications (Ferry's questions and arrivals). `toasts` reads other programs' notifications; this module posts ours.
//!
//! Windows shows a toast only for an AppUserModelID that a Start menu shortcut carries: the installed app has one (Velopack's
//! shortcut, `velopack.rustyfiles`), a build run from the source tree has none, and then [`show`] fails and the caller asks in a
//! window of its own instead. It fails too when the user turned notifications off for us or altogether.
//!
//! The buttons' answers come back through the toast's Activated event while this process runs. There is no COM activator, so a
//! click after the process ended does nothing (Ferry's questions live only while it runs anyway).
//!
//! Every text that goes into the toast is escaped: device and file names come from other machines and must never be read as XML.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, LazyLock, Mutex, mpsc};

use windows::Data::Xml::Dom::XmlDocument;
use windows::Foundation::TypedEventHandler;
use windows::UI::Notifications::{NotificationSetting, ToastActivatedEventArgs, ToastDismissedEventArgs, ToastFailedEventArgs, ToastNotification, ToastNotificationManager};
use windows::core::{HSTRING, IInspectable, Interface};

const GROUP: &str = "rustyfiles";

/// The toasts shown and not yet taken away, by `(app_id, tag)`: kept so their Activated handlers stay alive (capped to prevent leaks).
const MAX_LIVE: usize = 32;

struct LiveEntry {
    #[allow(dead_code)]
    toast: ToastNotification,
    stays: bool,
}

struct LiveState {
    map: HashMap<(String, String), LiveEntry>,
    order: VecDeque<(String, String)>,
}

static LIVE: LazyLock<Mutex<LiveState>> = LazyLock::new(|| {
    Mutex::new(LiveState {
        map: HashMap::new(),
        order: VecDeque::new(),
    })
});

type WorkerJob = Box<dyn FnOnce() + Send + 'static>;

/// Single persistent MTA worker thread so COM toast objects kept in `LIVE` live in a stable apartment
/// and callers on the GPUI STA thread never churn threads or pump window messages.
fn worker_tx() -> &'static Mutex<mpsc::Sender<WorkerJob>> {
    static TX: LazyLock<Mutex<mpsc::Sender<WorkerJob>>> = LazyLock::new(|| {
        let (tx, rx) = mpsc::channel::<WorkerJob>();
        let _ = std::thread::Builder::new().name("rf-toast-mta".into()).spawn(move || {
            unsafe {
                let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
            }
            while let Ok(job) = rx.recv() {
                job();
            }
        });
        Mutex::new(tx)
    });
    &TX
}

fn run_on_mta<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> Option<R> {
    let (done_tx, done_rx) = mpsc::sync_channel(1);
    let job: WorkerJob = Box::new(move || {
        let _ = done_tx.send(f());
    });
    let tx = worker_tx().lock().unwrap_or_else(|e| e.into_inner()).clone();
    tx.send(job).ok()?;
    done_rx.recv().ok()
}

pub struct Button {
    pub label: String,
    /// What `on_activate` gets when it is pressed.
    pub argument: String,
}

/// What a toast says and offers.
pub struct Toast<'a> {
    /// Names it: a later toast with the same tag replaces it, [`remove`] takes it away.
    pub tag: &'a str,
    pub title: &'a str,
    pub lines: &'a [&'a str],
    /// What `on_activate` gets for a click on the toast itself.
    pub launch: &'a str,
    pub buttons: &'a [Button],
    /// Stays on screen until it is answered (a question), instead of going to the notification list after a few seconds.
    pub stays: bool,
}

/// Shows a toast. `on_activate` (called on a thread of Windows') gets the argument of the button pressed, or `launch`.
pub fn show(app_id: &str, toast: &Toast, on_activate: impl Fn(String) + Send + Sync + 'static) -> windows::core::Result<()> {
    show_with_sound(app_id, toast, false, on_activate)
}

fn clamp_tag(tag: &str) -> String {
    // Windows rejects toast tags longer than 64 characters.
    tag.chars().take(64).collect()
}

/// Shows a toast with optional silent mode (suppresses Windows notification sound when `silent` is true).
pub fn show_with_sound(app_id: &str, toast: &Toast, silent: bool, on_activate: impl Fn(String) + Send + Sync + 'static) -> windows::core::Result<()> {
    show_with_options(app_id, toast, silent, None, on_activate, None)
}

/// Shows a toast with optional silent mode, `appLogoOverride` image URI, and optional `on_done` callback
/// fired once when the toast is dismissed or fails (so one-shot helper processes can exit right away).
pub fn show_with_options(
    app_id: &str,
    toast: &Toast,
    silent: bool,
    app_logo: Option<&str>,
    on_activate: impl Fn(String) + Send + Sync + 'static,
    on_done: Option<Box<dyn FnOnce() + Send + Sync>>,
) -> windows::core::Result<()> {
    let app_id = app_id.to_string();
    let tag = clamp_tag(toast.tag);
    let stays = toast.stays;
    let xml = xml_with_options(toast, silent, app_logo);
    run_on_mta(move || show_xml(&app_id, &tag, &xml, stays, on_activate, on_done))
        .unwrap_or_else(|| Err(windows::core::Error::from_hresult(windows::Win32::Foundation::E_UNEXPECTED)))
}

fn remove_live_entry(key: &(String, String)) {
    let mut live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    live.map.remove(key);
    live.order.retain(|k| k != key);
}

fn show_xml(
    app_id: &str,
    tag: &str,
    xml: &str,
    stays: bool,
    on_activate: impl Fn(String) + Send + Sync + 'static,
    on_done: Option<Box<dyn FnOnce() + Send + Sync>>,
) -> windows::core::Result<()> {
    let notifier = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(app_id))?;
    if notifier.Setting()? != NotificationSetting::Enabled {
        return Err(windows::core::Error::from_hresult(windows::Win32::Foundation::E_ACCESSDENIED));
    }
    let doc = XmlDocument::new()?;
    doc.LoadXml(&HSTRING::from(xml))?;
    let n = ToastNotification::CreateToastNotification(&doc)?;
    n.SetTag(&HSTRING::from(tag))?;
    n.SetGroup(&HSTRING::from(GROUP))?;
    let key = (app_id.to_string(), tag.to_string());
    let done = Arc::new(Mutex::new(on_done));
    let done_act = done.clone();
    let key_act = key.clone();
    n.Activated(&TypedEventHandler::<ToastNotification, IInspectable>::new(move |_, args| {
        if let Some(args) = args.as_ref()
            && let Ok(args) = args.cast::<ToastActivatedEventArgs>()
            && let Ok(a) = args.Arguments()
        {
            on_activate(a.to_string());
        }
        remove_live_entry(&key_act);
        if let Some(cb) = done_act.lock().unwrap_or_else(|e| e.into_inner()).take() {
            cb();
        }
        Ok(())
    }))?;
    let done_dis = done.clone();
    let key_dis = key.clone();
    let _ = n.Dismissed(&TypedEventHandler::<ToastNotification, ToastDismissedEventArgs>::new(move |_, _| {
        remove_live_entry(&key_dis);
        if let Some(cb) = done_dis.lock().unwrap_or_else(|e| e.into_inner()).take() {
            cb();
        }
        Ok(())
    }));
    let key_fail = key.clone();
    let _ = n.Failed(&TypedEventHandler::<ToastNotification, ToastFailedEventArgs>::new(move |_, _| {
        remove_live_entry(&key_fail);
        if let Some(cb) = done.lock().unwrap_or_else(|e| e.into_inner()).take() {
            cb();
        }
        Ok(())
    }));
    notifier.Show(&n)?;
    let mut live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    live.order.retain(|k| k != &key);
    while live.map.len() >= MAX_LIVE {
        // Evict transient notifications before persistent reminder questions (`stays == true`).
        let victim = live
            .order
            .iter()
            .position(|k| live.map.get(k).is_some_and(|e| !e.stays))
            .and_then(|idx| live.order.remove(idx))
            .or_else(|| live.order.pop_front());
        if let Some(old_key) = victim {
            live.map.remove(&old_key);
        } else {
            break;
        }
    }
    live.order.push_back(key.clone());
    live.map.insert(key, LiveEntry { toast: n, stays });
    Ok(())
}

/// Takes a toast away (answered elsewhere, or no longer asked). Fire-and-forget on the MTA worker.
pub fn remove(app_id: &str, tag: &str) {
    let app_id = app_id.to_string();
    let tag = clamp_tag(tag);
    let tx = worker_tx().lock().unwrap_or_else(|e| e.into_inner()).clone();
    let _ = tx.send(Box::new(move || {
        let key = (app_id.clone(), tag.clone());
        remove_live_entry(&key);
        if let Ok(history) = ToastNotificationManager::History() {
            let _ = history.RemoveGroupedTagWithId(&HSTRING::from(tag), &HSTRING::from(GROUP), &HSTRING::from(app_id));
        }
    }));
}

/// The toast's XML (`ToastGeneric`). Pure, for the tests.
pub fn xml(t: &Toast) -> String {
    xml_with_options(t, false, None)
}

/// The toast's XML (`ToastGeneric`), adding `<audio silent="true"/>` when `silent` is true. Pure.
pub fn xml_with_sound(t: &Toast, silent: bool) -> String {
    xml_with_options(t, silent, None)
}

/// The toast's XML (`ToastGeneric`), with optional silent audio and `appLogoOverride` image URI. Pure.
pub fn xml_with_options(t: &Toast, silent: bool, app_logo: Option<&str>) -> String {
    let mut s = String::new();
    s.push_str(&format!(r#"<toast launch="{}""#, escape(t.launch)));
    if t.stays {
        s.push_str(r#" scenario="reminder""#);
    }
    s.push_str(r#"><visual><binding template="ToastGeneric">"#);
    if let Some(logo) = app_logo.filter(|u| !u.is_empty()) {
        s.push_str(&format!(r#"<image placement="appLogoOverride" src="{}" hint-crop="none"/>"#, escape(logo)));
    }
    s.push_str(&format!("<text>{}</text>", escape(t.title)));
    for line in t.lines.iter().take(2) {
        s.push_str(&format!("<text>{}</text>", escape(line)));
    }
    s.push_str("</binding></visual>");
    if silent {
        s.push_str(r#"<audio silent="true"/>"#);
    } else {
        s.push_str(r#"<audio src="ms-winsoundevent:Notification.Default"/>"#);
    }
    if !t.buttons.is_empty() {
        s.push_str("<actions>");
        for b in t.buttons.iter().take(5) {
            s.push_str(&format!(r#"<action content="{}" arguments="{}" activationType="foreground"/>"#, escape(&b.label), escape(&b.argument)));
        }
        s.push_str("</actions>");
    }
    s.push_str("</toast>");
    s
}

/// XML text and attribute escaping. Control characters (other than tab) are dropped: XML 1.0 has no place for them.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_from_other_machines_cannot_break_out_of_the_xml() {
        let evil = r#"Mac"/><action content="x" arguments="ferry:yes:1"/><text>"#;
        let t = Toast {
            tag: "q",
            title: evil,
            lines: &["a & b <c>", "it's"],
            launch: "ferry:open:q",
            buttons: &[Button { label: "Kabul et".into(), argument: "ferry:yes:q".into() }],
            stays: true,
        };
        let x = xml(&t);
        assert_eq!(x.matches("<action ").count(), 1, "{x}");
        assert!(x.contains("Mac&quot;/&gt;&lt;action"), "{x}");
        assert!(x.contains("a &amp; b &lt;c&gt;") && x.contains("it&apos;s"), "{x}");
        assert!(x.contains(r#"scenario="reminder""#));
        // and Windows' own parser takes it
        let doc = XmlDocument::new().unwrap();
        doc.LoadXml(&HSTRING::from(x)).unwrap();
    }

    #[test]
    fn control_characters_are_dropped() {
        assert_eq!(escape("a\u{0}b\u{1b}c\td"), "abc\td");
    }

    #[test]
    fn app_logo_override_xml_parses_cleanly() {
        let t = Toast {
            tag: "hd-done-1",
            title: "Download complete",
            lines: &["file.zip"],
            launch: "folder:C:\\Downloads\\file.zip",
            buttons: &[Button { label: "Show in folder".into(), argument: "folder:C:\\Downloads\\file.zip".into() }],
            stays: false,
        };
        let x = xml_with_options(&t, true, Some("file:///C:/Users/Test/128.png"));
        assert!(x.contains(r#"placement="appLogoOverride""#), "{x}");
        assert!(x.contains(r#"<audio silent="true"/>"#), "{x}");
        let doc = XmlDocument::new().unwrap();
        doc.LoadXml(&HSTRING::from(x)).unwrap();

        let x_sound = xml_with_options(&t, false, Some("file:///C:/Users/Test/128.png"));
        assert!(x_sound.contains(r#"<audio src="ms-winsoundevent:Notification.Default"/>"#), "{x_sound}");
        let doc2 = XmlDocument::new().unwrap();
        doc2.LoadXml(&HSTRING::from(x_sound)).unwrap();
    }
}
