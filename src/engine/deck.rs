//! Audio path: an endless track on the game's "outside audio" sound kind (the
//! one the game uses for TVs and films, which plays from a half-second buffer),
//! one deck per station, the deck's method table replaced per block so its
//! prepare/update/clear land here, and a game ring object we top up with the
//! channel's live audio from inside the game's own deck update. Because this is
//! a real station sound on the station's bus, doors, distance, interiors, the
//! music slider and NPC emitters all behave as for the game's stations.
//!
//! Address and layout facts (1.0.2.1) are in the constants; every function
//! site is prologue-checked by `engine::verify` before any of this runs.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use super::mem::{self, game_func, peek, read, read_vec, rva, write, write_slice};
use super::radio::{block, S_BUS, S_DECK_COUNT, S_DECKS, S_TIMER};
use super::{in_detour, site, Site};
use crate::log;

// ---- game functions ----------------------------------------------------------
const FN_DECK_CONSTRUCT: u64 = 0x0117_43C0;
const FN_DECK_SETUP: u64 = 0x011B_0A90;
const FN_DECK_START: u64 = 0x011B_0AE0;
const FN_REQUEST_INIT: u64 = 0x009B_2EC0;
const FN_RECORDS: u64 = 0x04DD_B100;
const FN_RECORD_FIND: u64 = 0x04E7_E0F0;
const FN_RECORD_HASH: u64 = 0x04E6_6270;
const FN_SETUP_INIT: u64 = 0x052B_3070;
const FN_SETUP_TAG: u64 = 0x052B_3020;
const FN_SETUP_RELEASE: u64 = 0x04DE_1380;
const FN_CATEGORY_FIND: u64 = 0x0520_AEF0;
const FN_SOUND_CREATE: u64 = 0x0149_E6E0;
const FN_SOUND_FIND: u64 = 0x04DA_31B0;
const FN_SOUND_ATTACH: u64 = 0x01AD_06B0;
const FN_SOURCE_FIND: u64 = 0x04DA_95F0;
const FN_LOCK: u64 = 0x0000_4B40;
const FN_UNLOCK: u64 = 0x04D9_DAB0;
const FN_RING_CONSTRUCT: u64 = 0x04EE_9870;
const FN_RING_BUILD: u64 = 0x04EE_9AE0;
const FN_RING_CLEAR: u64 = 0x04EE_9B80;

// ---- data --------------------------------------------------------------------
const DECK_VTABLE_RVA: u64 = 0x061D_A120;
const DECK_METHODS: usize = 27;
const VT_DESTROY: usize = 0;
const VT_PREPARE: usize = 7;
const VT_UPDATE: usize = 11;
const VT_CLEAR: usize = 25;

const D_START: u64 = 0x80;
const D_PLAY_STATE: u64 = 0x94;
const D_BUS: u64 = 0x9c;
const D_TITLE_COUNTS: u64 = 0xb8;
const D_TITLES: u64 = 0xc0;
const D_VOLUME_DB: u64 = 0x210;
const D_LOCK: u64 = 0x2d0;
const D_CATEGORY: u64 = 0x2f0;
const D_TRACK: u64 = 0x2f8;
const D_SOUND_HANDLE: u64 = 0x340;
const D_LENGTH: u64 = 0x350;
const PLAYING: u32 = 2;
const ENDLESS_SECONDS: f64 = 1_000_000.0;

const SETUP_SIZE: usize = 0x400;
const SU_VOLUME: u64 = 0x14c;
const SU_CATEGORY: u64 = 0x2e0;
const SU_KIND: u64 = 0x308;
const SU_TAGS: u64 = 0x37a;
const SU_STATION: u64 = 0x384;
const SU_CONTEXT: u64 = 0x391;
const SU_SUBMIXES: u64 = 0x394;
const SU_FLAGS: u64 = 0x396;
const CONTEXT_BYTE_RVA: u64 = 0x06D8_2750;
const KIND_RADIO: u32 = 2;
const FLAG_RADIO: u8 = 0x20;
const SUBMIX_STATION_BASE: u32 = 0x5b;
const BASE_CATEGORY_HASH: u32 = 0x44E2_1C90;
const SILENT_DB: f32 = -100.0;

