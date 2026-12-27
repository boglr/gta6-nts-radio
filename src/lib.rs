//! nts_radio.asi: NTS Radio 1 & 2 as real radio stations in GTA VI
//! (Xbox Series build 1.0.2.1 under VODKA / larp), a ViceHook plugin.
//!
//! Threads: the ViceHook script fiber (game thread) owns everything that
//! touches game memory and wakes ten times a second; one decoder thread per
//! channel and one schedule thread only talk to it through `Feed` and
//! `Schedule`. The game itself calls into `engine::deck` (audio top-up),
//! `engine::labels` (wheel text) and `engine::world` (NPC station picks).

#![allow(clippy::missing_safety_doc)]

mod bridge;
mod config;
mod engine;
mod feed;
mod log;
mod nts;
mod vh;
mod vise;
mod win;

use std::ffi::{c_void, CString};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use engine::radio::{self, OurStation};
use feed::Feed;

/// The script fiber sleeps this long between passes. Nothing it does is per-frame work.
const TICK_MS: u32 = 100;
const SETTLE_EVERY: Duration = Duration::from_secs(5);
const SETTLE_RETRY: Duration = Duration::from_millis(250);
const TEXT_EVERY: Duration = Duration::from_millis(500);
const STATS_EVERY: Duration = Duration::from_secs(60);

pub static MODULE: AtomicUsize = AtomicUsize::new(0);
static SHUTDOWN: AtomicBool = AtomicBool::new(false);
/// channel index -> feed, read by the deck fill on the game thread.
static FEEDS: OnceLock<[Option<Arc<Feed>>; 2]> = OnceLock::new();
/// channel index -> station block, for the fill callback.
static BLOCK_OF: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
/// Live settings (the menu sliders write them). Volume in tenths of a dB.
static VOLUME_TENTHS: AtomicI32 = AtomicI32::new(0);
static SHARE: AtomicI32 = AtomicI32::new(10);
static MENU_DIRTY: AtomicBool = AtomicBool::new(false);
static STATE: Mutex<Option<Plugin>> = Mutex::new(None);

#[derive(Clone, PartialEq)]
enum Tile {
    /// No picture: no PNG, or loading failed for good.
    None,
    /// Plain ViceHook: the PNG, not yet turned into a texture pool.
    Source(PathBuf),
    /// Plain ViceHook: pool built, waiting for the game to take it.
    Pool(PathBuf),
    /// The wheel row carries the picture key.
    Ready,
}

#[derive(Clone, Copy, PartialEq)]
enum Names {
    Pending,
    Done,
    GaveUp,
}

struct Plugin {
    folder: PathBuf,
    config: config::Config,
    schedule: Option<Arc<nts::api::Schedule>>,
    streams: Vec<nts::stream::StreamThread>,
    stations: Vec<OurStation>,
    settled: bool,
    last_settle: Instant,
    next_text: Instant,
    next_stats: Instant,
    shown_revision: [u32; 2],
    world_set: bool,
    tiles: [Tile; 2],
    /// Per channel: (picture key, texture name hash) for the wheel row.
    tile_keys: [radio::Tile; 2],
    tiles_next: Instant,
    /// The tiles go through the Luau bridge (checked once, at the first settle).
    bridged: bool,
    tiles_attempts: u32,
    names: Names,
    waiting_logged: bool,
    waiting_since: Option<Instant>,
    still_waiting_logged: bool,
    build_failures: u32,
    level_resets: u32,
}

fn volume_db() -> f32 {
    VOLUME_TENTHS.load(Ordering::Relaxed) as f32 / 10.0
}

/// Deck fill callback (game thread): the audio of the channel this block plays.
fn fill_from_feed(blk: u64, out: &mut [i16]) -> bool {
    let idx = if BLOCK_OF[0].load(Ordering::Relaxed) == blk {
        0
    } else if BLOCK_OF[1].load(Ordering::Relaxed) == blk {
        1
    } else {
        out.fill(0);
        return true;
    };
    match FEEDS.get().and_then(|f| f[idx].as_ref()) {
        Some(feed) => feed.pull(out),
        None => {
            out.fill(0);
            true
        }
    }
}

