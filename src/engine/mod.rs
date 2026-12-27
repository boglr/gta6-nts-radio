//! Everything that knows a game address lives under `engine`. All addresses
//! are RVAs into the Xbox Series 1.0.2.1 image and each function site carries
//! the first bytes of its prologue; `verify()` refuses to do anything if any of
//! them moved (a game update), so the plugin stands down instead of crashing.

pub mod deck;
pub mod hooks;
pub mod labels;
pub mod logo;
pub mod mem;
pub mod radio;
pub mod world;

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// (RVA, expected prologue bytes)
pub struct Site {
    pub name: &'static str,
    pub rva: u64,
    pub prologue: &'static [u8],
}

pub const fn site(name: &'static str, rva: u64, prologue: &'static [u8]) -> Site {
    Site { name, rva, prologue }
}

/// Counts detours currently running game-side code of ours, so unload can wait.
/// Used by the deck and picker detours (a few calls per frame); the text
/// lookup detour runs far more often and stays out of it.
pub static INFLIGHT: AtomicU32 = AtomicU32::new(0);

pub fn in_detour<R: Default>(run: impl FnOnce() -> R) -> R {
    INFLIGHT.fetch_add(1, Ordering::SeqCst);
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)).unwrap_or_default();
    INFLIGHT.fetch_sub(1, Ordering::SeqCst);
    r
}

/// The original behind one of our hooks, for use inside its detour. A hook
/// goes live a moment before its original is stored; a thread that enters the
/// detour in that instant waits here instead of calling a null pointer.
#[inline(always)]
pub fn original_of(slot: &AtomicU64) -> u64 {
    let mut at = slot.load(Ordering::Relaxed);
    while at == 0 {
        std::hint::spin_loop();
        at = slot.load(Ordering::Acquire);
    }
    at
}

/// After the hooks are removed: lets every thread that was inside a detour
/// leave it. The cheap pass-through paths (text lookup, station by hash) are
/// not counted, so there is a short unconditional pause first.
pub fn wait_for_detours(max_ms: u64) {
    std::thread::sleep(std::time::Duration::from_millis(50));
    let until = std::time::Instant::now() + std::time::Duration::from_millis(max_ms);
    while INFLIGHT.load(Ordering::SeqCst) != 0 && std::time::Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// Checks every function site we call or hook. Returns the first mismatch.
pub fn verify(base: u64) -> Result<(), String> {
    mem::set_base(base);
    // The text lookup is checked by `labels` itself: another mod's jump there is allowed (we chain).
    let all = radio::SITES.iter().chain(deck::SITES.iter()).chain(world::SITES.iter());
    for s in all {
        if s.prologue.is_empty() {
            // Data site: only has to be readable and non-zero.
            if mem::read::<u64>(mem::rva(s.rva)).is_none_or(|v| v == 0) {
                return Err(format!("{} at +{:#x} is unreadable or empty", s.name, s.rva));
            }
            continue;
        }
        if !mem::starts_with(mem::rva(s.rva), s.prologue) {
            let found = mem::read_bytes(mem::rva(s.rva), s.prologue.len()).map(|b| b.iter().map(|x| format!("{x:02x}")).collect::<Vec<_>>().join(" ")).unwrap_or_else(|| "unreadable".into());
            return Err(format!("{} at +{:#x} does not match this game build (found {found})", s.name, s.rva));
        }
    }
    Ok(())
}

/// Jenkins one-at-a-time, lowercase, as the game hashes names.
pub fn joaat(text: &str) -> u32 {
    let mut h: u32 = 0;
    for b in text.bytes() {
        h = h.wrapping_add(b.to_ascii_lowercase() as u32);
        h = h.wrapping_add(h << 10);
        h ^= h >> 6;
    }
    h = h.wrapping_add(h << 3);
    h ^= h >> 11;
    h.wrapping_add(h << 15)
}

#[cfg(test)]
mod tests {
    #[test]
    fn joaat_known_value() {
        assert_eq!(super::joaat("adder"), 0xB779A091);
        assert_eq!(super::joaat("ADDER"), 0xB779A091);
    }
}
