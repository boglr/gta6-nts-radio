//! NPC vehicles and venues: the game asks three pickers which station a driver,
//! a shop or a "no taste" driver should play. We detour all three, let the
//! original choose, and with `share` percent probability hand back one of our
//! stations instead. Answers are cached per asker for two seconds because some
//! places ask every frame. The detours allocate nothing and make no system
//! calls; a lookup that is not a "pick any station" ask goes straight through.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;

use super::mem::{self, rva};
use super::{in_detour, original_of, site, Site};
use crate::log;

const FN_PICK_FOR_GENRE: u64 = 0x0195_F6C0; // (radio*, genre*) -> station*
const FN_PICK_FROM_LIST: u64 = 0x007A_F4E0; // (radio*, weighted list*, bool) -> station*
const FN_STATION_BY_HASH: u64 = 0x009C_9040; // (radio*, hash) -> station*
const ANY_STATION_HASH: u32 = 0xEBE2_3568;

pub const SITES: [Site; 3] = [
    site("npc pick for genre", FN_PICK_FOR_GENRE, &[0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53]),
    site("npc pick from list", FN_PICK_FROM_LIST, &[0x55, 0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41]),
    site("station by hash", FN_STATION_BY_HASH, &[0x56, 0x48, 0x83, 0xEC, 0x20, 0x81, 0xFA, 0x68, 0x35]),
];

type FnPickGenre = unsafe extern "system" fn(u64, u64) -> u64;
type FnPickList = unsafe extern "system" fn(u64, u64, u8) -> u64;
type FnByHash = unsafe extern "system" fn(u64, u32) -> u64;

static ORIG_GENRE: AtomicU64 = AtomicU64::new(0);
static ORIG_LIST: AtomicU64 = AtomicU64::new(0);
static ORIG_HASH: AtomicU64 = AtomicU64::new(0);
static HOOKS: Mutex<Vec<i32>> = Mutex::new(Vec::new());
static OWN_HOOKS: Mutex<Vec<super::hooks::Hook>> = Mutex::new(Vec::new());
/// Percent per station.
static SHARE: AtomicU32 = AtomicU32::new(10);
static TRIED: AtomicBool = AtomicBool::new(false);
/// Our station blocks (0 = none).
pub static OURS: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
static RNG: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);

const CACHE_SLOTS: usize = 64;
const CACHE_TTL_MS: u64 = 2000;
struct CacheLine {
    key: AtomicU64,
    result: AtomicU64,
    at_ms: AtomicU64,
}
static CACHE: [CacheLine; CACHE_SLOTS] = [const { CacheLine { key: AtomicU64::new(0), result: AtomicU64::new(0), at_ms: AtomicU64::new(0) } }; CACHE_SLOTS];

pub fn set_ours(blocks: &[u64]) {
    for (i, slot) in OURS.iter().enumerate() {
        slot.store(blocks.get(i).copied().unwrap_or(0), Ordering::SeqCst);
    }
}

/// Sets the share and, the first time it is above zero, hooks the pickers.
/// With a share of 0 from the start the game's pickers are never touched.
pub fn set_share(share: u32) {
    SHARE.store(share.min(100), Ordering::SeqCst);
    if share > 0 && !TRIED.swap(true, Ordering::SeqCst) {
        install(share);
    }
}

fn install(share: u32) -> bool {
    let module = crate::MODULE.load(Ordering::SeqCst) as *mut c_void;
    let mut ok = true;
    let targets: [(&str, u64, &[u8], u64, &AtomicU64); 3] = [
        ("npc pick for genre", FN_PICK_FOR_GENRE, SITES[0].prologue, on_pick_genre as unsafe extern "system" fn(u64, u64) -> u64 as usize as u64, &ORIG_GENRE),
        ("npc pick from list", FN_PICK_FROM_LIST, SITES[1].prologue, on_pick_list as unsafe extern "system" fn(u64, u64, u8) -> u64 as usize as u64, &ORIG_LIST),
        ("station by hash", FN_STATION_BY_HASH, SITES[2].prologue, on_by_hash as unsafe extern "system" fn(u64, u32) -> u64 as usize as u64, &ORIG_HASH),
    ];
    let have_host_hooks = crate::vh::has_export("hookInstall");
    let mut own = 0;
    for (name, at, prologue, detour, slot) in targets {
        if have_host_hooks {
            if let Some(id) = crate::vh::hook(module, rva(at), detour, prologue, slot) {
                if let Ok(mut h) = HOOKS.lock() {
                    h.push(id);
                }
                continue;
            }
        }
        // No hookInstall on this host (VISE bridge): our own 5-byte detour on
        // the verified, position-independent first instructions.
        let five = &prologue[..5];
        match super::hooks::install(rva(at), detour, five) {
            Some(hook) => {
                slot.store(hook.original, Ordering::SeqCst);
                if let Ok(mut h) = OWN_HOOKS.lock() {
                    h.push(hook);
                }
                own += 1;
            }
            None => {
                log::warn(&format!("{name} could not be hooked; NPC cars will only pick NTS by chance"));
                ok = false;
            }
        }
    }
    if ok {
        log::info(&format!("NPC station pickers hooked ({own} with the built-in detour), {share}% per NTS station"));
    }
    ok
}