// ---- DLL entry ---------------------------------------------------------------

#[no_mangle]
pub unsafe extern "system" fn DllMain(module: *mut c_void, reason: u32, reserved: *mut c_void) -> i32 {
    match reason {
        win::DLL_PROCESS_ATTACH => {
            MODULE.store(module as usize, Ordering::SeqCst);
            let _ = vh::scriptRegister(module, script_main);
        }
        win::DLL_PROCESS_DETACH => {
            if reserved.is_null() {
                shutdown();
            }
            let _ = vh::scriptUnregister(module);
        }
        _ => {}
    }
    1
}

/// ViceHook calls this right after loading the plugin (any thread, no natives).
#[no_mangle]
pub unsafe extern "C" fn ViceHookOnLoad() {
    let module = MODULE.load(Ordering::SeqCst) as *mut c_void;
    let _ = vh::unloadHandlerRegister(module, on_unload);
}

unsafe extern "C" fn on_unload() {
    shutdown();
}

fn shutdown() {
    if SHUTDOWN.swap(true, Ordering::SeqCst) {
        return;
    }
    log::info("unloading");
    let mut guard = STATE.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(mut p) = guard.take() {
        for s in &p.streams {
            s.stop.store(true, Ordering::SeqCst);
        }
        if let Some(schedule) = &p.schedule {
            schedule.stop.store(true, Ordering::SeqCst);
        }
        let blocks: Vec<u64> = p.stations.iter().map(|s| s.block).collect();
        engine::world::set_ours(&[]);
        engine::world::uninstall();
        if !blocks.is_empty() {
            let _ = radio::remove_from_list(&blocks);
            for b in &blocks {
                engine::deck::release_deck(*b);
            }
        }
        engine::labels::uninstall();
        engine::wait_for_detours(500);
        p.streams.clear();
    }
    BLOCK_OF[0].store(0, Ordering::SeqCst);
    BLOCK_OF[1].store(0, Ordering::SeqCst);
    log::info("unloaded (restart the game before loading a new build of this plugin)");
}

// ---- script fiber --------------------------------------------------------------

unsafe extern "C" fn script_main() {
    let module = MODULE.load(Ordering::SeqCst) as *mut c_void;
    let folder = win::module_folder(module).unwrap_or_else(|| PathBuf::from("."));
    let config = config::load(&folder);
    log::init(&folder, config.verbose);
    // A panic anywhere in this plugin must never take the game down: log it,
    // and let only the panicking thread (or pass) die.
    std::panic::set_hook(Box::new(|info| {
        let thread = std::thread::current().name().unwrap_or("?").to_string();
        log::warn(&format!("PANIC in thread '{thread}': {info}"));
    }));
    if std::panic::catch_unwind(|| script_body(module, folder, config)).is_err() {
        log::warn("script thread stopped after a panic; the plugin is idle until the game restarts");
    }
    while !SHUTDOWN.load(Ordering::Relaxed) {
        vh::wait(1000);
    }
}

