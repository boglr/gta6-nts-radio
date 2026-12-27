//! Minimal Win32 bindings (kernel32 only). No windows-sys to keep the DLL small.
#![allow(non_snake_case, clippy::missing_safety_doc)]

use std::ffi::c_void;

pub type HMODULE = *mut c_void;

pub const MEM_COMMIT_RESERVE: u32 = 0x3000;
pub const PAGE_READWRITE: u32 = 0x04;
pub const PAGE_EXECUTE_READWRITE: u32 = 0x40;
pub const DLL_PROCESS_ATTACH: u32 = 1;
pub const DLL_PROCESS_DETACH: u32 = 0;

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    pub fn GetModuleHandleW(name: *const u16) -> HMODULE;
    pub fn GetProcAddress(module: HMODULE, name: *const u8) -> *const c_void;
    pub fn GetModuleFileNameW(module: HMODULE, out: *mut u16, cap: u32) -> u32;
    pub fn VirtualAlloc(at: *mut c_void, size: usize, kind: u32, protect: u32) -> *mut c_void;
    pub fn ReadProcessMemory(process: HMODULE, at: *const c_void, out: *mut c_void, size: usize, done: *mut usize) -> i32;
    pub fn WriteProcessMemory(process: HMODULE, at: *mut c_void, data: *const c_void, size: usize, done: *mut usize) -> i32;
    pub fn GetCurrentProcess() -> HMODULE;
    pub fn GetTickCount64() -> u64;
    pub fn GetCurrentThread() -> HMODULE;
    pub fn SetThreadPriority(thread: HMODULE, priority: i32) -> i32;
}

const THREAD_PRIORITY_BELOW_NORMAL: i32 = -1;

/// For our worker threads: the game's threads always win a core over them.
pub fn lower_thread_priority() {
    unsafe {
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Folder that holds this DLL (the ViceHook mods folder), as a path string.
pub fn module_folder(module: HMODULE) -> Option<std::path::PathBuf> {
    let mut buf = vec![0u16; 1024];
    let len = unsafe { GetModuleFileNameW(module, buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if len == 0 || len >= buf.len() {
        return None;
    }
    let path = std::path::PathBuf::from(String::from_utf16_lossy(&buf[..len]));
    path.parent().map(|p| p.to_path_buf())
}

pub fn alloc_rw(size: usize) -> Option<u64> {
    let p = unsafe { VirtualAlloc(std::ptr::null_mut(), size, MEM_COMMIT_RESERVE, PAGE_READWRITE) };
    (!p.is_null()).then_some(p as u64)
}

pub fn alloc_rwx(size: usize) -> Option<u64> {
    let p = unsafe { VirtualAlloc(std::ptr::null_mut(), size, MEM_COMMIT_RESERVE, PAGE_EXECUTE_READWRITE) };
    (!p.is_null()).then_some(p as u64)
}

// Host-side stubs so the pure modules can be unit-tested on Linux.
#[cfg(not(windows))]
mod stubs {
    use super::*;
    pub unsafe fn GetModuleHandleW(_: *const u16) -> HMODULE { std::ptr::null_mut() }
    pub unsafe fn GetProcAddress(_: HMODULE, _: *const u8) -> *const c_void { std::ptr::null() }
    pub unsafe fn GetModuleFileNameW(_: HMODULE, _: *mut u16, _: u32) -> u32 { 0 }
    pub unsafe fn VirtualAlloc(_: *mut c_void, size: usize, _: u32, _: u32) -> *mut c_void {
        let layout = std::alloc::Layout::from_size_align(size.max(1), 16).unwrap();
        std::alloc::alloc_zeroed(layout) as *mut c_void
    }
    pub unsafe fn ReadProcessMemory(_: HMODULE, at: *const c_void, out: *mut c_void, size: usize, done: *mut usize) -> i32 {
        std::ptr::copy_nonoverlapping(at as *const u8, out as *mut u8, size); *done = size; 1
    }
    pub unsafe fn WriteProcessMemory(_: HMODULE, at: *mut c_void, data: *const c_void, size: usize, done: *mut usize) -> i32 {
        std::ptr::copy_nonoverlapping(data as *const u8, at as *mut u8, size); *done = size; 1
    }
    pub unsafe fn GetCurrentProcess() -> HMODULE { std::ptr::null_mut() }
    pub unsafe fn GetCurrentThread() -> HMODULE { std::ptr::null_mut() }
    pub unsafe fn SetThreadPriority(_: HMODULE, _: i32) -> i32 { 1 }
    pub unsafe fn GetTickCount64() -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
    }
}
#[cfg(not(windows))]
pub use stubs::*;
