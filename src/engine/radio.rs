//! The game's radio manager: station list, wheel, UI rows, and building our
//! stations through the game's own station constructor.
//!
//! Layout facts (Xbox Series 1.0.2.1), corroborated by three independent mods:
//!   manager*            qword at RVA 0x0AB5CDF8
//!   manager+0x08        UI row table*,  +0x10 u16 row count, +0x12 u16 capacity
//!                       (rows of 0x18: u32 station hash, u32 label key, u64 picture key, u32 texture name hash, u32 0)
//!   manager+0x40        station* list   +0x840 u32 count   +0x964 u32 wheel count   +0x978 "changed"
//!   manager+0xF60       current station*
//!   station+0x008 u16   timer/sound id      station+0x014 u32 deck count    station+0x020 deck*
//!   station+0x360       settings record*    station+0x380 genre*            station+0x61C u32 bus
//!   station+0x651 u8    "has no music"
//!   settings record: 16 dwords: [0] flags, [2] name hash, [3] order, [14] speech, [15] track count

use super::mem::{self, game_func, read, read_vec, rva, write, write_slice};
use super::{deck, labels, site, Site};
use crate::log;

pub const MANAGER_PTR: u64 = 0x0AB5_CDF8;
const M_ROWS: u64 = 0x8;
const M_ROW_COUNT: u64 = 0x10;
const M_LIST: u64 = 0x40;
const M_COUNT: u64 = 0x840;
const M_WHEEL: u64 = 0x964;
const M_CHANGED: u64 = 0x978;
const M_CURRENT: u64 = 0xF60;

pub const S_TIMER: u64 = 0x8;
pub const S_DECK_COUNT: u64 = 0x14;
pub const S_DECKS: u64 = 0x20;
const S_SETTINGS: u64 = 0x360;
pub const S_BUS: u64 = 0x61c;
const S_NO_MUSIC: u64 = 0x651;

const ROW_SIZE: u64 = 0x18;
const ROWS_ALLOC: usize = 0x4000;
const MAX_STATIONS: usize = 255;

const FN_STATION_CONSTRUCT: u64 = 0x0198_4410;
const FN_STATION_INIT: u64 = 0x0242_ECB0;

pub const SITES: [Site; 2] = [
    site("station constructor", FN_STATION_CONSTRUCT, &[0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec]),
    site("station init", FN_STATION_INIT, &[0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x56, 0x57]),
];

type StationConstruct = unsafe extern "system" fn(u64, u64) -> u64;
type StationInit = unsafe extern "system" fn(u64);

/// Our block for one station. The game constructs the station object at the
/// start of the block; everything else of ours lives behind it.
pub mod block {
    pub const STATION: u64 = 0x0000; // game station object (<= 0x700 used)
    pub const SETTINGS: u64 = 0x0800; // 16 dwords
    pub const TRACK: u64 = 0x0880; // 20-byte track record
    pub const TITLES: u64 = 0x08c0; // 2 dwords: [unused, title id]
    pub const MARK: u64 = 0x08f0; // u64 marker
    pub const VTABLE: u64 = 0x0900; // 27 deck methods
    pub const DECK: u64 = 0x0a00; // game deck object (<= 0x400)
    pub const RING: u64 = 0x0e00; // game ring object
    pub const SAMPLES: u64 = 0x1000; // ring storage
    pub const SAMPLES_BYTES: u32 = 96_000; // 0.5 s s16 stereo 48 kHz
    pub const SIZE: usize = SAMPLES as usize + SAMPLES_BYTES as usize + 0x100;
    pub const MARK_VALUE: u64 = 0x3152_5354_4e5f_5444; // "DT_NTSR1"
}

#[derive(Clone)]
pub struct OurStation {
    pub channel: u8,
    pub hash: u32,
    pub block: u64,
    pub label_key: u32,
    pub name: String,
}

pub fn manager() -> Option<u64> {
    read::<u64>(rva(MANAGER_PTR)).filter(|m| *m > 0x10000)
}

pub struct ListView {
    pub manager: u64,
    pub stations: Vec<u64>,
    pub wheel: usize,
}