fn script_body(module: *mut c_void, folder: PathBuf, config: config::Config) {
    log::info(&format!(
        "build {:?}, layer {:?}, host {}, folder {}",
        vh::build_name(),
        vh::layer_name(),
        if vise::present() { "VISE + ViceHook exports" } else { "ViceHook" },
        folder.display()
    ));

    // Engine check first: on any other game build nothing else is started.
    let base = vh::game_base();
    let verdict = if base == 0 { Err("the host reports no game base".to_string()) } else { engine::verify(base) };
    if let Err(e) = verdict {
        log::warn(&format!("{e}. Standing down: no stations, no streams."));
        vh::notify("NTS Radio: game build not supported, see nts_radio.log");
        return;
    }
    log::info(&format!("game image at {base:#x}: all {} sites match 1.0.2.1", radio::SITES.len() + engine::deck::SITES.len() + engine::world::SITES.len()));

    let feeds: [Option<Arc<Feed>>; 2] = [1u8, 2].map(|ch| config.channels.contains(&ch).then(|| Arc::new(Feed::new(config.buffer_seconds))));
    let _ = FEEDS.set(feeds);
    engine::deck::set_fill(fill_from_feed);
    VOLUME_TENTHS.store((config.volume_db * 10.0).round() as i32, Ordering::SeqCst);
    SHARE.store(config.world_share as i32, Ordering::SeqCst);

    let now = Instant::now();
    let mut plugin = Plugin {
        folder,
        config,
        schedule: None,
        streams: Vec::new(),
        stations: Vec::new(),
        settled: false,
        last_settle: now - SETTLE_EVERY,
        next_text: now,
        next_stats: now + STATS_EVERY,
        shown_revision: [0, 0],
        world_set: false,
        tiles: [Tile::None, Tile::None],
        tile_keys: [1u8, 2].map(|ch| (engine::logo::texture_hash(ch), engine::joaat(&engine::logo::texture_name(ch)))),
        tiles_next: now,
        bridged: false,
        tiles_attempts: 0,
        names: Names::Pending,
        waiting_logged: false,
        waiting_since: None,
        still_waiting_logged: false,
        build_failures: 0,
        level_resets: 0,
    };
    find_tiles(&mut plugin);
    *STATE.lock().unwrap_or_else(|p| p.into_inner()) = Some(plugin);
    add_menu_page(module);

    let mut panics = 0u32;
    while !SHUTDOWN.load(Ordering::Relaxed) {
        if std::panic::catch_unwind(pass).is_err() {
            panics += 1;
            if panics > 20 {
                log::warn("too many panics in the script pass; the plugin stops maintaining its stations");
                return;
            }
        }
        vh::wait(TICK_MS);
    }
}

/// One pass of the script fiber. Almost always: a few timestamp compares and
/// one memory read per station.
fn pass() {
    let mut guard = STATE.lock().unwrap_or_else(|p| p.into_inner());
    let Some(p) = guard.as_mut() else { return };
    let now = Instant::now();
    if engine::deck::take_dropped() {
        p.settled = false;
    }
    if now.duration_since(p.last_settle) >= if p.settled { SETTLE_EVERY } else { SETTLE_RETRY } {
        p.last_settle = now;
        settle(p);
    }
    apply_menu(p);
    // The game can put a station back to its default level; hold the set one.
    for st in &p.stations {
        if engine::deck::hold_volume(st.block, volume_db()) {
            p.level_resets += 1;
            if p.level_resets <= 10 || p.level_resets % 100 == 0 {
                log::info(&format!("{} was back at the game's default level; set to {} dB again (#{})", st.name, volume_db(), p.level_resets));
            }
        }
    }
    if now >= p.next_text {
        p.next_text = now + TEXT_EVERY;
        refresh_song_text(p);
    }
    if log::is_verbose() && now >= p.next_stats {
        p.next_stats = now + STATS_EVERY;
        stats(p);
    }
}

/// Where the wheel tiles come from. Under VISE the PNGs are handed to its
/// picture service through the bridge script, once, here; on a plain ViceHook
/// host they become texture pools later, when the game can take them.
fn find_tiles(p: &mut Plugin) {
    let files = [p.config.logo_file_1.clone(), p.config.logo_file_2.clone()];
    let scripts = p.folder.parent().unwrap_or(&p.folder).join("scripts");
    let mut bridged = Vec::new();
    for ch in p.config.channels.clone() {
        let idx = (ch - 1) as usize;
        let png = p.folder.join(&files[idx]);
        if vise::present() {
            if bridge::sync_tile(&png, &scripts, ch) {
                p.tiles[idx] = Tile::Ready;
                bridged.push(ch);
                continue;
            }
        } else if png.exists() {
            p.tiles[idx] = Tile::Source(png);
            continue;
        }
        log::warn(&format!("no logo PNG for NTS {ch} ({}); its wheel tile stays blank", png.display()));
    }
    // Always (re)written under VISE, also with no tiles: it replaces the bridge of older versions.
    if vise::present() && !bridge::install(&scripts, &bridged) {
        p.tiles = [Tile::None, Tile::None];
    }
    p.bridged = vise::present() && !bridged.is_empty();
}

