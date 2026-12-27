//! ViceHook exports, resolved lazily through GetProcAddress on ViceHook.dll.
//! Nothing here links against ViceHook.lib, so the plugin loads even if an
//! optional export is missing (it is simply reported as unavailable).
#![allow(non_snake_case)]

use std::ffi::{c_char, c_void, CString};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

use crate::win::{self, HMODULE};

static VICEHOOK: OnceLock<usize> = OnceLock::new();

fn vicehook_module() -> HMODULE {
    *VICEHOOK.get_or_init(|| unsafe { win::GetModuleHandleW(win::wide("ViceHook.dll").as_ptr()) } as usize) as HMODULE
}

fn export(name: &str) -> usize {
    let module = vicehook_module();
    if module.is_null() {
        return 0;
    }
    let c = CString::new(name).unwrap();
    unsafe { win::GetProcAddress(module, c.as_ptr() as *const u8) as usize }
}

/// Declares a lazily resolved ViceHook export as a module-level function.
/// Each export is looked up once; a missing export makes the function return
/// `None` instead of faulting.
macro_rules! vh_export {
    ($(#[$meta:meta])* $name:ident ( $($arg:ident : $ty:ty),* ) $(-> $ret:ty)? ) => {
        $(#[$meta])*
        pub fn $name($($arg: $ty),*) -> Option<vh_export!(@ret $($ret)?)> {
            static SLOT: OnceLock<usize> = OnceLock::new();
            let at = *SLOT.get_or_init(|| export(stringify!($name)));
            if at == 0 { return None; }
            type Fn = unsafe extern "C" fn($($ty),*) $(-> $ret)?;
            let f: Fn = unsafe { std::mem::transmute(at) };
            Some(unsafe { f($($arg),*) })
        }
    };
    (@ret $ret:ty) => { $ret };
    (@ret) => { () };
}

pub type MenuCallback = unsafe extern "C" fn(i32, i32, i32, *mut c_void);

#[repr(C)]
pub struct MenuItem {
    pub size: u32,
    pub kind: i32,
    pub label: *const c_char,
    pub options: *const c_char,
    pub value: i32,
    pub min: i32,
    pub max: i32,
    pub step: i32,
    pub link: i32,
    pub callback: Option<MenuCallback>,
    pub ctx: *mut c_void,
}

pub const ITEM_SLIDER: i32 = 3;
pub const ITEM_INFO: i32 = 5;

vh_export!(scriptRegister(module: HMODULE, main: unsafe extern "C" fn()));
vh_export!(scriptUnregister(module: HMODULE));
vh_export!(scriptWait(ms: u32));
vh_export!(logLine(utf8: *const c_char));
vh_export!(getGameBase() -> *mut c_void);
vh_export!(getGameBuildName(out: *mut c_char, cap: i32) -> i32);
vh_export!(getLayerName(out: *mut c_char, cap: i32) -> i32);
vh_export!(showNotification(utf8: *const c_char));
vh_export!(nativeInit(id: u64));
vh_export!(nativePush64(cell: u64));
vh_export!(nativeCall() -> *mut u64);
vh_export!(hookInstall(module: HMODULE, target: *mut c_void, detour: *mut c_void, original: *mut *mut c_void, expected: *const c_void, expected_size: i32) -> i32);
vh_export!(hookRemove(id: i32) -> i32);
vh_export!(unloadHandlerRegister(module: HMODULE, handler: unsafe extern "C" fn()));
vh_export!(menuPageAdd(module: HMODULE, title: *const c_char) -> i32);
vh_export!(menuItemAdd(page: i32, item: *const MenuItem) -> i32);

// ---- Friendly wrappers -----------------------------------------------------

/// Whether the host exports `name` (without calling it).
pub fn has_export(name: &str) -> bool {
    export(name) != 0
}

pub fn log(text: &str) {
    if let Ok(c) = CString::new(format!("[nts_radio] {text}")) {
        let _ = logLine(c.as_ptr());
    }
}

pub fn notify(text: &str) {
    if let Ok(c) = CString::new(text) {
        let _ = showNotification(c.as_ptr());
    }
}

pub fn wait(ms: u32) {
    let _ = scriptWait(ms);
}

pub fn game_base() -> u64 {
    getGameBase().map(|p| p as u64).unwrap_or(0)
}

fn name_from(read: impl FnOnce(*mut c_char, i32) -> Option<i32>) -> String {
    let mut buf = [0 as c_char; 128];
    let n = read(buf.as_mut_ptr(), buf.len() as i32).unwrap_or(0).max(0) as usize;
    let bytes: Vec<u8> = buf[..n.min(buf.len())].iter().map(|c| *c as u8).collect();
    String::from_utf8_lossy(&bytes).trim_end_matches('\0').to_string()
}

pub fn build_name() -> String {
    name_from(getGameBuildName)
}

pub fn layer_name() -> String {
    name_from(getLayerName)
}

/// Calls a native by its 64-bit id; returns the two result cells.
pub fn native(id: u64, args: &[u64]) -> [u64; 2] {
    if nativeInit(id).is_none() {
        return [0, 0];
    }
    for a in args {
        let _ = nativePush64(*a);
    }
    match nativeCall() {
        Some(p) if !p.is_null() => unsafe { [*p, *p.add(1)] },
        _ => [0, 0],
    }
}

/// Installs an inline hook through ViceHook (MinHook underneath), only if the
/// target still starts with `expected`. The address of the original lands in
/// `original` directly, so it is in place as early as the host writes it; a
/// detour that still finds 0 there waits (see `engine::original_of`).
pub fn hook(module: HMODULE, target: u64, detour: u64, expected: &[u8], original: &AtomicU64) -> Option<i32> {
    let id = hookInstall(module, target as *mut c_void, detour as *mut c_void, original.as_ptr() as *mut *mut c_void, expected.as_ptr() as *const c_void, expected.len() as i32)?;
    if id <= 0 {
        return None;
    }
    if original.load(Ordering::SeqCst) == 0 {
        let _ = hookRemove(id);
        return None;
    }
    Some(id)
}