pub fn list() -> Option<ListView> {
    let manager = manager()?;
    let count = read::<u32>(manager + M_COUNT)? as usize;
    let wheel = read::<u32>(manager + M_WHEEL)? as usize;
    if !(8..=MAX_STATIONS).contains(&count) || wheel < 4 || wheel > count {
        return None;
    }
    let stations = read_vec::<u64>(manager + M_LIST, count)?;
    if stations.iter().any(|s| *s < 0x10000) {
        return None;
    }
    Some(ListView { manager, stations, wheel })
}

pub fn settings_of(station: u64) -> Option<[u32; 16]> {
    read::<[u32; 16]>(read::<u64>(station + S_SETTINGS)?)
}

/// A wheel station whose settings we can use as a template: listed, not hidden,
/// no speech, and with the fewest tracks. Never the first entry, never the one playing.
fn template_settings(view: &ListView) -> Option<[u32; 16]> {
    let current = read::<u64>(view.manager + M_CURRENT).unwrap_or(0);
    view.stations[..view.wheel]
        .iter()
        .skip(1)
        .filter(|s| **s != current)
        .filter_map(|s| settings_of(*s))
        .filter(|st| st[0] & 0xc00 != 0x400 && st[0] & 0x3000 != 0x1000 && st[14] == 0)
        .min_by_key(|st| st[15])
}

fn highest_order(view: &ListView) -> u32 {
    view.stations.iter().filter_map(|s| settings_of(*s)).map(|st| st[3]).max().unwrap_or(0)
}

/// The timer id the game's stations share; ours copy it so they tick with the radio.
fn shared_timer(view: &ListView) -> Option<u16> {
    view.stations.iter().filter_map(|s| read::<u16>(*s + S_TIMER)).find(|t| *t != u16::MAX)
}


/// Builds one station in a fresh block (block == station pointer). The error
/// says what the game would not give us; the caller decides how often to log it.
pub fn build(view: &ListView, channel: u8, name: &str, order_slot: u32, volume_db: f32) -> Result<OurStation, &'static str> {
    let hash = super::joaat(&format!("nts_radio_live_{channel}"));
    let mut settings = template_settings(view).ok_or("no plain wheel station to take a settings layout from")?;
    let track = deck::track_record(hash).ok_or("the game has no 'outside audio' sound kind")?;
    let blk = crate::win::alloc_rw(block::SIZE).ok_or("out of memory")?;
    settings[2] = hash;
    settings[3] = highest_order(view) + order_slot * 1000;
    settings[15] = 0;
    if !write(blk + block::SETTINGS, settings) || !write_slice(blk + block::TRACK, &track) {
        return Err("could not write the station block");
    }
    let construct: StationConstruct = game_func(FN_STATION_CONSTRUCT);
    let init: StationInit = game_func(FN_STATION_INIT);
    unsafe {
        construct(blk + block::STATION, blk + block::SETTINGS);
        init(blk + block::STATION);
    }
    write(blk + S_NO_MUSIC, 0u8);
    if let Some(timer) = shared_timer(view) {
        write(blk + S_TIMER, timer);
    }
    write(blk + block::MARK, block::MARK_VALUE);
    deck::build_ring(blk);
    if !write_slice(blk + block::TITLES, &[0u32, labels::song_id(channel, 0)]) {
        return Err("could not write the station block");
    }
    if !deck::add_deck(blk) {
        return Err("the game refused the endless track");
    }
    if !deck::adopt_deck(blk) {
        return Err("could not take over the deck's method table");
    }
    deck::set_volume(blk, volume_db);
    Ok(OurStation { channel, hash, block: blk, label_key: labels::name_key(channel), name: name.to_string() })
}

/// Puts a station on the wheel (if it is not in the list yet) by moving the
/// first off-wheel entry to the end and taking its slot.
pub fn place_on_wheel(view: &ListView, station: u64) -> bool {
    if view.stations.contains(&station) {
        return true;
    }
    if view.stations.len() >= MAX_STATIONS {
        log::warn("the radio list is full");
        return false;
    }
    let m = view.manager;
    let count = view.stations.len() as u64;
    let wheel = view.wheel as u64;
    let moved = view.stations[view.wheel as usize];
    // Order matters: grow the tail first, then overwrite the wheel slot, then bump counts.
    let ok = write(m + M_LIST + count * 8, moved)
        && write(m + M_COUNT, (count + 1) as u32)
        && write(m + M_LIST + wheel * 8, station)
        && write(m + M_WHEEL, (wheel + 1) as u32)
        && write(m + M_CHANGED, 1u8);
    ok
}

