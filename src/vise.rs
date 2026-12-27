//! VISE (VI Script Extender) detection. When VISE's core is in the process,
//! wheel tiles are loaded by a small Luau script through VISE's picture service
//! (see `bridge`); everything else works the same under both hosts.

use std::sync::OnceLock;

use crate::win;

static CORE: OnceLock<bool> = OnceLock::new();

/// True when VISE's core is loaded (ExtendedShops and friends run on it).
pub fn present() -> bool {
    *CORE.get_or_init(|| !unsafe { win::GetModuleHandleW(win::wide("vise_core.dll").as_ptr()) }.is_null())
}

/// True when VISE's Luau plugin is in the process (it runs the tile bridge).
/// Checked when the tiles are set up, after VISE has loaded its plugins.
pub fn luau_loaded() -> bool {
    ["vise-luau.asi", "vise_luau.asi", "vise-luau.dll"]
        .iter()
        .any(|name| !unsafe { win::GetModuleHandleW(win::wide(name).as_ptr()) }.is_null())
}