const SND_RECORD: u64 = 0x18;
const SND_BUCKET: u64 = 0x7e;
const SND_CHILDREN: u64 = 0xb4;
const SND_SOURCE_ID: u64 = 0x108;
const SND_SIZE: u64 = 0x260;
const BUCKETS_RVA: u64 = 0x0AB7_3AA0;
const BUCKET_SIZE: u64 = 0x8ad0;
const BUCKET_SOUNDS: u64 = 0x8ab8;
const VOICE_RECORD_KIND: u8 = 0x11;
const VOICE_SIDE: u64 = 0x1f8;
const SRC_RING: u64 = 0x50;
const SRC_BLOCK_OFFSET: u64 = 0x7d;

const RING_LOCK: u64 = 0x10;
const RING_WRITE_POS: u64 = 0x44;
const RING_HELD: u64 = 0x48;
const RING_OWNERS: u64 = 0x58;
const RING_STEP: u32 = 1024;
const BYTES_PER_FRAME: u32 = 4;

const MANAGER_SOUNDS: u64 = 0xb88;
const OUTSIDE_AUDIO_HASH: u32 = 0xE32D_8E20;
const SOUND_REF_BASE: u32 = 0x0018_0000;
const SOUND_RECORDS: u32 = 1;
const RADIO_RECORDS: u32 = 2;
const CATEGORY_RECORD_KIND: u32 = 0x1c;
const SONG_CATEGORY_HASH: u32 = 0x2BE4_2A81;
const CHUNK_PTR: u64 = 0x58;
const CHUNK_COUNT: u64 = 0x1c;
const CHUNK_NAMES: u64 = 0x28;
const TRACK_HEADER: [u8; 8] = [0x0f, 0xaa, 0xaa, 0xaa, 0xaa, 0, 0, 0];
const TRACK_SOUND_FIELD: u64 = 0xc;
const CATEGORY_NAME_FIELD: u64 = 0x8;
/// The outside-audio kind plays about 10 dB hotter than the music stations.
const OUTSIDE_AUDIO_TRIM_DB: f32 = 10.0;

pub const SITES: [Site; 22] = [
    site("deck constructor", FN_DECK_CONSTRUCT, &[0x56, 0x57, 0x48, 0x83, 0xec, 0x28, 0x48, 0x89]),
    site("deck setup", FN_DECK_SETUP, &[0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20, 0x48]),
    site("deck start", FN_DECK_START, &[0x56, 0x48, 0x83, 0xec, 0x30, 0xc5, 0xf9, 0x29]),
    site("deck request init", FN_REQUEST_INIT, &[0x56, 0x48, 0x83, 0xec, 0x20, 0x48, 0x89, 0xce]),
    site("records", FN_RECORDS, &[0x48, 0x63, 0xc1, 0x48, 0x8d, 0x15, 0x96, 0x32]),
    site("record find", FN_RECORD_FIND, &[0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20, 0x45]),
    site("record hash", FN_RECORD_HASH, &[0x48, 0x83, 0xec, 0x38, 0x48, 0x8d, 0x54, 0x24]),
    site("sound setup init", FN_SETUP_INIT, &[0x56, 0x57, 0x48, 0x83, 0xec, 0x28, 0xc5, 0xfa]),
    site("sound setup tag", FN_SETUP_TAG, &[0x48, 0x63, 0x81, 0x6c, 0x03, 0x00, 0x00, 0x48]),
    site("sound setup release", FN_SETUP_RELEASE, &[0xe9, 0x0b, 0x00, 0x00, 0x00, 0xcc, 0xcc, 0xcc]),
    site("category find", FN_CATEGORY_FIND, &[0x56, 0x31, 0xc0, 0x85, 0xc9, 0x74, 0x4b, 0x8b]),
    site("sound create", FN_SOUND_CREATE, &[0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec]),
    site("sound find", FN_SOUND_FIND, &[0x44, 0x0f, 0xb6, 0x41, 0x06, 0x44, 0x89, 0xc2]),
    site("sound attach", FN_SOUND_ATTACH, &[0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec]),
    site("source find", FN_SOURCE_FIND, &[0x66, 0x83, 0xf9, 0xff, 0x74, 0x08, 0x0f, 0xbf]),
    site("lock", FN_LOCK, &[0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53]),
    site("unlock", FN_UNLOCK, &[0x48, 0x8b, 0x01, 0xff, 0x49, 0x10, 0x75, 0x2a]),
    site("ring constructor", FN_RING_CONSTRUCT, &[0x48, 0x89, 0xc8, 0x48, 0xc7, 0x01, 0x00, 0x00]),
    site("ring build", FN_RING_BUILD, &[0x56, 0x57, 0x48, 0x83, 0xec, 0x28, 0x8b, 0x7c]),
    site("ring clear", FN_RING_CLEAR, &[0x56, 0x48, 0x83, 0xec, 0x20, 0x80, 0x79, 0x51]),
    // The deck vtable is data, not code; its first slot must point into the image.
    site("deck vtable (data)", DECK_VTABLE_RVA, &[]),
    site("manager pointer (data)", super::radio::MANAGER_PTR, &[]),
];

