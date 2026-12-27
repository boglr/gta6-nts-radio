//! Logging: every line goes to ViceHook.log (prefixed) and to nts_radio.log
//! next to the plugin, so a bug report can be made without the game open.

use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

static FILE: OnceLock<Mutex<Option<std::fs::File>>> = OnceLock::new();
static VERBOSE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn init(folder: &std::path::Path, verbose: bool) {
    VERBOSE.store(verbose, std::sync::atomic::Ordering::Relaxed);
    let path: PathBuf = folder.join("nts_radio.log");
    let file = std::fs::OpenOptions::new().create(true).append(true).open(path).ok();
    let _ = FILE.set(Mutex::new(file));
    info(&format!("---- nts_radio {} starting ----", env!("CARGO_PKG_VERSION")));
}

fn stamp() -> String {
    let ms = unsafe { crate::win::GetTickCount64() };
    format!("{:>8}.{:03}", ms / 1000, ms % 1000)
}

pub fn info(text: &str) {
    crate::vh::log(text);
    if let Some(m) = FILE.get() {
        if let Ok(mut guard) = m.lock() {
            if let Some(f) = guard.as_mut() {
                let _ = writeln!(f, "{} {}", stamp(), text);
                let _ = f.flush();
            }
        }
    }
}

/// Check this before building a message that is only for verbose logs, so
/// nothing is formatted (or written from a game thread) when it is off.
pub fn is_verbose() -> bool {
    VERBOSE.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn warn(text: &str) {
    info(&format!("WARN {text}"));
}