/// Plain ViceHook: build the pools and ask the game to load them. Retries
/// while the texture device isn't up yet; gives up after two minutes.
fn load_pool_tiles(p: &mut Plugin) {
    if !p.tiles.iter().any(|t| matches!(t, Tile::Source(_) | Tile::Pool(_))) || Instant::now() < p.tiles_next {
        return;
    }
    p.tiles_next = Instant::now() + Duration::from_secs(2);
    p.tiles_attempts += 1;
    let usable = engine::logo::usable();
    let cache = p.folder.join("nts_cache");
    for idx in 0..2 {
        let ch = idx as u8 + 1;
        let pool = match &p.tiles[idx] {
            Tile::Source(png) if usable => engine::logo::prepare_pool(png, &cache, ch),
            Tile::Pool(pool) if usable => Some(pool.clone()),
            Tile::Source(_) | Tile::Pool(_) => None,
            _ => continue,
        };
        p.tiles[idx] = match pool.as_ref().map(|pool| engine::logo::load(pool, ch)) {
            Some(engine::logo::Load::Loaded) => Tile::Ready,
            Some(engine::logo::Load::NotReady) if p.tiles_attempts < 60 => Tile::Pool(pool.unwrap()),
            _ => {
                log::warn(&format!("NTS {ch}: the wheel tile could not be loaded and stays blank"));
                Tile::None
            }
        };
    }
}

/// Streams and schedule start once the stations exist: nothing is downloaded
/// in the main menu, during loading, or on an unsupported game build.
fn start_streams(p: &mut Plugin) {
    if p.schedule.is_some() {
        return;
    }
    let Some(feeds) = FEEDS.get() else { return };
    let urls = [p.config.stream_1.clone(), p.config.stream_2.clone()];
    for (idx, feed) in feeds.iter().enumerate() {
        if let Some(feed) = feed {
            p.streams.push(nts::stream::start(idx as u8 + 1, urls[idx].clone(), feed.clone()));
        }
    }
    p.schedule = Some(nts::api::start(p.config.live_api.clone(), p.config.schedule_poll_seconds));
}

/// Natives, by id (ViceHook SDK natives.h, build 1.0.2.1).
const N_PLAYER_PED_ID: u64 = 0x6471F11FF69D8A77;
const N_DOES_ENTITY_EXIST: u64 = 0xD1F0E9882BD42914;
const N_LOADING_SCREEN_ACTIVE: u64 = 0x6F9A64F38E2B40A7;
const N_SCREEN_FADED_OUT: u64 = 0x20D007B80AB8D37F;

/// The player is in the world and no load is in progress. Stations are only
/// touched then: injecting during a save load can break the load.
fn game_ready() -> bool {
    // An entity handle on 1.0.2.1 is 16 bytes: two 8-byte cells, both passed on.
    let ped = vh::native(N_PLAYER_PED_ID, &[]);
    ped != [0, 0]
        && vh::native(N_DOES_ENTITY_EXIST, &ped)[0] & 0xFF != 0
        && vh::native(N_LOADING_SCREEN_ACTIVE, &[])[0] & 0xFF == 0
        && vh::native(N_SCREEN_FADED_OUT, &[])[0] & 0xFF == 0
}