type FnDeck = unsafe extern "system" fn(u64) -> i32;
type FnOne = unsafe extern "system" fn(u64) -> u64;
type FnRequestInit = unsafe extern "system" fn(*mut Request) -> u64;
type FnDeckSetup = unsafe extern "system" fn(u64, u64, *mut Request) -> u8;
type FnDeckStart = unsafe extern "system" fn(u64, f64);
type FnRecords = unsafe extern "system" fn(u32) -> u64;
type FnRecordFind = unsafe extern "system" fn(u64, u32, u32) -> u64;
type FnRecordHash = unsafe extern "system" fn(u32) -> u32;
type FnSetupTag = unsafe extern "system" fn(u64, u32);
type FnCategoryFind = unsafe extern "system" fn(u32) -> u64;
type FnSoundCreate = unsafe extern "system" fn(u64, u32, u64, u64);
type FnSoundAttach = unsafe extern "system" fn(u64, u64, u32, u32) -> u8;
type FnSourceFind = unsafe extern "system" fn(u16) -> u64;
type FnRingBuild = unsafe extern "system" fn(u64, u64, u32, u8, u32);

#[repr(C, align(16))]
struct Request([u64; 40]);

#[repr(C, align(32))]
struct Setup([u8; SETUP_SIZE]);

/// Who supplies audio for a station block: fills `out` and returns true, or
/// returns false (leaving `out` alone) when it has nothing to give this instant.
pub type FillFn = fn(u64, &mut [i16]) -> bool;
static FILL: std::sync::OnceLock<FillFn> = std::sync::OnceLock::new();
static DROPPED: AtomicBool = AtomicBool::new(false);
static STREAMS_STARTED: AtomicU32 = AtomicU32::new(0);
static TICKS: AtomicU32 = AtomicU32::new(0);

pub fn set_fill(f: FillFn) {
    let _ = FILL.set(f);
}

/// True once since the last call if the game cleared one of our tracks.
pub fn take_dropped() -> bool {
    DROPPED.swap(false, Ordering::SeqCst)
}

// ---- building ----------------------------------------------------------------

/// The 20-byte track record pointing at the outside-audio sound kind.
pub fn track_record(station_hash: u32) -> Option<Vec<u8>> {
    let records: FnRecords = game_func(FN_RECORDS);
    let hash_of: FnRecordHash = game_func(FN_RECORD_HASH);
    let chunk: u64 = read(unsafe { records(SOUND_RECORDS) } + CHUNK_PTR)?;
    let names: u64 = read(chunk + CHUNK_NAMES)?;
    let count = (read::<u32>(chunk + CHUNK_COUNT)? as usize).min(0x8_0000);
    let table = read_vec::<u64>(names, count)?;
    let index = table.iter().position(|n| *n as u32 == OUTSIDE_AUDIO_HASH)? as u32;
    let sound_ref = SOUND_REF_BASE | index;
    if unsafe { hash_of(sound_ref) } != OUTSIDE_AUDIO_HASH {
        return None;
    }
    let mut rec = TRACK_HEADER.to_vec();
    rec.extend_from_slice(&station_hash.to_le_bytes());
    rec.extend_from_slice(&sound_ref.to_le_bytes());
    rec.extend_from_slice(&u32::MAX.to_le_bytes());
    Some(rec)
}

