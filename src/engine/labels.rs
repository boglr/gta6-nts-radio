//! Text for the wheel: station names and the "now playing" lines. The game
//! resolves text by key through one lookup function; we hook it (through the
//! host's hookInstall when it agrees, otherwise with the plugin's own hook;
//! prologue-checked either way, chaining behind another mod's jump if one is
//! there) and answer for the handful of keys we own. Everything else
//! goes straight to the original.
//!
//! The detour runs for every text lookup the game makes, so it is kept to a
//! scan of a small lock-free table: no locks, no hashing, no shared counters.
//!
//! A text entry is {vtable*, utf8*}. We copy a real entry's vtable and replace
//! its first slot (the destructor) with a `mov rax,rcx; ret` stub, so the game
//! can never free one of ours.
//!
//! Keys: the station name key is joaat("NTS_RADIO_<ch>_NAME"). Song text keys
//! come from a numeric id the deck's title array holds: the game asks for
//! "<id>S" (title) and "<id>A" (artist). The id alternates between two values
//! per station because the wheel only re-reads text when the id changes, and
//! so the lines on screen are never rewritten while they are shown.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};

use super::mem::{self, read, read_vec, rva, write_slice};
use crate::log;

const FN_FIND_TEXT: u64 = 0x0375_80D0;
const FIND_TEXT_PROLOGUE: [u8; 16] = [0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xec, 0x78];
/// A key the game always has; used to borrow a real entry's vtable and to keep
/// the original's internal state moving when we answer ourselves.
const SAMPLE_KEY: u32 = 0xF399_2334;
const VTABLE_SLOTS: usize = 8;
const NOOP_CODE: [u8; 4] = [0x48, 0x89, 0xc8, 0xc3];
const SONG_ID_BASE: u32 = 1_612_000_000;
const TEXT_MAX: usize = 0xff;
/// In use: two station names and, per station, title + artist for each of the
/// two alternating song ids (2 + 8). The rest is spare.
const SLOTS: usize = 12;
const ENTRY_BYTES: u64 = TEXT_MAX as u64 + 1 + 16;
const ARENA_SIZE: usize = 0x2000;

type FnFindText = unsafe extern "system" fn(u64, u64, u64, u64) -> u64;

/// key -> text object. Filled front to back and never reordered, so a reader
/// can stop at the first empty slot. The object is published before its key.
struct Slot {
    key: AtomicU32,
    object: AtomicU64,
}
static TABLE: [Slot; SLOTS] = [const { Slot { key: AtomicU32::new(0), object: AtomicU64::new(0) } }; SLOTS];
/// One bit per `key & 63` of every key in the table: most lookups that are not
/// ours are turned away by a single load and test.
static MASK: AtomicU64 = AtomicU64::new(0);

#[inline(always)]
fn lookup(key: u32) -> u64 {
    if MASK.load(Ordering::Relaxed) & (1u64 << (key & 63)) == 0 {
        return 0;
    }
    for slot in &TABLE {
        let k = slot.key.load(Ordering::Relaxed);
        if k == key {
            return slot.object.load(Ordering::Relaxed);
        }
        if k == 0 {
            break;
        }
    }
    0
}

/// Writer side (script thread only).
struct Texts {
    arena: u64,
    used: usize,
    strings: [u64; SLOTS],
}

const NOT_TRIED: u8 = 0;
const HOOKED: u8 = 1;
const FAILED: u8 = 2;
/// The hook is tried on this many settle passes before giving up for the session.
const INSTALL_ATTEMPTS: u8 = 3;

static TEXTS: Mutex<Option<Texts>> = Mutex::new(None);
static ORIGINAL: AtomicU64 = AtomicU64::new(0);
static HOOK_ID: AtomicU64 = AtomicU64::new(0);
static OWN_HOOK: Mutex<Option<super::hooks::Hook>> = Mutex::new(None);
static STATE: AtomicU8 = AtomicU8::new(NOT_TRIED);
static ATTEMPTS: AtomicU8 = AtomicU8::new(0);
static NOOP: OnceLock<u64> = OnceLock::new();

pub fn name_key(channel: u8) -> u32 {
    super::joaat(&format!("NTS_RADIO_{channel}_NAME"))
}

pub fn song_id(channel: u8, flip: u32) -> u32 {
    SONG_ID_BASE + channel as u32 * 2 + (flip & 1)
}

fn song_keys(id: u32) -> (u32, u32) {
    (super::joaat(&format!("{id}S")), super::joaat(&format!("{id}A")))
}

/// Executable `mov rax,rcx; ret`, shared by the text entries and the deck vtables.
pub fn noop_stub() -> Option<u64> {
    NOOP.get_or_init(|| {
        let Some(page) = crate::win::alloc_rwx(0x1000) else { return 0 };
        if !write_slice(page, &NOOP_CODE) {
            return 0;
        }
        page
    });
    NOOP.get().copied().filter(|p| *p != 0)
}

