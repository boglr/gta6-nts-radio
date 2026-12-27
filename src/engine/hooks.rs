//! A small inline-hook engine for hosts without ViceHook's `hookInstall`, or
//! whose `hookInstall` refuses (VISE's compatibility bridge). Only for functions whose first 5 bytes are
//! whole, position-independent instructions (pushes, `sub rsp, imm8`), which is
//! what our picker sites are; the caller passes the exact prologue bytes it has
//! already verified at the target.
//!
//! Layout: the target gets a 5-byte `jmp rel32` to a stub in a page allocated
//! within 2 GiB of the game image. The stub holds a 14-byte absolute jump to
//! our detour, and the trampoline (the saved prologue + an absolute jump back
//! to target+5) that the detour calls as "original".

use std::ffi::c_void;
use std::sync::Mutex;

use crate::win;

#[link(name = "kernel32")]
#[cfg(windows)]
unsafe extern "system" {
    fn VirtualProtect(at: *mut c_void, size: usize, protect: u32, old: *mut u32) -> i32;
    fn FlushInstructionCache(process: *mut c_void, at: *const c_void, size: usize) -> i32;
}
#[cfg(not(windows))]
unsafe fn VirtualProtect(_: *mut c_void, _: usize, _: u32, old: *mut u32) -> i32 {
    unsafe { *old = 0 };
    1
}
#[cfg(not(windows))]
unsafe fn FlushInstructionCache(_: *mut c_void, _: *const c_void, _: usize) -> i32 {
    1
}

const PAGE_EXECUTE_READWRITE: u32 = 0x40;
const SLOT: usize = 64; // per hook: 14 (jump to detour) + up to 5+14 (trampoline), padded
const PAGE: usize = 0x1000;

struct Arena {
    page: u64,
    used: usize,
}
static ARENA: Mutex<Option<Arena>> = Mutex::new(None);

pub struct Hook {
    pub target: u64,
    pub original: u64,
    saved: Vec<u8>,
    placed: Vec<u8>,
}

fn abs_jump(to: u64) -> [u8; 14] {
    let mut j = [0xFF, 0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    j[6..].copy_from_slice(&to.to_le_bytes());
    j
}

/// A RWX page within +-2 GiB of `near`, trying addresses below and above it.
fn near_page(near: u64) -> Option<u64> {
    let step = 0x1_0000u64;
    for i in 1..0x8000u64 {
        for cand in [near.checked_sub(i * step), near.checked_add(i * step)] {
            let Some(addr) = cand else { continue };
            if addr < 0x1_0000 {
                continue;
            }
            let p = unsafe { win::VirtualAlloc(addr as *mut c_void, PAGE, win::MEM_COMMIT_RESERVE, PAGE_EXECUTE_READWRITE) };
            if !p.is_null() {
                let got = p as u64;
                if (got as i128 - near as i128).abs() < 0x7000_0000 {
                    return Some(got);
                }
            }
        }
    }
    None
}

fn slot(near: u64) -> Option<u64> {
    let mut g = ARENA.lock().unwrap_or_else(|p| p.into_inner());
    if g.as_ref().is_none_or(|a| a.used + SLOT > PAGE) {
        *g = Some(Arena { page: near_page(near)?, used: 0 });
    }
    let a = g.as_mut()?;
    let at = a.page + a.used as u64;
    a.used += SLOT;
    Some(at)
}

fn patch(at: u64, bytes: &[u8]) -> bool {
    let mut old = 0u32;
    unsafe {
        if VirtualProtect(at as *mut c_void, bytes.len(), PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            return false;
        }
        // Park any thread arriving mid-patch on a 2-byte self-jump, write the
        // rest, then the first two bytes.
        if bytes.len() >= 2 {
            (at as *mut u16).write_volatile(0xFEEB);
            std::ptr::copy_nonoverlapping(bytes[2..].as_ptr(), (at + 2) as *mut u8, bytes.len() - 2);
            (at as *mut u16).write_volatile(u16::from_le_bytes([bytes[0], bytes[1]]));
        } else {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), at as *mut u8, bytes.len());
        }
        let mut again = 0u32;
        VirtualProtect(at as *mut c_void, bytes.len(), old, &mut again);
        FlushInstructionCache(win::GetCurrentProcess(), at as *const c_void, bytes.len());
    }
    true
}