pub fn build_ring(blk: u64) {
    let construct: FnOne = game_func(FN_RING_CONSTRUCT);
    let build: FnRingBuild = game_func(FN_RING_BUILD);
    let ring = blk + block::RING;
    unsafe {
        construct(ring);
        write(ring + RING_OWNERS, 1u32);
        build(ring, blk + block::SAMPLES, block::SAMPLES_BYTES, 1, 1);
    }
}

pub fn add_deck(blk: u64) -> bool {
    let records: FnRecords = game_func(FN_RECORDS);
    let find: FnRecordFind = game_func(FN_RECORD_FIND);
    let req_init: FnRequestInit = game_func(FN_REQUEST_INIT);
    let construct: FnOne = game_func(FN_DECK_CONSTRUCT);
    let setup: FnDeckSetup = game_func(FN_DECK_SETUP);
    let deck = blk + block::DECK;
    let mut request = Request([0; 40]);
    unsafe {
        req_init(&mut request);
        request.0[2] = find(records(RADIO_RECORDS), SONG_CATEGORY_HASH, CATEGORY_RECORD_KIND);
        request.0[3] = blk + block::TRACK;
        construct(deck);
        if setup(deck, blk + block::STATION, &mut request) == 0 {
            return false;
        }
    }
    write(deck + D_LENGTH, ENDLESS_SECONDS)
        && write(deck + D_TITLES, blk + block::TITLES)
        && write_slice(deck + D_TITLE_COUNTS, &[1u32, 1u32])
        && write(blk + S_DECKS, deck)
        && write(blk + S_DECK_COUNT, 1u32)
}

/// Whether the deck of this block is alive and pointing at our titles.
pub fn deck_is_ours(blk: u64) -> bool {
    read::<u32>(blk + S_DECK_COUNT).unwrap_or(0) > 0 && read::<u64>(blk + block::DECK + D_TITLES) == Some(blk + block::TITLES)
}

/// Replaces the deck's method table with a per-block copy whose prepare,
/// update and clear slots point here. Destroy becomes a no-op.
pub fn adopt_deck(blk: u64) -> bool {
    let game_vt = rva(DECK_VTABLE_RVA);
    let deck = blk + block::DECK;
    let Some(mut methods) = read_vec::<u64>(game_vt, DECK_METHODS) else { return false };
    if methods[0] < mem::base() {
        return false;
    }
    let vt_now = read::<u64>(deck).unwrap_or(0);
    if vt_now != game_vt && vt_now != blk + block::VTABLE {
        return false;
    }
    let Some(noop) = super::labels::noop_stub() else { return false };
    methods[VT_DESTROY] = noop;
    methods[VT_PREPARE] = on_prepare as unsafe extern "system" fn(u64) -> i32 as usize as u64;
    methods[VT_UPDATE] = on_update as unsafe extern "system" fn(u64) -> i32 as usize as u64;
    methods[VT_CLEAR] = on_clear as unsafe extern "system" fn(u64) -> i32 as usize as u64;
    write_slice(blk + block::VTABLE, &methods) && write(deck, blk + block::VTABLE)
}

/// Gives the game back its own methods (unload).
pub fn release_deck(blk: u64) {
    let game_vt = rva(DECK_VTABLE_RVA);
    let _ = write(blk + block::DECK, game_vt);
}

pub fn set_volume(blk: u64, user_db: f32) {
    let _ = write(blk + block::DECK + D_VOLUME_DB, user_db - OUTSIDE_AUDIO_TRIM_DB);
}

/// The level a deck has when the game made or reset it.
const GAME_DEFAULT_DB: f32 = 0.0;