/// Brings the game's radio to the wanted state: stations built, on the wheel,
/// with rows, names and a running clock. Only writes where something is off,
/// so a settled radio costs a handful of reads every five seconds.
fn settle(p: &mut Plugin) {
    if !game_ready() {
        let since = *p.waiting_since.get_or_insert_with(Instant::now);
        if !p.waiting_logged {
            p.waiting_logged = true;
            log::info("waiting for the player to be in the world before touching the radio");
        } else if !p.still_waiting_logged && !p.settled && p.stations.is_empty() && since.elapsed() > Duration::from_secs(180) {
            p.still_waiting_logged = true;
            let ped = vh::native(N_PLAYER_PED_ID, &[]);
            log::warn(&format!(
                "still waiting after 3 minutes: player {:#x}:{:#x}, exists {}, loading screen {}, faded out {}",
                ped[0],
                ped[1],
                vh::native(N_DOES_ENTITY_EXIST, &ped)[0] & 0xFF,
                vh::native(N_LOADING_SCREEN_ACTIVE, &[])[0] & 0xFF,
                vh::native(N_SCREEN_FADED_OUT, &[])[0] & 0xFF
            ));
        }
        return;
    }
    let Some(mut view) = radio::list() else { return };
    // 1. Build what is missing.
    let names = [p.config.name_1.clone(), p.config.name_2.clone()];
    for (slot, ch) in p.config.channels.clone().into_iter().enumerate() {
        if p.stations.iter().any(|s| s.channel == ch) {
            continue;
        }
        let st = match radio::build(&view, ch, &names[(ch - 1) as usize], slot as u32 + 1, volume_db()) {
            Ok(st) => st,
            Err(why) => {
                // Retried on every pass; said three times, then once a minute.
                p.build_failures += 1;
                if p.build_failures <= 3 || p.build_failures % 240 == 0 {
                    log::warn(&format!("could not build the station for NTS {ch}: {why}; retrying"));
                }
                return;
            }
        };
        log::info(&format!("built station {} ({:#x}) in block {:#x}", st.name, st.hash, st.block));
        BLOCK_OF[(ch - 1) as usize].store(st.block, Ordering::SeqCst);
        p.stations.push(st);
    }
    start_streams(p);
    // 2. Decks the game dropped get rebuilt (a fresh deck starts at the game's
    //    default level, so the volume is set again).
    for st in &p.stations {
        if !engine::deck::deck_is_ours(st.block) {
            let ok = engine::deck::add_deck(st.block) && engine::deck::adopt_deck(st.block);
            engine::deck::set_volume(st.block, volume_db());
            log::info(&format!("re-added the endless track for {}: {ok}", st.name));
        }
    }
    // 3. On the wheel (each placement changes the list, so it is read again).
    for st in &p.stations {
        if view.stations.contains(&st.block) {
            continue;
        }
        if !radio::place_on_wheel(&view, st.block) {
            return;
        }
        let Some(fresh) = radio::list() else { return };
        view = fresh;
    }
    // 4. Rows (with the tile keys), names, clock.
    load_pool_tiles(p);
    let rows_ok = radio::ensure_rows(view.manager, &p.stations, |ch| {
        let idx = (ch - 1) as usize;
        if p.tiles[idx] == Tile::Ready { p.tile_keys[idx] } else { (0, 0) }
    });
    if p.names == Names::Pending {
        if p.stations.iter().all(|st| engine::labels::set_name(st.channel, &st.name)) {
            p.names = Names::Done;
            log::info("station names set");
        } else if engine::labels::failed() {
            p.names = Names::GaveUp;
        }
    }
    let mut started = true;
    for st in &p.stations {
        started &= engine::deck::ensure_started(st.block);
    }
    // 5. NPC pickers.
    if !p.world_set && p.stations.len() == p.config.channels.len() {
        p.world_set = true;
        let blocks: Vec<u64> = p.stations.iter().map(|s| s.block).collect();
        engine::world::set_ours(&blocks);
        engine::world::set_share(SHARE.load(Ordering::Relaxed).max(0) as u32);
    }
    let now_settled = rows_ok && started && p.stations.len() == p.config.channels.len();
    if now_settled && !p.settled && std::mem::take(&mut p.bridged) && !vise::luau_loaded() {
        // The bridge is a Luau script; VISE only runs it with its Luau plugin
        // loaded. VODKA 0.9's mod profiles start with every switch off.
        log::warn("VISE's Luau plugin (vise-luau.asi) is not loaded, so the wheel tiles stay blank. In the VODKA launcher: Mods, VISE, turn on vise-luau.asi and the script nts_radio_bridge.luau");
    }
    if now_settled && !p.settled {
        log::info(&format!("{} NTS stations on the wheel (text hook {}, tiles {})", p.stations.len(), engine::labels::hooked(), p.tiles.iter().filter(|t| **t == Tile::Ready).count()));
        // Force the song lines after every (re)settle.
        p.shown_revision = [0, 0];
    }
    p.settled = now_settled;
}