/// Installs the hook. `prologue` must be the verified first bytes of the
/// target, at least 5 long and ending on an instruction boundary.
pub fn install(target: u64, detour: u64, prologue: &[u8]) -> Option<Hook> {
    if prologue.len() < 5 || !crate::engine::mem::starts_with(target, prologue) {
        return None;
    }
    let mut tramp = prologue.to_vec();
    tramp.extend_from_slice(&abs_jump(target + prologue.len() as u64));
    place(target, detour, prologue, &tramp)
}

/// Where a jump another mod placed at the start of a function leads:
/// `E9 rel32` or `FF 25 00000000 <abs64>`. None for anything else.
pub fn jump_destination(at: u64, code: &[u8]) -> Option<(u64, usize)> {
    match code {
        [0xE9, a, b, c, d, ..] => {
            let rel = i32::from_le_bytes([*a, *b, *c, *d]) as i64;
            Some(((at as i64 + 5 + rel) as u64, 5))
        }
        [0xFF, 0x25, 0, 0, 0, 0, rest @ ..] if rest.len() >= 8 => {
            Some((u64::from_le_bytes(rest[..8].try_into().ok()?), 14))
        }
        _ => None,
    }
}

/// Chains behind a jump another mod already put at `target`: our jump takes
/// its place, and "original" continues to where that jump led, so the other
/// mod's detour still runs for everything we pass on.
pub fn install_behind_jump(target: u64, detour: u64) -> Option<Hook> {
    let code = crate::engine::mem::read_bytes(target, 14)?;
    let (dest, len) = jump_destination(target, &code)?;
    place(target, detour, &code[..len], &abs_jump(dest))
}

/// Writes the stub (jump to detour + trampoline) and patches `target`, whose
/// first `saved.len()` bytes are replaced by a jump to the stub.
fn place(target: u64, detour: u64, saved: &[u8], tramp: &[u8]) -> Option<Hook> {
    if 16 + tramp.len() > SLOT {
        return None;
    }
    let s = slot(target)?;
    // [s .. s+14]  : jmp abs -> detour
    // [s+16 .. ]   : trampoline, called by the detour as "original"
    let mut code = Vec::with_capacity(SLOT);
    code.extend_from_slice(&abs_jump(detour));
    code.resize(16, 0x90);
    code.extend_from_slice(tramp);
    if !crate::engine::mem::write_slice(s, &code) {
        return None;
    }
    let rel = (s as i64 - (target as i64 + 5)) as i32;
    let mut jmp = vec![0xE9u8];
    jmp.extend_from_slice(&rel.to_le_bytes());
    jmp.resize(saved.len(), 0x90);
    if !patch(target, &jmp) {
        return None;
    }
    Some(Hook { target, original: s + 16, saved: saved.to_vec(), placed: jmp })
}

/// Puts the saved bytes back, unless someone has patched over our jump since
/// (then their patch is left alone).
pub fn remove(hook: &Hook) -> bool {
    crate::engine::mem::starts_with(hook.target, &hook.placed) && patch(hook.target, &hook.saved)
}

#[cfg(test)]
mod tests {
    use super::jump_destination;

    #[test]
    fn reads_both_kinds_of_jump_another_mod_leaves() {
        // E9 rel32, forwards and backwards
        assert_eq!(jump_destination(0x1000, &[0xE9, 0x10, 0, 0, 0, 0x90]), Some((0x1015, 5)));
        assert_eq!(jump_destination(0x1000, &[0xE9, 0xFB, 0xFF, 0xFF, 0xFF]), Some((0x1000, 5)));
        // FF 25 00000000 abs64
        let mut abs = vec![0xFF, 0x25, 0, 0, 0, 0];
        abs.extend_from_slice(&0x7FF6_1234_5678u64.to_le_bytes());
        assert_eq!(jump_destination(0x1000, &abs), Some((0x7FF6_1234_5678, 14)));
        // FF 25 with a displacement is not position-independent: refused
        let mut rip = abs.clone();
        rip[2] = 8;
        assert_eq!(jump_destination(0x1000, &rip), None);
        // a normal prologue is not a jump
        assert_eq!(jump_destination(0x1000, &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55]), None);
    }
}