/// True when the deck sits at the game's default level although another one is set.
fn lost_its_level(now_db: f32, wanted_db: f32) -> bool {
    (now_db - GAME_DEFAULT_DB).abs() < 0.001 && (wanted_db - GAME_DEFAULT_DB).abs() >= 0.001
}

/// Puts the station's level back if the game reset it to its default (seen
/// live on 1.0.2.1: both decks at 0.00 dB some minutes into a session, 14 dB
/// above the setting). Any other value is left alone, in case the game is
/// fading the station. The deck lives in our own block, so the check is a
/// plain memory read. Returns true when it had to correct.
pub fn hold_volume(blk: u64, user_db: f32) -> bool {
    let at = blk + block::DECK + D_VOLUME_DB;
    let wanted = user_db - OUTSIDE_AUDIO_TRIM_DB;
    lost_its_level(peek::<f32>(at), wanted) && write(at, wanted)
}

/// Starts the deck clock if the station has a timer and the deck has no start yet.
pub fn ensure_started(blk: u64) -> bool {
    let deck = blk + block::DECK;
    let started = || read::<f64>(deck + D_START).is_some_and(|t| t >= 0.0);
    if started() {
        return true;
    }
    if read::<u16>(blk + S_TIMER).is_none_or(|t| t == u16::MAX) {
        return false;
    }
    let start: FnDeckStart = game_func(FN_DECK_START);
    unsafe { start(deck, 0.0) };
    started()
}

// ---- detours (called by the game on its audio/game thread) -------------------

unsafe extern "system" fn on_prepare(deck: u64) -> i32 {
    tick(deck, VT_PREPARE)
}

unsafe extern "system" fn on_update(deck: u64) -> i32 {
    tick(deck, VT_UPDATE)
}

unsafe extern "system" fn on_clear(deck: u64) -> i32 {
    in_detour(|| {
        DROPPED.store(true, Ordering::SeqCst);
        let _ = write(deck + D_TITLES, 0u64);
        let original: FnDeck = mem::func(peek(rva(DECK_VTABLE_RVA) + VT_CLEAR as u64 * 8));
        unsafe { original(deck) }
    })
}

fn tick(deck: u64, method: usize) -> i32 {
    in_detour(|| {
        let original: FnDeck = mem::func(peek(rva(DECK_VTABLE_RVA) + method as u64 * 8));
        let blk = deck - block::DECK;
        let bus: u32 = peek(blk + S_BUS);
        let streaming = STREAM_OF.with_block(blk);
        if bus == u32::MAX && !streaming {
            return unsafe { original(deck) };
        }
        start_sound_if_needed(deck, blk, bus);
        let result = unsafe { original(deck) };
        match sound_of(deck) {
            None => {
                if streaming {
                    STREAM_OF.clear(blk);
                }
            }
            Some(sound) => {
                // Cheap every tick: the ring top-up. The two sanity fixes below read
                // game structures through guarded reads, so only every 32nd tick.
                if TICKS.fetch_add(1, Ordering::Relaxed) & 31 == 0 {
                    set_voice_sides(sound);
                    whole_blocks_only(sound, blk + block::RING);
                }
                top_up_ring(blk);
            }
        }
        result
    })
}

/// Per-block "a sound stream exists" flag kept outside the block so the game
/// never sees our bookkeeping. Small fixed table; there are at most two stations.
struct StreamFlags {
    blocks: [std::sync::atomic::AtomicU64; 4],
}
impl StreamFlags {
    fn with_block(&self, blk: u64) -> bool {
        self.blocks.iter().any(|b| b.load(Ordering::Relaxed) == blk)
    }
    fn set(&self, blk: u64) {
        if self.with_block(blk) {
            return;
        }
        for b in &self.blocks {
            if b.compare_exchange(0, blk, Ordering::SeqCst, Ordering::Relaxed).is_ok() {
                return;
            }
        }
    }
    fn clear(&self, blk: u64) {
        for b in &self.blocks {
            let _ = b.compare_exchange(blk, 0, Ordering::SeqCst, Ordering::Relaxed);
        }
    }
}
static STREAM_OF: StreamFlags = StreamFlags { blocks: [const { std::sync::atomic::AtomicU64::new(0) }; 4] };

