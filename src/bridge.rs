//! Under VISE the wheel tiles come from VISE's own picture service, which only
//! its Luau API exposes reliably. The plugin drops a tiny script into VISE's
//! scripts folder; the script loads each tile PNG once and then stops its
//! timer. The script text only depends on the channel list, so it is written
//! once and VISE never has to reload it afterwards.

use std::path::Path;

use crate::log;

pub const SCRIPT_NAME: &str = "nts_radio_bridge.luau";
pub const TILE_DIR: &str = "nts_radio";

pub fn tile_file(channel: u8) -> String {
    format!("nts_tile_{channel}.png")
}

fn script(channels: &[u8]) -> String {
    let tiles: String = channels
        .iter()
        .map(|ch| format!("    {{ path = \"{TILE_DIR}/{}\", name = \"{}\" }},\n", tile_file(*ch), crate::engine::logo::texture_name(*ch)))
        .collect();
    SCRIPT.replace("__TILES__", &tiles)
}

/// Copies a tile PNG into <scripts>/nts_radio/ when it is missing there or the
/// source changed (size or modification time).
pub fn sync_tile(source: &Path, scripts_dir: &Path, channel: u8) -> bool {
    let dir = scripts_dir.join(TILE_DIR);
    let dest = dir.join(tile_file(channel));
    let Ok(src) = std::fs::metadata(source) else {
        // No source: fine as long as a copy from an earlier run is there.
        return dest.exists();
    };
    let current = std::fs::metadata(&dest).is_ok_and(|d| d.len() == src.len() && d.modified().ok() >= src.modified().ok());
    if current {
        return true;
    }
    let _ = std::fs::create_dir_all(&dir);
    std::fs::copy(source, &dest).is_ok()
}

/// Writes <scripts>/nts_radio_bridge.luau unless it is already current.
pub fn install(scripts_dir: &Path, channels: &[u8]) -> bool {
    let path = scripts_dir.join(SCRIPT_NAME);
    let text = script(channels);
    if std::fs::read_to_string(&path).is_ok_and(|old| old == text) {
        return true;
    }
    match std::fs::write(&path, text) {
        Ok(()) => {
            log::info(&format!("wrote {}", path.display()));
            true
        }
        Err(e) => {
            log::warn(&format!("could not write {} ({e}); the wheel tiles stay blank", path.display()));
            false
        }
    }
}

const SCRIPT: &str = r#"-- nts_radio bridge: written by nts_radio.asi, overwritten when the plugin changes it.
-- Loads the NTS wheel tiles through VISE's picture service, then stops its timer.
-- The script stays loaded on purpose: VISE keeps a picture for as long as the
-- script that loaded it lives.
local TILES = {
__TILES__}
local done = {}
local last_error = {}
local tries = 0
local finished = false
local timer = nil

-- true: all loaded. false: try again later. nil: this VISE cannot load pictures.
local function attempt()
    local gameui = vise.gameui
    if gameui == nil or type(gameui.picture_load) ~= "function" then
        return nil
    end
    local all = true
    for i, tile in ipairs(TILES) do
        if not done[i] then
            local key, err = gameui.picture_load(tile.path, tile.name)
            if type(key) == "string" then
                done[i] = true
                vise.log("nts_radio bridge: tile " .. tile.name .. " loaded (" .. key .. ")")
            else
                all = false
                local why = tostring(err)
                if last_error[i] ~= why then
                    last_error[i] = why
                    vise.log("nts_radio bridge: " .. tile.path .. " not loaded yet: " .. why)
                end
            end
        end
    end
    return all
end

timer = vise.timer.every(2000, function()
    if finished then
        return
    end
    tries = tries + 1
    -- Every 2 s for the first minute, then every 30 s (a long stay in the main menu).
    if tries > 30 and tries % 15 ~= 0 then
        return
    end
    local ok, all = pcall(attempt)
    if not ok then
        if last_error[0] ~= tostring(all) then
            last_error[0] = tostring(all)
            vise.log("nts_radio bridge: " .. tostring(all))
        end
        return
    end
    if all == nil then
        vise.log("nts_radio bridge: this VISE has no picture_load; the wheel tiles stay blank")
    end
    if all ~= false then
        finished = true
        pcall(vise.timer.cancel, timer)
    end
end)
"#;

#[cfg(test)]
mod tests {
    #[test]
    fn the_script_lists_one_tile_per_channel() {
        let s = super::script(&[1, 2]);
        assert!(s.contains("{ path = \"nts_radio/nts_tile_1.png\", name = \"nts_radio_tile_1\" },"));
        assert!(s.contains("{ path = \"nts_radio/nts_tile_2.png\", name = \"nts_radio_tile_2\" },"));
        assert!(!s.contains("__TILES__"));
        assert_eq!(super::script(&[2]).matches("nts_tile_").count(), 1);
        // The text only depends on the channel list: VISE never has to reload it.
        assert_eq!(super::script(&[1, 2]), s);
    }

    #[test]
    fn tiles_are_copied_once_and_again_only_when_the_source_changes() {
        let root = std::env::temp_dir().join(format!("nts_radio_bridge_test_{}", std::process::id()));
        let scripts = root.join("scripts");
        std::fs::create_dir_all(&root).unwrap();
        let png = root.join("logo.png");
        let dest = scripts.join(super::TILE_DIR).join(super::tile_file(1));
        assert!(!super::sync_tile(&png, &scripts, 1), "no source and no earlier copy");
        std::fs::write(&png, b"first").unwrap();
        assert!(super::sync_tile(&png, &scripts, 1));
        assert_eq!(std::fs::read(&dest).unwrap(), b"first");
        let copied_at = std::fs::metadata(&dest).unwrap().modified().unwrap();
        assert!(super::sync_tile(&png, &scripts, 1));
        assert_eq!(std::fs::metadata(&dest).unwrap().modified().unwrap(), copied_at, "unchanged source: no second copy");
        std::fs::write(&png, b"a different picture").unwrap();
        assert!(super::sync_tile(&png, &scripts, 1));
        assert_eq!(std::fs::read(&dest).unwrap(), b"a different picture");
        std::fs::remove_file(&png).unwrap();
        assert!(super::sync_tile(&png, &scripts, 1), "the earlier copy still serves when the source is gone");
        assert!(super::install(&scripts, &[1]));
        let written = std::fs::metadata(scripts.join(super::SCRIPT_NAME)).unwrap().modified().unwrap();
        assert!(super::install(&scripts, &[1]));
        assert_eq!(std::fs::metadata(scripts.join(super::SCRIPT_NAME)).unwrap().modified().unwrap(), written, "same script: not rewritten");
        let _ = std::fs::remove_dir_all(&root);
    }
}
