//! nts_radio.toml next to nts_radio.asi. Missing file = defaults; a default
//! file is written on first start so the user has something to edit. Keys the
//! plugin no longer knows (from older versions) are ignored.

use serde::Deserialize;
use std::path::Path;

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Which NTS channels get a station. 1 and/or 2.
    pub channels: Vec<u8>,
    /// Station names on the wheel.
    pub name_1: String,
    pub name_2: String,
    /// Gain in dB applied on top of the game's radio level. 0 = as the game's stations.
    pub volume_db: f32,
    /// Chance (percent) that an NPC vehicle or venue picking a station gets each NTS channel.
    pub world_share: u32,
    /// Seconds of audio kept decoded ahead of the game: the delay behind live.
    pub buffer_seconds: f32,
    /// Wheel tile pictures (PNG) in the plugin folder, one per channel.
    pub logo_file_1: String,
    pub logo_file_2: String,
    /// Live stream URLs (defaults are NTS's public relays; they redirect to an edge).
    pub stream_1: String,
    pub stream_2: String,
    /// NTS live schedule endpoint.
    pub live_api: String,
    /// How often (seconds) the schedule is re-read when no show boundary is near.
    pub schedule_poll_seconds: u64,
    /// Extra log lines (per-emitter starts, buffer statistics).
    pub verbose: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            channels: vec![1, 2],
            name_1: "NTS 1".into(),
            name_2: "NTS 2".into(),
            volume_db: 0.0,
            world_share: 10,
            buffer_seconds: 2.5,
            logo_file_1: "nts_logo_1.png".into(),
            logo_file_2: "nts_logo_2.png".into(),
            stream_1: "https://stream-relay-geo.ntslive.net/stream".into(),
            stream_2: "https://stream-relay-geo.ntslive.net/stream2".into(),
            live_api: "https://www.nts.live/api/v2/live".into(),
            schedule_poll_seconds: 300,
            verbose: false,
        }
    }
}

pub const DEFAULT_TOML: &str = r#"# nts_radio.toml - NTS Radio 1 & 2 for GTA VI
# Edit, save, restart the game.

# Which NTS channels get a station on the wheel: [1], [2] or [1, 2]
channels = [1, 2]
name_1 = "NTS 1"
name_2 = "NTS 2"

# Gain in dB on top of the game's radio level (negative = quieter)
volume_db = 0.0

# Percent of NPC vehicles / venues picking a station that get each NTS channel
world_share = 10

# Seconds of audio decoded ahead of the game (delay behind live). 2 to 4 is sane.
buffer_seconds = 2.5

# Wheel tiles (PNG, square), in this folder
logo_file_1 = "nts_logo_1.png"
logo_file_2 = "nts_logo_2.png"

# Advanced
stream_1 = "https://stream-relay-geo.ntslive.net/stream"
stream_2 = "https://stream-relay-geo.ntslive.net/stream2"
live_api = "https://www.nts.live/api/v2/live"
schedule_poll_seconds = 300
verbose = false
"#;

pub fn load(folder: &Path) -> Config {
    let path = folder.join("nts_radio.toml");
    match std::fs::read_to_string(&path) {
        Ok(text) => match toml::from_str::<Config>(&text) {
            Ok(c) => tidy(c),
            Err(e) => {
                crate::log::warn(&format!("nts_radio.toml could not be read ({e}); using defaults"));
                Config::default()
            }
        },
        Err(_) => {
            let _ = std::fs::write(&path, DEFAULT_TOML);
            Config::default()
        }
    }
}

fn tidy(mut c: Config) -> Config {
    c.channels.retain(|ch| *ch == 1 || *ch == 2);
    c.channels.sort_unstable();
    c.channels.dedup();
    c.world_share = c.world_share.min(50);
    c.buffer_seconds = c.buffer_seconds.clamp(1.0, 8.0);
    c.volume_db = c.volume_db.clamp(-40.0, 12.0);
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_file_parses_to_the_defaults() {
        let c: Config = toml::from_str(DEFAULT_TOML).unwrap();
        let d = Config::default();
        assert_eq!(c.channels, d.channels);
        assert_eq!(c.volume_db, d.volume_db);
        assert_eq!(c.logo_file_2, d.logo_file_2);
        assert_eq!(c.stream_2, d.stream_2);
    }

    #[test]
    fn keys_from_older_versions_are_ignored_and_values_are_tidied() {
        let c: Config = toml::from_str("channels = [2, 2, 7, 1]\noverlay = \"always\"\nshow_art = true\nvolume_db = -4.0\nworld_share = 400\n").unwrap();
        let c = tidy(c);
        assert_eq!(c.channels, vec![1, 2]);
        assert_eq!(c.volume_db, -4.0);
        assert_eq!(c.world_share, 50);
    }
}