fn start_sound_if_needed(deck: u64, blk: u64, bus: u32) {
    if bus == u32::MAX || peek::<u32>(deck + D_PLAY_STATE) == PLAYING || sound_of(deck).is_some() {
        return;
    }
    let Some(sound) = create_sound(deck, blk, bus) else { return };
    let clear: FnOne = game_func(FN_RING_CLEAR);
    let attach: FnSoundAttach = game_func(FN_SOUND_ATTACH);
    unsafe { clear(blk + block::RING) };
    STREAM_OF.set(blk);
    let n = STREAMS_STARTED.fetch_add(1, Ordering::Relaxed) + 1;
    set_voice_sides(sound);
    let attached = unsafe { attach(sound, blk + block::RING, 2, crate::feed::RATE) } != 0;
    top_up_ring(blk);
    // This runs on a game thread for every emitter that starts (NPC cars come
    // and go all the time): no file write unless asked for, or it failed.
    if !attached || log::is_verbose() {
        log::info(&format!("radio sound #{n} for block {blk:#x} on bus {bus}: attached={attached}"));
    }
}

fn create_sound(deck: u64, blk: u64, bus: u32) -> Option<u64> {
    let manager = super::radio::manager()?;
    let sounds = manager + MANAGER_SOUNDS;
    let track_sound: u32 = read(read::<u64>(deck + D_TRACK)? + TRACK_SOUND_FIELD)?;
    let category_tag: u32 = read(read::<u64>(deck + D_CATEGORY)? + CATEGORY_NAME_FIELD)?;
    let station_id: u16 = read(blk + S_TIMER)?;
    let context: u8 = read(rva(CONTEXT_BYTE_RVA))?;
    let init: FnOne = game_func(FN_SETUP_INIT);
    let add_tag: FnSetupTag = game_func(FN_SETUP_TAG);
    let release: FnOne = game_func(FN_SETUP_RELEASE);
    let category: FnCategoryFind = game_func(FN_CATEGORY_FIND);
    let create: FnSoundCreate = game_func(FN_SOUND_CREATE);
    let mut setup = Setup([0; SETUP_SIZE]);
    let su = &mut setup as *mut Setup as u64;
    with_lock(deck + D_LOCK, || unsafe {
        init(su);
        mem::poke(su + SU_VOLUME, SILENT_DB);
        mem::poke(su + SU_CATEGORY, category(BASE_CATEGORY_HASH));
        mem::poke(su + SU_KIND, KIND_RADIO);
        mem::poke(su + SU_STATION, station_id);
        mem::poke(su + SU_CONTEXT, context);
        mem::poke(su + SU_SUBMIXES, [(bus + SUBMIX_STATION_BASE) as u8, 0xffu8]);
        mem::poke(su + SU_FLAGS, peek::<u8>(su + SU_FLAGS) | FLAG_RADIO);
        add_tag(su, category_tag);
        create(sounds, track_sound, deck + D_SOUND_HANDLE, su);
        release(su + SU_TAGS);
        let sound = sound_of(deck)?;
        mem::poke(deck + D_BUS, bus);
        Some(sound)
    })
}

fn sound_of(deck: u64) -> Option<u64> {
    let find: FnOne = game_func(FN_SOUND_FIND);
    let s = unsafe { find(deck + D_SOUND_HANDLE) };
    (s > 0x10000).then_some(s)
}

fn set_voice_sides(sound: u64) -> bool {
    let Some(bucket) = read::<u8>(sound + SND_BUCKET) else { return false };
    let Some(pool) = read::<u64>(rva(BUCKETS_RVA)).and_then(|b| read::<u64>(b + bucket as u64 * BUCKET_SIZE + BUCKET_SOUNDS)) else { return false };
    let Some(children) = read::<[u16; 2]>(sound + SND_CHILDREN) else { return false };
    let mut ok = true;
    for (side, child) in children.iter().enumerate() {
        if *child == u16::MAX {
            ok = false;
            continue;
        }
        let voice = pool + *child as u64 * SND_SIZE;
        let kind_ok = read::<u64>(voice + SND_RECORD).and_then(|r| read::<u8>(r)) == Some(VOICE_RECORD_KIND);
        if !kind_ok {
            ok = false;
            continue;
        }
        let want = 1u8 << side;
        if read::<u8>(voice + VOICE_SIDE) != Some(want) {
            ok &= write(voice + VOICE_SIDE, want);
        }
    }
    ok
}

