//! Finding pictures by the text in them, when the setting is on: a thread of its own goes over the folders where pictures are kept
//! (Pictures, Desktop, Downloads), a while after the start and then every quarter of an hour. `rf_win::pictext` has the rest.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use parking_lot::Mutex;

/// How long after it is asked for the first pass begins (a start of Windows has other work), and the time between two.
const FIRST: Duration = Duration::from_secs(45);
const AGAIN: Duration = Duration::from_secs(15 * 60);

/// The thread's stop, while there is one.
static RUNNING: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);

/// Whether what an earlier run of the program left was looked for, with the setting off.
static CLEARED: AtomicBool = AtomicBool::new(false);

fn file() -> Option<PathBuf> {
    rf_settings::local_data_dir().map(|d| d.join("picture-texts.json"))
}

fn folders() -> Vec<PathBuf> {
    // (a test copy looks at a folder of its own, not at the user's pictures)
    if let Some(only) = std::env::var_os("RUSTYFILES_PICTURE_TEXTS_IN") {
        return vec![only.into()];
    }
    [dirs::picture_dir(), dirs::desktop_dir(), dirs::download_dir()].into_iter().flatten().collect()
}

/// The setting as it is now: starts the thread, or ends it and forgets what it read.
pub fn sync(on: bool) {
    // (DirectLook and the Dock have the same settings and leave this to the main program; a test must not touch the user's file)
    if cfg!(test) || crate::background::side_process() {
        return;
    }
    let mut running = RUNNING.lock();
    match (on, running.is_some()) {
        (true, false) => {
            let stop = Arc::new(AtomicBool::new(false));
            let mine = stop.clone();
            if std::thread::Builder::new().name("rf-picture-texts".into()).spawn(move || run(&mine)).is_ok() {
                *running = Some(stop);
            }
        }
        (false, _) => {
            let ran = running.take().map(|stop| stop.store(true, Ordering::Relaxed)).is_some();
            // (every change of any setting comes by here)
            if (!CLEARED.swap(true, Ordering::Relaxed) || ran)
                && let Some(file) = file()
            {
                std::thread::spawn(move || rf_win::pictext::forget(&file));
            }
        }
        _ => {}
    }
}

fn run(stop: &AtomicBool) {
    rf_win::pictext::quiet_thread();
    let Some(file) = file() else { return };
    let first = std::env::var("RUSTYFILES_PICTURE_TEXTS_AFTER").ok().and_then(|s| s.parse().ok()).map_or(FIRST, Duration::from_secs);
    let mut wait = first;
    loop {
        for _ in 0..wait.as_millis() / 500 {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        let done = rf_win::pictext::pass(&file, &folders(), stop, &rf_win::pictext::on_mains);
        if done.read + done.gone > 0 {
            log::info!("picture texts: {} pictures, {} read, {} gone", done.pictures, done.read, done.gone);
        }
        wait = AGAIN;
    }
}

/// The pictures under `root` with the text, while the setting is on.
pub fn find(root: &Path, query: &str, most: usize) -> Vec<PathBuf> {
    if RUNNING.lock().is_none() {
        return Vec::new();
    }
    file().map(|f| rf_win::pictext::find(&f, root, query, most)).unwrap_or_default()
}