fn texts_init() -> Option<Texts> {
    // Borrow a real entry's vtable.
    let find: FnFindText = mem::game_func(FN_FIND_TEXT);
    let mut handle = [0u32, 0xffff_ffff];
    let sample = unsafe { find(handle.as_mut_ptr() as u64, SAMPLE_KEY as u64, 1, 0) };
    let table = read::<u64>(sample)?;
    let mut vtable = read_vec::<u64>(table, VTABLE_SLOTS)?;
    vtable[0] = noop_stub()?;
    let arena = crate::win::alloc_rw(ARENA_SIZE)?;
    write_slice(arena, &vtable).then_some(())?;
    Some(Texts { arena, used: 0, strings: [0; SLOTS] })
}

/// True once the hook is in.
pub fn hooked() -> bool {
    STATE.load(Ordering::Relaxed) == HOOKED
}

/// True once the hook was refused for good: nothing is retried or logged after
/// that, the wheel simply shows no text for our stations this session.
pub fn failed() -> bool {
    STATE.load(Ordering::Relaxed) == FAILED
}

/// Sets the text for `key`; installs the hook on first use.
pub fn set(key: u32, text: &str) -> bool {
    if failed() || key == 0 {
        return false;
    }
    let mut guard = TEXTS.lock().unwrap_or_else(|p| p.into_inner());
    if guard.is_none() {
        *guard = texts_init();
        if guard.is_none() {
            log::warn("could not borrow a text entry from the game: no station names");
            STATE.store(FAILED, Ordering::SeqCst);
            return false;
        }
    }
    let texts = guard.as_mut().unwrap();
    let mut bytes = [0u8; TEXT_MAX + 1];
    let mut cut = text.len().min(TEXT_MAX);
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    bytes[..cut].copy_from_slice(&text.as_bytes()[..cut]);

    let existing = (0..texts.used).find(|i| TABLE[*i].key.load(Ordering::Relaxed) == key);
    match existing {
        Some(i) => {
            if !write_slice(texts.strings[i], &bytes[..cut + 1]) {
                return false;
            }
        }
        None => {
            if texts.used >= SLOTS {
                return false;
            }
            let i = texts.used;
            let string = texts.arena + 0x100 + i as u64 * ENTRY_BYTES;
            let object = string + TEXT_MAX as u64 + 1;
            if !write_slice(string, &bytes[..cut + 1]) || !write_slice(object, &[texts.arena, string]) {
                return false;
            }
            texts.strings[i] = string;
            TABLE[i].object.store(object, Ordering::Release);
            TABLE[i].key.store(key, Ordering::Release);
            texts.used += 1;
        }
    }
    MASK.fetch_or(1u64 << (key & 63), Ordering::Release);
    drop(guard);
    if STATE.load(Ordering::Relaxed) == NOT_TRIED {
        return install();
    }
    true
}

pub fn set_name(channel: u8, name: &str) -> bool {
    set(name_key(channel), name)
}

/// Updates the song lines: writes both keys for the id that is not on screen,
/// then switches the deck's title id so the wheel refetches.
pub fn set_song(blk: u64, channel: u8, title: &str, artist: &str) -> bool {
    let titles = blk + super::radio::block::TITLES;
    let shown: u32 = read(titles + 4).unwrap_or(song_id(channel, 0));
    let next = song_id(channel, (shown.wrapping_sub(SONG_ID_BASE) & 1) ^ 1);
    let (title_key, artist_key) = song_keys(next);
    set(title_key, title) && set(artist_key, artist) && mem::write(titles + 4, next)
}

