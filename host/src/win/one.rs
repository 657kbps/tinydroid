//! Windows helpers for process ancestry (--program) and window IPC (no machine-wide single-instance lock).
use super::api::*;
use super::window::CLASS;

#[link(name = "kernel32")]
extern "system" {
    fn QueryFullProcessImageNameW(p: H, how: u32, b: *mut u16, n: *mut u32) -> i32;
}
#[link(name = "user32")]
extern "system" { fn IsWindowVisible(w: H) -> i32; }

pub fn give(_p: H) {}
pub fn let_go() {}

/// Has the device started this process, with this same program?
pub fn child() -> bool {
    unsafe {
        let me = GetCurrentProcessId();
        let l = CreateToolhelp32Snapshot(2, 0);
        if l == BAD { return false; }
        let (mut e, mut all): (Program, Vec<(u32, u32)>) = (std::mem::zeroed(), vec![]);
        e.size = std::mem::size_of::<Program>() as u32;
        let mut more = Process32FirstW(l, &mut e);
        while more != 0 { all.push((e.pid, e.parent)); more = Process32NextW(l, &mut e); }
        CloseHandle(l);
        let file = |p: u32| {
            let h = OpenProcess(0x1000, 0, p);
            let (mut b, mut n) = (vec![0u16; 32768], 32768);
            let ok = QueryFullProcessImageNameW(h, 0, b.as_mut_ptr(), &mut n) != 0;
            if h != 0 { CloseHandle(h); }
            ok.then(|| b[..n as usize].to_vec())
        };
        let Some(f) = file(me) else { return false };
        let mut p = me;
        for _ in 0..all.len() {
            p = all.iter().find(|x| x.0 == p).map_or(0, |x| x.1);
            if p == 0 { return false; }
            if file(p).as_ref() == Some(&f) { return true; }
        }
        false
    }
}

// ---- window IPC (used for OAuth callback forwarding) ----
/// Who is there? Answers with its version.
pub const WELL: u32 = 0x8002;
/// As a number: 1.2.3 is 1_001_002_003
pub fn version() -> usize { env!("CARGO_PKG_VERSION").split('.').fold(1, |a, x| a * 1000 + x.parse::<usize>().unwrap_or(0) % 1000) }
/// What WM_COPYDATA brings: the folder of the device and an address for one of its apps, or files to open, a line for each
#[repr(C)] pub struct Copied { pub kind: usize, pub n: u32, pub p: *const u8 }
pub const LINK: usize = 0x4d4c_4e4b;
pub const FILES: usize = 0x4d4c_4e4c;
unsafe fn front(w: H) { if IsIconic(w) != 0 { ShowWindow(w, 9); } SetForegroundWindow(w); }
/// Give one of these to a matching running window, and bring it to the front. False: no window took it.
pub fn tell(kind: usize, s: &str) -> bool {
    let (c, mut w) = (Copied { kind, n: s.len() as u32, p: s.as_ptr() }, 0);
    loop {
        w = unsafe { FindWindowExW(0, w, wide(CLASS).as_ptr(), std::ptr::null()) };
        if w == 0 { return false; }
        if unsafe { IsWindowVisible(w) } == 0 { continue; }
        let mut r = 0;
        unsafe { if SendMessageTimeoutW(w, 0x4a, 0, &c as *const Copied as isize, 2, 3000, &mut r) != 0 && r == 1 { front(w); return true; } }
    }
}