/// Writes the show name and city under the station name when the schedule
/// changed. The check is one atomic load per station.
fn refresh_song_text(p: &mut Plugin) {
    let Some(schedule) = &p.schedule else { return };
    if engine::labels::failed() {
        return;
    }
    for st in &p.stations {
        let idx = (st.channel - 1) as usize;
        let revision = schedule.revision(st.channel);
        if revision == 0 || revision == p.shown_revision[idx] {
            continue;
        }
        let np = schedule.now(st.channel);
        let artist = if np.location.is_empty() { "NTS Live".to_string() } else { format!("NTS Live  ·  {}", np.location) };
        if engine::labels::set_song(st.block, st.channel, &np.show, &artist) {
            p.shown_revision[idx] = revision;
        }
    }
}

fn apply_menu(p: &mut Plugin) {
    if !MENU_DIRTY.swap(false, Ordering::Relaxed) {
        return;
    }
    let volume = volume_db();
    for st in &p.stations {
        engine::deck::set_volume(st.block, volume);
    }
    let share = SHARE.load(Ordering::Relaxed).max(0) as u32;
    if p.world_set {
        engine::world::set_share(share);
    }
    log::info(&format!("settings: volume {volume} dB, share {share}%"));
}

/// Verbose only: buffer state once a minute.
fn stats(p: &Plugin) {
    let Some(feeds) = FEEDS.get() else { return };
    for (i, f) in feeds.iter().enumerate() {
        let Some(f) = f else { continue };
        let show = p.schedule.as_ref().map(|s| s.now(i as u8 + 1).show).unwrap_or_default();
        log::info(&format!(
            "NTS {}: connected={} queued={:.1}s underruns={} now=\"{}\"",
            i + 1,
            f.connected.load(Ordering::Relaxed),
            f.queued_seconds(),
            f.underruns.load(Ordering::Relaxed),
            show
        ));
    }
}

// ---- ViceMenu page -------------------------------------------------------------

fn leak(text: &str) -> *const std::ffi::c_char {
    Box::leak(CString::new(text).unwrap().into_boxed_c_str()).as_ptr()
}

unsafe extern "C" fn on_menu(_page: i32, item: i32, value: i32, _ctx: *mut c_void) {
    match item {
        0 => VOLUME_TENTHS.store(value * 10, Ordering::SeqCst),
        1 => SHARE.store(value, Ordering::SeqCst),
        _ => return,
    }
    MENU_DIRTY.store(true, Ordering::SeqCst);
}

fn add_menu_page(module: *mut c_void) {
    let Some(page) = vh::menuPageAdd(module, leak("NTS Radio")) else { return };
    if page < 0 {
        return;
    }
    let item = |kind: i32, label: &str, value: i32, min: i32, max: i32, step: i32| vh::MenuItem {
        size: std::mem::size_of::<vh::MenuItem>() as u32,
        kind,
        label: leak(label),
        options: std::ptr::null(),
        value,
        min,
        max,
        step,
        link: 0,
        callback: Some(on_menu),
        ctx: std::ptr::null_mut(),
    };
    let _ = vh::menuItemAdd(page, &item(vh::ITEM_SLIDER, "Volume (dB)", volume_db().round() as i32, -20, 10, 1));
    let _ = vh::menuItemAdd(page, &item(vh::ITEM_SLIDER, "NPC share per station (%)", SHARE.load(Ordering::Relaxed), 0, 50, 5));
    let _ = vh::menuItemAdd(page, &item(vh::ITEM_INFO, "NTS 1 and NTS 2 live from nts.live. Edit nts_radio.toml for more.", 0, 0, 0, 0));
}