/// The sound's source must consume whole blocks from our ring, never from an offset.
fn whole_blocks_only(sound: u64, ring: u64) {
    let find: FnSourceFind = game_func(FN_SOURCE_FIND);
    let Some(id) = read::<u16>(sound + SND_SOURCE_ID) else { return };
    let source = unsafe { find(id) };
    if source < 0x10000 || read::<u64>(source + SRC_RING) != Some(ring) {
        return;
    }
    if read::<u8>(source + SRC_BLOCK_OFFSET).is_some_and(|o| o != 0) {
        let _ = write(source + SRC_BLOCK_OFFSET, 0u8);
    }
}

/// Tops the game ring up with live audio and publishes the new write position
/// under the ring's lock. Only what the feed actually delivered is published:
/// if the decoder holds the feed this instant, the ring simply gets its audio
/// on the next tick (it holds half a second) instead of a block of silence.
fn top_up_ring(blk: u64) {
    let Some(fill) = FILL.get() else { return };
    let ring = blk + block::RING;
    let [write_pos, held]: [u32; 2] = peek(ring + RING_WRITE_POS);
    let size = block::SAMPLES_BYTES;
    let room = size.saturating_sub(held) / BYTES_PER_FRAME * BYTES_PER_FRAME;
    if room < RING_STEP || write_pos >= size {
        return;
    }
    let first = room.min(size - write_pos);
    let mut filled = 0u32;
    for (from, bytes) in [(write_pos, first), (0, room - first)] {
        if bytes == 0 {
            break;
        }
        let out = unsafe { std::slice::from_raw_parts_mut((blk + block::SAMPLES + from as u64) as *mut i16, bytes as usize / 2) };
        if !fill(blk, out) {
            break;
        }
        filled += bytes;
    }
    if filled == 0 {
        return;
    }
    with_lock(ring + RING_LOCK, || {
        let held_now = peek::<u32>(ring + RING_HELD) + filled;
        mem::poke(ring + RING_WRITE_POS, [(write_pos + filled) % size, held_now]);
    });
}

fn with_lock<R>(at: u64, run: impl FnOnce() -> R) -> R {
    let lock: FnOne = game_func(FN_LOCK);
    let unlock: FnOne = game_func(FN_UNLOCK);
    unsafe { lock(at) };
    let r = run();
    unsafe { unlock(at) };
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_game_default_counts_as_a_lost_level() {
        assert!(lost_its_level(0.0, -14.0), "reset by the game: put it back");
        assert!(!lost_its_level(-14.0, -14.0), "as set: nothing to do");
        assert!(!lost_its_level(-37.5, -14.0), "some other value, maybe a fade: left alone");
        assert!(!lost_its_level(0.0, 0.0), "a setting that equals the default needs no correction");
    }

    #[test]
    fn hold_volume_rewrites_a_reset_deck_and_nothing_else() {
        // A stand-in for a station block: only the level field matters here.
        let mut block_bytes = vec![0u8; (block::DECK + D_VOLUME_DB) as usize + 16];
        let blk = block_bytes.as_mut_ptr() as u64;
        let at = blk + block::DECK + D_VOLUME_DB;
        set_volume(blk, -4.0);
        assert_eq!(peek::<f32>(at), -14.0, "the setting minus the outside-audio trim");
        assert!(!hold_volume(blk, -4.0));
        mem::poke(at, 0.0f32); // the game resets the deck
        assert!(hold_volume(blk, -4.0));
        assert_eq!(peek::<f32>(at), -14.0);
        mem::poke(at, -60.0f32); // a fade in progress
        assert!(!hold_volume(blk, -4.0));
        assert_eq!(peek::<f32>(at), -60.0);
    }
}