pub fn uninstall() {
    if let Ok(mut h) = HOOKS.lock() {
        for id in h.drain(..) {
            let _ = crate::vh::hookRemove(id);
        }
    }
    if let Ok(mut h) = OWN_HOOKS.lock() {
        for hook in h.drain(..) {
            let _ = super::hooks::remove(&hook);
        }
    }
    // The originals stay set: a thread already inside a detour still needs them.
}

fn rand_u32() -> u32 {
    // xorshift64*
    let mut x = RNG.load(Ordering::Relaxed);
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    RNG.store(x, Ordering::Relaxed);
    (x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 32) as u32
}

fn now_ms() -> u64 {
    unsafe { crate::win::GetTickCount64() }
}

/// Which of `ours` (if any) a roll of 0..100 selects at `share` percent each.
fn pick(roll: u32, share: u32, ours: &[u64]) -> u64 {
    if share == 0 || ours.is_empty() {
        return 0;
    }
    let total = (share * ours.len() as u32).min(100);
    if roll < total { ours[(roll / share) as usize % ours.len()] } else { 0 }
}

/// Decide for one ask: keep the game's pick or swap in one of ours.
fn decide(asker: u64, original_pick: u64) -> u64 {
    let share = SHARE.load(Ordering::Relaxed);
    let both = [OURS[0].load(Ordering::Relaxed), OURS[1].load(Ordering::Relaxed)];
    let ours: &[u64] = match both {
        [0, 0] => return original_pick,
        [_, 0] => &both[..1],
        [0, _] => &both[1..],
        _ => &both,
    };
    if share == 0 {
        return original_pick;
    }
    let line = &CACHE[(asker as usize >> 4) % CACHE_SLOTS];
    let t = now_ms();
    if line.key.load(Ordering::Relaxed) == asker && t.saturating_sub(line.at_ms.load(Ordering::Relaxed)) < CACHE_TTL_MS {
        let cached = line.result.load(Ordering::Relaxed);
        if cached == 0 {
            return original_pick;
        }
        // Station blocks are never freed, so a cached one of ours is still valid.
        if ours.contains(&cached) {
            return cached;
        }
    }
    let result = pick(rand_u32() % 100, share, ours);
    line.key.store(asker, Ordering::Relaxed);
    line.result.store(result, Ordering::Relaxed);
    line.at_ms.store(t, Ordering::Relaxed);
    if result == 0 { original_pick } else { result }
}

/// Who is asking: no stable return address without inline asm, so the
/// arguments stand in for the asker.
#[inline]
fn asker_key(radio: u64, arg: u64) -> u64 {
    radio ^ arg.rotate_left(17)
}

unsafe extern "system" fn on_pick_genre(radio: u64, genre: u64) -> u64 {
    in_detour(|| {
        let original: FnPickGenre = mem::func(original_of(&ORIG_GENRE));
        let pick = unsafe { original(radio, genre) };
        decide(asker_key(radio, genre), pick)
    })
}

unsafe extern "system" fn on_pick_list(radio: u64, list: u64, flag: u8) -> u64 {
    in_detour(|| {
        let original: FnPickList = mem::func(original_of(&ORIG_LIST));
        let pick = unsafe { original(radio, list, flag) };
        decide(asker_key(radio, list), pick)
    })
}

unsafe extern "system" fn on_by_hash(radio: u64, hash: u32) -> u64 {
    let original: FnByHash = mem::func(original_of(&ORIG_HASH));
    // The game looks stations up by name all the time; only "any station" is ours to answer.
    if hash != ANY_STATION_HASH {
        return unsafe { original(radio, hash) };
    }
    in_detour(|| {
        let pick = unsafe { original(radio, hash) };
        decide(asker_key(radio, hash as u64 | 0xA000_0000_0000), pick)
    })
}

#[cfg(test)]
mod tests {
    use super::pick;

    #[test]
    fn each_station_gets_its_share_and_the_rest_stays_with_the_game() {
        let ours = [0x1000u64, 0x2000];
        let mut counts = [0u32; 3];
        for roll in 0..100 {
            match pick(roll, 10, &ours) {
                0x1000 => counts[0] += 1,
                0x2000 => counts[1] += 1,
                _ => counts[2] += 1,
            }
        }
        assert_eq!(counts, [10, 10, 80]);
    }

    #[test]
    fn one_station_or_no_share() {
        assert_eq!((0..100).filter(|r| pick(*r, 10, &[0x1000]) != 0).count(), 10);
        assert_eq!((0..100).filter(|r| pick(*r, 0, &[0x1000, 0x2000]) != 0).count(), 0);
        assert_eq!((0..100).filter(|r| pick(*r, 50, &[0x1000, 0x2000]) != 0).count(), 100);
        assert_eq!(pick(5, 10, &[]), 0);
    }
}