/// Takes our stations out of the list again (unload). Keeps order of the rest.
pub fn remove_from_list(ours: &[u64]) -> bool {
    let Some(view) = list() else { return false };
    let keep: Vec<u64> = view.stations.iter().copied().filter(|s| !ours.contains(s)).collect();
    if keep.len() == view.stations.len() {
        return true;
    }
    let removed_on_wheel = view.stations[..view.wheel].iter().filter(|s| ours.contains(s)).count();
    let m = view.manager;
    let mut tail = keep.clone();
    tail.resize(view.stations.len(), 0);
    write(m + M_WHEEL, (view.wheel - removed_on_wheel) as u32)
        && write(m + M_COUNT, keep.len() as u32)
        && write_slice(m + M_LIST, &tail)
        && write(m + M_CHANGED, 1u8)
}

/// One wheel row, 0x18 bytes: {u32 station hash, u32 label key, u64 picture key, u32 texture name hash, u32 0}.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Row {
    pub station: u32,
    pub label: u32,
    pub icon_key: u64,
    pub icon_hash: u32,
}

impl Row {
    fn from_bytes(b: &[u8]) -> Row {
        let u32_at = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
        let u64_at = |o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
        Row { station: u32_at(0), label: u32_at(4), icon_key: u64_at(8), icon_hash: u32_at(0x10) }
    }
    fn to_bytes(self) -> [u8; 0x18] {
        let mut b = [0u8; 0x18];
        b[0..4].copy_from_slice(&self.station.to_le_bytes());
        b[4..8].copy_from_slice(&self.label.to_le_bytes());
        b[8..16].copy_from_slice(&self.icon_key.to_le_bytes());
        b[16..20].copy_from_slice(&self.icon_hash.to_le_bytes());
        b
    }
}

/// Current UI rows.
fn rows(manager: u64) -> Option<Vec<Row>> {
    let table = read::<u64>(manager + M_ROWS)?;
    let count = read::<u16>(manager + M_ROW_COUNT)? as usize;
    if table < 0x10000 || count == 0 || count > 512 {
        return None;
    }
    let raw = mem::read_bytes(table, count * ROW_SIZE as usize)?;
    Some(raw.chunks_exact(ROW_SIZE as usize).map(Row::from_bytes).collect())
}

/// The tile for one of our stations: (picture key, texture name hash).
pub type Tile = (u64, u32);

/// Makes sure every one of our stations has a row. The table is rebuilt in our
/// own allocation (the game's may have no spare capacity); rows for stations
/// we no longer own are dropped.
pub fn ensure_rows(manager: u64, ours: &[OurStation], tile_for: impl Fn(u8) -> Tile) -> bool {
    let Some(existing) = rows(manager) else { return false };
    let hashes: Vec<u32> = ours.iter().map(|s| s.hash).collect();
    let wanted: Vec<Row> = ours
        .iter()
        .map(|s| {
            let (icon_key, icon_hash) = tile_for(s.channel);
            Row { station: s.hash, label: s.label_key, icon_key, icon_hash }
        })
        .collect();
    if wanted.iter().all(|w| existing.contains(w)) {
        return true;
    }
    let mut table: Vec<Row> = existing.iter().copied().filter(|e| !hashes.contains(&e.station)).collect();
    table.extend(wanted);
    if table.len() * ROW_SIZE as usize > ROWS_ALLOC {
        return false;
    }
    static OWN_TABLE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let own = *OWN_TABLE.get_or_init(|| crate::win::alloc_rw(ROWS_ALLOC).unwrap_or(0));
    if own == 0 {
        return false;
    }
    let flat: Vec<u8> = table.iter().flat_map(|r| r.to_bytes()).collect();
    let n = table.len() as u16;
    // +0x10 holds the row count and, right behind it, the capacity.
    write_slice(own, &flat) && write(manager + M_ROWS, own) && write_slice(manager + M_ROW_COUNT, &[n, n]) && write(manager + M_CHANGED, 1u8)
}