fn install() -> bool {
    let fail = |why: &str| {
        let attempt = ATTEMPTS.fetch_add(1, Ordering::SeqCst) + 1;
        if attempt >= INSTALL_ATTEMPTS {
            log::warn(&format!("{why}; the wheel shows no text for the NTS stations"));
            STATE.store(FAILED, Ordering::SeqCst);
        }
        false
    };
    let at = rva(FN_FIND_TEXT);
    let Some(code) = mem::read_bytes(at, 16) else {
        return fail("text lookup is unreadable");
    };
    // Untouched prologue, or a jump another mod (VISE, a radio mod) put there:
    // in the second case we chain behind it by hooking the jump itself.
    let behind = super::hooks::jump_destination(at, &code);
    let expected: &[u8] = match behind {
        _ if code == FIND_TEXT_PROLOGUE => &FIND_TEXT_PROLOGUE,
        Some((_, len)) => &code[..len],
        None => {
            let found = code.iter().map(|x| format!("{x:02x}")).collect::<Vec<_>>().join(" ");
            return fail(&format!("text lookup has an unknown prologue ({found})"));
        }
    };
    let chained = behind.is_some();
    let module = crate::MODULE.load(Ordering::SeqCst) as *mut c_void;
    let detour = on_find_text as unsafe extern "system" fn(u64, u64, u64, u64) -> u64 as usize as u64;
    let note = if chained { " (chained behind another mod's jump)" } else { "" };
    // 1. Through the host (ViceHook's hookInstall), when it has one and agrees.
    if crate::vh::has_export("hookInstall") {
        if let Some(id) = crate::vh::hook(module, at, detour, expected, &ORIGINAL) {
            HOOK_ID.store(id as u64, Ordering::SeqCst);
            STATE.store(HOOKED, Ordering::SeqCst);
            log::info(&format!("text lookup hooked{note}"));
            return true;
        }
    }
    // 2. Our own hook. VISE's bridge has no usable hookInstall for this site.
    //    The first six bytes of the untouched prologue are three whole pushes.
    let own = match behind {
        Some(_) => super::hooks::install_behind_jump(at, detour),
        None => super::hooks::install(at, detour, &FIND_TEXT_PROLOGUE[..6]),
    };
    match own {
        Some(hook) => {
            ORIGINAL.store(hook.original, Ordering::SeqCst);
            *OWN_HOOK.lock().unwrap_or_else(|p| p.into_inner()) = Some(hook);
            STATE.store(HOOKED, Ordering::SeqCst);
            log::info(&format!("text lookup hooked by the plugin itself{note}"));
            true
        }
        None => fail("the text lookup could not be hooked"),
    }
}

pub fn uninstall() {
    let id = HOOK_ID.swap(0, Ordering::SeqCst);
    if id != 0 {
        let _ = crate::vh::hookRemove(id as i32);
    }
    if let Some(hook) = OWN_HOOK.lock().unwrap_or_else(|p| p.into_inner()).take() {
        let _ = super::hooks::remove(&hook);
    }
    // ORIGINAL stays: a thread that entered the detour just before the hook
    // was removed still needs it. Our keys stop answering.
    MASK.store(0, Ordering::SeqCst);
    STATE.store(NOT_TRIED, Ordering::SeqCst);
}

/// Runs for every text lookup in the game. Not ours (almost always): one
/// table scan, then the original. No locks, no counters, nothing that can panic.
unsafe extern "system" fn on_find_text(ctx: u64, key: u64, flag: u64, out: u64) -> u64 {
    let original: FnFindText = mem::func(super::original_of(&ORIGINAL));
    let k = key as u32;
    let object = lookup(k);
    if object == 0 {
        return unsafe { original(ctx, k as u64, flag, out) };
    }
    // Let the original run once for a real key so its bookkeeping stays sane.
    unsafe { original(ctx, SAMPLE_KEY as u64, 1, out) };
    object
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn song_ids_alternate_and_never_collide_between_channels() {
        assert_ne!(song_id(1, 0), song_id(1, 1));
        assert_ne!(song_id(1, 1), song_id(2, 0));
        assert_ne!(song_keys(song_id(1, 0)).0, song_keys(song_id(1, 1)).0);
    }

    #[test]
    fn every_entry_fits_the_arena() {
        assert!(0x100 + SLOTS as u64 * ENTRY_BYTES <= ARENA_SIZE as u64);
        assert!(VTABLE_SLOTS * 8 <= 0x100);
    }

    #[test]
    fn lookup_finds_published_keys_and_ignores_everything_else() {
        assert_eq!(lookup(0xDEAD_BEEF), 0);
        assert_eq!(lookup(0), 0);
        for (i, (key, object)) in [(0xDEAD_BEEFu32, 0x1000u64), (0x1234_5678, 0x2000)].into_iter().enumerate() {
            TABLE[i].object.store(object, Ordering::Release);
            TABLE[i].key.store(key, Ordering::Release);
            MASK.fetch_or(1u64 << (key & 63), Ordering::Release);
        }
        assert_eq!(lookup(0xDEAD_BEEF), 0x1000);
        assert_eq!(lookup(0x1234_5678), 0x2000);
        assert_eq!(lookup(0x0BAD_F00D), 0);
        // Same mask bit as a stored key, different key: the scan still says no.
        assert_eq!(lookup(0xDEAD_BEEF ^ 0x100), 0);
        assert_eq!(lookup(0), 0, "the empty key never matches an object");
        MASK.store(0, Ordering::Release);
        assert_eq!(lookup(0xDEAD_BEEF), 0, "nothing answers once the mask is cleared");
        TABLE[0].key.store(0, Ordering::Release);
        TABLE[1].key.store(0, Ordering::Release);
    }
}
