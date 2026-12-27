//! Guarded memory access on the game process. Every read of game memory goes
//! through ReadProcessMemory so a stale pointer yields None instead of a crash.
//! Writes go through WriteProcessMemory (data pages only; we never patch code
//! ourselves, ViceHook's hookInstall does that).

use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::win;

static BASE: AtomicU64 = AtomicU64::new(0);

pub fn set_base(base: u64) {
    BASE.store(base, Ordering::SeqCst);
}

pub fn base() -> u64 {
    BASE.load(Ordering::Relaxed)
}

/// Absolute address of an RVA in the game image.
#[inline]
pub fn rva(offset: u64) -> u64 {
    base() + offset
}

pub fn read<T: Copy>(at: u64) -> Option<T> {
    if at < 0x10000 {
        return None;
    }
    let mut value = std::mem::MaybeUninit::<T>::uninit();
    let size = std::mem::size_of::<T>();
    let mut done = 0usize;
    let ok = unsafe { win::ReadProcessMemory(win::GetCurrentProcess(), at as *const c_void, value.as_mut_ptr() as *mut c_void, size, &mut done) } != 0 && done == size;
    ok.then(|| unsafe { value.assume_init() })
}

pub fn read_bytes(at: u64, n: usize) -> Option<Vec<u8>> {
    if at < 0x10000 {
        return None;
    }
    let mut out = vec![0u8; n];
    let mut done = 0usize;
    let ok = unsafe { win::ReadProcessMemory(win::GetCurrentProcess(), at as *const c_void, out.as_mut_ptr() as *mut c_void, n, &mut done) } != 0 && done == n;
    ok.then_some(out)
}

pub fn read_vec<T: Copy + Default>(at: u64, count: usize) -> Option<Vec<T>> {
    if at < 0x10000 {
        return None;
    }
    let mut out = vec![T::default(); count];
    let size = count * std::mem::size_of::<T>();
    let mut done = 0usize;
    let ok = unsafe { win::ReadProcessMemory(win::GetCurrentProcess(), at as *const c_void, out.as_mut_ptr() as *mut c_void, size, &mut done) } != 0 && done == size;
    ok.then_some(out)
}

pub fn write<T: Copy>(at: u64, value: T) -> bool {
    write_slice(at, std::slice::from_ref(&value))
}

pub fn write_slice<T: Copy>(at: u64, values: &[T]) -> bool {
    if at < 0x10000 {
        return false;
    }
    let size = std::mem::size_of_val(values);
    let mut done = 0usize;
    unsafe { win::WriteProcessMemory(win::GetCurrentProcess(), at as *mut c_void, values.as_ptr() as *const c_void, size, &mut done) != 0 && done == size }
}

/// Unchecked read for hot paths that already validated the pointer.
#[inline]
pub fn peek<T: Copy>(at: u64) -> T {
    unsafe { (at as *const T).read_unaligned() }
}

#[inline]
pub fn poke<T: Copy>(at: u64, value: T) {
    unsafe { (at as *mut T).write_unaligned(value) }
}

pub fn starts_with(at: u64, code: &[u8]) -> bool {
    read_bytes(at, code.len()).is_some_and(|found| found == code)
}

/// Function pointer at an absolute address.
pub fn func<F: Copy>(at: u64) -> F {
    const { assert!(std::mem::size_of::<F>() == 8) };
    unsafe { std::mem::transmute_copy(&at) }
}

pub fn game_func<F: Copy>(offset: u64) -> F {
    func(rva(offset))
}
