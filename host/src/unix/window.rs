//! Native GNOME-style window on Linux (--linux-window).
//!
//! Architecture:
//! - A lightweight child UI process (`--linux-window-ui`) dynamically loads
//!   `libgtk-4.so.1`, `libadwaita-1.so.0`, and (lazily) `libpulse-simple.so.0`.
//! - It runs completely outside `cold.rs` memory packing and survives `exec()`
//!   app switches seamlessly with zero flicker or lost window state.
//! - The runtime process communicates over an inherited Unix `socketpair`
//!   plus a `memfd` shared-memory framebuffer.
use std::ffi::{c_char, c_double, c_int, c_uint, c_void, CStr, CString};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tinydroid_core::gfx::geom::IRect;
use tinydroid_core::machine::Machine;

// ---- IPC message tags ----
// Runtime -> UI
const M_FRAME: u8 = 0x01;
const M_TITLE: u8 = 0x02;
const M_FPS: u8 = 0x03;
const M_GAME_HOW: u8 = 0x04;
const M_NET: u8 = 0x05;
const M_FULL: u8 = 0x06;
const M_TYPING: u8 = 0x07;
const M_CARET: u8 = 0x08;
const M_TURN: u8 = 0x09;
const M_TOAST: u8 = 0x0a;
const M_AUDIO: u8 = 0x0b;
const M_QUIT: u8 = 0x0c;
const M_OPEN_URL: u8 = 0x0d;
const M_REVEAL: u8 = 0x0e;
const M_PICK: u8 = 0x0f;
const M_KEYBOARD: u8 = 0x11;
const M_GAME_ON: u8 = 0x12;

// UI -> Runtime
const U_TOUCH: u8 = 0x81;
const U_WHEEL: u8 = 0x82;
const U_KEY: u8 = 0x83;
const U_TEXT: u8 = 0x84;
const U_COMPOSE: u8 = 0x85;
const U_ASK: u8 = 0x86;
const U_FRAME_ACK: u8 = 0x87;

// Ask kinds
const ASK_TURN: u8 = 1;
const ASK_METER: u8 = 2;
const ASK_FPS: u8 = 3;
const ASK_GAME: u8 = 4;
const ASK_FULL: u8 = 5;
const ASK_NET: u8 = 6;
const ASK_INSTALL: u8 = 7;
const ASK_CLOSE: u8 = 8;

/// Requests sent from the window UI process to the runtime loop.
#[derive(Debug, Clone, PartialEq)]
pub enum Ask {
    Install(String),
    Fps(u32),
    Turn,
    Meter,
    Full(bool),
    Game(&'static str),
    Net,
    Close,
}

// ---- Low-level framing helper (non-blocking buffered Unix stream) ----
struct Pipe {
    s: UnixStream,
    inp: Vec<u8>,
    out: Vec<u8>,
    closed: bool,
}

impl Pipe {
    fn new(s: UnixStream) -> Self {
        let _ = s.set_nonblocking(true);
        Self { s, inp: Vec::new(), out: Vec::new(), closed: false }
    }
    fn fd(&self) -> RawFd { self.s.as_raw_fd() }
    fn queue(&mut self, tag: u8, payload: &[u8]) {
        if self.closed { return; }
        self.out.push(tag);
        self.out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        self.out.extend_from_slice(payload);
    }
    fn flush(&mut self) -> bool {
        while !self.out.is_empty() {
            match self.s.write(&self.out) {
                Ok(0) => { self.closed = true; return false; }
                Ok(n) => { self.out.drain(..n); }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => { self.closed = true; return false; }
            }
        }
        if self.out.is_empty() && self.out.capacity() > 256 << 10 {
            self.out = Vec::new();
        }
        !self.closed
    }
    fn flush_blocking(&mut self, max_ms: u64) {
        let end = Instant::now() + Duration::from_millis(max_ms);
        while !self.out.is_empty() && !self.closed && Instant::now() < end {
            if !self.flush() { break; }
            if !self.out.is_empty() {
                super::sock::wait(&[(self.fd(), true)], 4_000_000);
            }
        }
    }
    fn fill(&mut self) -> bool {
        let mut buf = [0u8; 32768];
        loop {
            match self.s.read(&mut buf) {
                Ok(0) => { self.closed = true; return false; }
                Ok(n) => self.inp.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => { self.closed = true; return false; }
            }
        }
        !self.closed
    }
    fn next(&mut self) -> Option<(u8, Vec<u8>)> {
        if self.inp.len() < 5 { return None; }
        let tag = self.inp[0];
        let len = u32::from_le_bytes(self.inp[1..5].try_into().unwrap()) as usize;
        if len > 16 << 20 { self.closed = true; return None; }
        if self.inp.len() < 5 + len { return None; }
        let payload = self.inp[5..5 + len].to_vec();
        self.inp.drain(..5 + len);
        if self.inp.is_empty() && self.inp.capacity() > 256 << 10 {
            self.inp = Vec::new();
        }
        Some((tag, payload))
    }
}

// ---- Shared memory (memfd) helper ----
struct Shm {
    fd: RawFd,
    ptr: *mut u8,
    cap: usize,
}

impl Shm {
    fn create(bytes: usize) -> Result<Self, String> {
        let fd = unsafe {
            libc::syscall(libc::SYS_memfd_create, c"tinydroid-fb".as_ptr(), libc::MFD_CLOEXEC)
        } as RawFd;
        if fd < 0 {
            return Err(format!("memfd_create: {}", std::io::Error::last_os_error()));
        }
        let mut s = Self { fd, ptr: std::ptr::null_mut(), cap: 0 };
        s.ensure(bytes)?;
        Ok(s)
    }
    fn adopt(fd: RawFd) -> Result<Self, String> {
        let mut s = Self { fd, ptr: std::ptr::null_mut(), cap: 0 };
        s.remap_current()?;
        Ok(s)
    }
    fn size_of(fd: RawFd) -> usize {
        unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            if libc::fstat(fd, &mut st) != 0 { 0 } else { st.st_size.max(0) as usize }
        }
    }
    fn ensure(&mut self, bytes: usize) -> Result<(), String> {
        let need = bytes.max(4096);
        if need <= self.cap && !self.ptr.is_null() {
            return Ok(());
        }
        let new_cap = need.next_multiple_of(4096);
        if unsafe { libc::ftruncate(self.fd, new_cap as libc::off_t) } != 0 {
            return Err(format!("ftruncate: {}", std::io::Error::last_os_error()));
        }
        self.remap(new_cap)
    }
    fn remap_current(&mut self) -> Result<(), String> {
        let sz = Self::size_of(self.fd);
        if sz == 0 { return Ok(()); }
        if sz == self.cap && !self.ptr.is_null() { return Ok(()); }
        self.remap(sz)
    }
    fn remap(&mut self, sz: usize) -> Result<(), String> {
        if !self.ptr.is_null() && self.cap > 0 {
            unsafe { libc::munmap(self.ptr as *mut c_void, self.cap); }
            self.ptr = std::ptr::null_mut();
            self.cap = 0;
        }
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                sz,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                self.fd,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(format!("mmap shm: {}", std::io::Error::last_os_error()));
        }
        self.ptr = p as *mut u8;
        self.cap = sz;
        Ok(())
    }
}

impl Drop for Shm {
    fn drop(&mut self) {
        if !self.ptr.is_null() && self.cap > 0 {
            unsafe { libc::munmap(self.ptr as *mut c_void, self.cap); }
        }
    }
}

// ============================================================================
// Runtime-side client (lives inside the main Tinydroid process, survives exec)
// ============================================================================
pub struct WinClient {
    pipe: Pipe,
    shm: Shm,
    pub dev: (i32, i32),
    busy: bool,
    pub asks: Vec<Ask>,
    dirty_all: bool,
    pending_all: Option<IRect>,
}

impl WinClient {
    /// Start a fresh UI child process and connect to it.
    pub fn spawn(w: i32, h: i32, net: bool, data: &str) -> Result<Self, String> {
        let mut fds = [0 as c_int; 2];
        if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0, fds.as_mut_ptr()) } != 0 {
            return Err(format!("socketpair: {}", std::io::Error::last_os_error()));
        }
        let (parent_fd, child_fd) = (fds[0], fds[1]);
        let shm = Shm::create((w.max(1) as usize) * (h.max(1) as usize) * 4)?;
        let shm_fd = shm.fd;

        let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
        let mut cmd = std::process::Command::new(exe);
        cmd.args([
            "--linux-window-ui",
            &child_fd.to_string(),
            &shm_fd.to_string(),
            &w.to_string(),
            &h.to_string(),
            if net { "1" } else { "0" },
            data,
        ]);
        // Inherit child_fd and shm_fd, and terminate UI if parent dies unexpectedly.
        let parent_pid = unsafe { libc::getpid() };
        unsafe {
            cmd.pre_exec(move || {
                libc::fcntl(child_fd, libc::F_SETFD, 0);
                libc::fcntl(shm_fd, libc::F_SETFD, 0);
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                if libc::getppid() != parent_pid {
                    libc::_exit(1);
                }
                Ok(())
            });
        }
        let spawn_res = cmd.spawn();
        unsafe { libc::close(child_fd); }
        if let Err(e) = spawn_res {
            unsafe { libc::close(parent_fd); libc::close(shm_fd); }
            return Err(format!("cannot start Linux window UI: {e}"));
        }
        let stream = unsafe { UnixStream::from_raw_fd(parent_fd) };
        let mut client = Self {
            pipe: Pipe::new(stream),
            shm,
            dev: (w, h),
            busy: false,
            asks: Vec::new(),
            dirty_all: true,
            pending_all: None,
        };
        client.set_net(net);
        client.pipe.flush();
        Ok(client)
    }

    /// Re-adopt existing UI sockets across `exec()` (`become_`).
    pub fn resume(spec: &str, w: i32, h: i32, net: bool) -> Option<Self> {
        let (sf, mf) = spec.split_once(',')?;
        let sfd: RawFd = sf.parse().ok()?;
        let mfd: RawFd = mf.parse().ok()?;
        super::sock::alone(sfd);
        super::sock::alone(mfd);
        let stream = unsafe { UnixStream::from_raw_fd(sfd) };
        let shm = Shm::adopt(mfd).ok()?;
        let mut client = Self {
            pipe: Pipe::new(stream),
            shm,
            dev: (w, h),
            busy: false,
            asks: Vec::new(),
            dirty_all: true,
            pending_all: None,
        };
        client.set_net(net);
        client.turned(w, h);
        client.pipe.flush();
        Some(client)
    }

    /// Keep FDs inheritable across `exec()` and format `--linux-win-fds` value.
    pub fn keep(&self) -> String {
        super::inherit(self.pipe.fd());
        super::inherit(self.shm.fd);
        format!("{},{}", self.pipe.fd(), self.shm.fd)
    }

    pub fn closed(&self) -> bool { self.pipe.closed }
    pub fn ready(&self) -> bool { !self.busy && !self.pipe.closed }

    pub fn sleep(&self, ns: u64, mut more: Vec<(super::sock::Sock, bool)>) {
        more.push((self.pipe.fd(), !self.pipe.out.is_empty()));
        super::sock::wait(&more, ns);
    }

    pub fn turned(&mut self, w: i32, h: i32) {
        self.dev = (w, h);
        self.busy = false;
        self.pending_all = None;
        self.dirty_all = true;
        let _ = self.shm.ensure((w.max(1) as usize) * (h.max(1) as usize) * 4);
        let mut p = [0u8; 8];
        p[0..4].copy_from_slice(&w.to_le_bytes());
        p[4..8].copy_from_slice(&h.to_le_bytes());
        self.pipe.queue(M_TURN, &p);
    }

    pub fn title(&mut self, title: &str, subtitle: &str) {
        let mut p = Vec::with_capacity(title.len() + 1 + subtitle.len());
        p.extend_from_slice(title.as_bytes());
        p.push(0);
        p.extend_from_slice(subtitle.as_bytes());
        self.pipe.queue(M_TITLE, &p);
    }

    pub fn fps(&mut self, n: u32) { self.pipe.queue(M_FPS, &n.to_le_bytes()); }
    pub fn chosen(&mut self, how: u8) { self.pipe.queue(M_GAME_HOW, &[how]); }
    pub fn set_net(&mut self, on: bool) { self.pipe.queue(M_NET, &[on as u8]); }
    pub fn full(&mut self, on: bool) { self.pipe.queue(M_FULL, &[on as u8]); }
    pub fn typing(&mut self, on: bool) { self.pipe.queue(M_TYPING, &[on as u8]); }
    pub fn keyboard(&mut self, on: bool) { self.pipe.queue(M_KEYBOARD, &[on as u8]); }
    pub fn game_on(&mut self, on: bool) { self.pipe.queue(M_GAME_ON, &[on as u8]); }
    pub fn open_url(&mut self, url: &str) { self.pipe.queue(M_OPEN_URL, url.as_bytes()); }
    pub fn reveal(&mut self, path: &str) { self.pipe.queue(M_REVEAL, path.as_bytes()); }
    pub fn pick(&mut self) { self.pipe.queue(M_PICK, &[]); }

    pub fn caret(&mut self, l: i32, t: i32, r: i32, b: i32) {
        let mut p = [0u8; 16];
        for (i, v) in [l, t, r, b].into_iter().enumerate() {
            p[i * 4..(i + 1) * 4].copy_from_slice(&v.to_le_bytes());
        }
        self.pipe.queue(M_CARET, &p);
    }

    pub fn audio(&mut self, pcm: &[i16]) {
        if pcm.is_empty() || self.pipe.out.len() > 256 << 10 { return; }
        let mut p = Vec::with_capacity(pcm.len() * 2);
        for s in pcm { p.extend_from_slice(&s.to_le_bytes()); }
        self.pipe.queue(M_AUDIO, &p);
    }

    pub fn quit(&mut self) {
        self.pipe.queue(M_QUIT, &[]);
        self.pipe.flush_blocking(200);
    }

    /// Write pixels into `memfd` and notify UI once the full frame is ready.
    pub fn show(&mut self, all: &IRect, part: &IRect, px: &[u8], stride: usize, more: bool) {
        let (w, h) = self.dev;
        if w <= 0 || h <= 0 { return; }
        let need = (w as usize) * (h as usize) * 4;
        if self.shm.ensure(need).is_err() || self.shm.ptr.is_null() { return; }
        let dst_stride = w as usize * 4;
        let pw = part.w().max(0) as usize;
        let ph = part.h().max(0) as usize;
        let short = stride < pw * 4;
        unsafe {
            let base = self.shm.ptr;
            for (dy, row) in px.chunks_exact(stride).take(ph).enumerate() {
                let y = part.t + dy as i32;
                if y < 0 || y >= h { continue; }
                let row_dst = base.add(y as usize * dst_stride + part.l.max(0) as usize * 4);
                let max_x = (w - part.l.max(0)).max(0) as usize;
                let cw = pw.min(max_x);
                if short {
                    for x in 0..cw {
                        let p16 = row[x * 2] as u32 | (row[x * 2 + 1] as u32) << 8;
                        let rgba = tinydroid_core::gfx::paint::from565(p16);
                        std::ptr::copy_nonoverlapping(rgba.to_le_bytes().as_ptr(), row_dst.add(x * 4), 4);
                    }
                } else {
                    std::ptr::copy_nonoverlapping(row.as_ptr(), row_dst, cw * 4);
                }
            }
        }
        let u = match self.pending_all {
            Some(prev) => prev.union(all),
            None => *all,
        };
        self.pending_all = Some(u);
        if part.b < all.b || more { return; }
        let full = self.pending_all.take().unwrap_or(*all);
        let send_rect = if self.dirty_all {
            self.dirty_all = false;
            IRect::new(0, 0, w, h)
        } else {
            full
        };
        let mut p = [0u8; 24];
        for (i, v) in [w, h, send_rect.l, send_rect.t, send_rect.w(), send_rect.h()].into_iter().enumerate() {
            p[i * 4..(i + 1) * 4].copy_from_slice(&v.to_le_bytes());
        }
        self.pipe.queue(M_FRAME, &p);
        self.busy = true;
        self.pipe.flush();
    }

    /// Receive UI events and forward input to `Machine`.
    pub fn pump(&mut self, m: &mut Machine) {
        if self.pipe.closed {
            self.asks.push(Ask::Close);
            return;
        }
        self.pipe.fill();
        while let Some((tag, d)) = self.pipe.next() {
            match tag {
                U_FRAME_ACK => self.busy = false,
                U_TOUCH if d.len() == 12 => {
                    let a = i32::from_le_bytes(d[0..4].try_into().unwrap());
                    let x = f32::from_le_bytes(d[4..8].try_into().unwrap());
                    let y = f32::from_le_bytes(d[8..12].try_into().unwrap());
                    m.touch(a, x, y);
                }
                U_WHEEL if d.len() == 17 => {
                    let x = f32::from_le_bytes(d[0..4].try_into().unwrap());
                    let y = f32::from_le_bytes(d[4..8].try_into().unwrap());
                    let dx = f32::from_le_bytes(d[8..12].try_into().unwrap());
                    let dy = f32::from_le_bytes(d[12..16].try_into().unwrap());
                    m.wheel(x, y, dx, dy, d[16] != 0);
                }
                U_KEY if d.len() == 12 => {
                    let a = i32::from_le_bytes(d[0..4].try_into().unwrap());
                    let c = i32::from_le_bytes(d[4..8].try_into().unwrap());
                    let meta = i32::from_le_bytes(d[8..12].try_into().unwrap());
                    m.key(a, c, meta);
                }
                U_TEXT => m.text(&String::from_utf8_lossy(&d)),
                U_COMPOSE => m.compose(&String::from_utf8_lossy(&d)),
                U_ASK if !d.is_empty() => match d[0] {
                    ASK_TURN => self.asks.push(Ask::Turn),
                    ASK_METER => self.asks.push(Ask::Meter),
                    ASK_FPS if d.len() >= 5 => {
                        let fps = u32::from_le_bytes(d[1..5].try_into().unwrap());
                        self.asks.push(Ask::Fps(fps));
                    }
                    ASK_GAME if d.len() >= 2 => {
                        let g = match d[1] { 1 => "on", 2 => "off", _ => "auto" };
                        self.asks.push(Ask::Game(g));
                    }
                    ASK_FULL if d.len() >= 2 => self.asks.push(Ask::Full(d[1] != 0)),
                    ASK_NET => self.asks.push(Ask::Net),
                    ASK_INSTALL => self.asks.push(Ask::Install(String::from_utf8_lossy(&d[1..]).into_owned())),
                    ASK_CLOSE => self.asks.push(Ask::Close),
                    _ => {}
                },
                _ => {}
            }
        }
        if self.pipe.closed {
            self.asks.push(Ask::Close);
        }
        self.pipe.flush();
    }

    pub fn take_asks(&mut self) -> Vec<Ask> {
        std::mem::take(&mut self.asks)
    }
}

// ============================================================================
// UI child process (pure GTK4 + libadwaita + PulseAudio, zero cold.rs hooks)
// ============================================================================

/// Entry point when invoked with `--linux-window-ui <sock> <shm> <w> <h> <net> <data>`.
pub fn run_ui_main(args: &[String]) -> i32 {
    if args.len() < 6 {
        eprintln!("--linux-window-ui: invalid arguments");
        return 2;
    }
    let sock_fd: RawFd = match args[0].parse() { Ok(v) => v, Err(_) => return 2 };
    let shm_fd: RawFd = match args[1].parse() { Ok(v) => v, Err(_) => return 2 };
    let w: i32 = args[2].parse().unwrap_or(720).max(100);
    let h: i32 = args[3].parse().unwrap_or(1280).max(100);
    let net = args[4] == "1";
    let data = args[5..].join(" ");
    match ui::run(sock_fd, shm_fd, w, h, net, data) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("linux-window: {e}");
            1
        }
    }
}

mod ui {
    use super::*;

    extern "C" {
        fn dlopen(n: *const c_char, f: c_int) -> *mut c_void;
        fn dlsym(h: *mut c_void, n: *const c_char) -> *mut c_void;
    }

    const RTLD_NOW_GLOBAL: c_int = 2 | 256;

    // Verified runtime enum values (checked against libgtk-4.so.1 4.22 / libadwaita-1.so.0 1.9)
    const GDK_MEMORY_R8G8B8A8: c_int = 5;
    const GTK_CONTENT_FIT_CONTAIN: c_int = 1;
    const GTK_ALIGN_FILL: c_int = 0;
    const GTK_SCROLL_BOTH_AXES: c_uint = 3;
    const GDK_SCROLL_UNIT_WHEEL: c_int = 0;
    const GDK_ACTION_COPY: c_uint = 1;
    const G_APPLICATION_NON_UNIQUE: c_int = 32;
    const ADW_TOOLBAR_STYLE_RAISED_BORDER: c_int = 2;
    const G_IO_IN: c_uint = 1;
    const G_IO_ERR: c_uint = 8;
    const G_IO_HUP: c_uint = 16;
    const G_SOURCE_REMOVE: c_int = 0;
    const G_SOURCE_CONTINUE: c_int = 1;

    const GDK_SHIFT_MASK: c_uint = 1;
    const GDK_LOCK_MASK: c_uint = 2;
    const GDK_CONTROL_MASK: c_uint = 4;
    const GDK_ALT_MASK: c_uint = 8;

    const PA_SAMPLE_S16LE: c_int = 3;
    const PA_STREAM_PLAYBACK: c_int = 1;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct GdkRectangle {
        x: c_int,
        y: c_int,
        width: c_int,
        height: c_int,
    }

    #[repr(C)]
    struct GSList {
        data: *mut c_void,
        next: *mut GSList,
    }

    #[repr(C)]
    struct PaSampleSpec {
        format: c_int,
        rate: u32,
        channels: u8,
    }

    type P = *mut c_void;
    type CStrP = *const c_char;
    type GType = usize;

    macro_rules! load_lib {
        ($name:literal) => {{
            let h = dlopen($name.as_ptr(), RTLD_NOW_GLOBAL);
            if h.is_null() {
                return Err(format!("missing shared library {:?} (use --serve 8080 without a window)", $name));
            }
            h
        }};
    }
    macro_rules! sym {
        ($lib:expr, $name:literal) => {{
            let p = dlsym($lib, $name.as_ptr());
            if p.is_null() {
                return Err(format!("missing symbol {:?}", $name));
            }
            std::mem::transmute(p)
        }};
    }

    struct Libs {
        // libadwaita
        adw_application_new: unsafe extern "C" fn(CStrP, c_int) -> P,
        adw_application_window_new: unsafe extern "C" fn(P) -> P,
        adw_application_window_set_content: unsafe extern "C" fn(P, P),
        adw_toolbar_view_new: unsafe extern "C" fn() -> P,
        adw_toolbar_view_add_top_bar: unsafe extern "C" fn(P, P),
        adw_toolbar_view_set_content: unsafe extern "C" fn(P, P),
        adw_toolbar_view_set_reveal_top_bars: unsafe extern "C" fn(P, c_int),
        adw_toolbar_view_set_top_bar_style: unsafe extern "C" fn(P, c_int),
        adw_toolbar_view_set_extend_content_to_top_edge: unsafe extern "C" fn(P, c_int),
        adw_header_bar_new: unsafe extern "C" fn() -> P,
        adw_header_bar_pack_start: unsafe extern "C" fn(P, P),
        adw_header_bar_pack_end: unsafe extern "C" fn(P, P),
        adw_header_bar_set_title_widget: unsafe extern "C" fn(P, P),
        adw_window_title_new: unsafe extern "C" fn(CStrP, CStrP) -> P,
        adw_window_title_set_title: unsafe extern "C" fn(P, CStrP),
        adw_window_title_set_subtitle: unsafe extern "C" fn(P, CStrP),
        adw_toast_overlay_new: unsafe extern "C" fn() -> P,
        adw_toast_overlay_set_child: unsafe extern "C" fn(P, P),
        adw_toast_overlay_add_toast: unsafe extern "C" fn(P, P),
        adw_toast_new: unsafe extern "C" fn(CStrP) -> P,
        adw_toast_set_timeout: unsafe extern "C" fn(P, c_uint),

        // libgtk-4
        gtk_window_set_default_size: unsafe extern "C" fn(P, c_int, c_int),
        gtk_window_set_title: unsafe extern "C" fn(P, CStrP),
        gtk_window_present: unsafe extern "C" fn(P),
        gtk_window_fullscreen: unsafe extern "C" fn(P),
        gtk_window_unfullscreen: unsafe extern "C" fn(P),
        gtk_button_new_from_icon_name: unsafe extern "C" fn(CStrP) -> P,
        gtk_button_set_icon_name: unsafe extern "C" fn(P, CStrP),
        gtk_toggle_button_new: unsafe extern "C" fn() -> P,
        gtk_toggle_button_set_active: unsafe extern "C" fn(P, c_int),
        gtk_menu_button_new: unsafe extern "C" fn() -> P,
        gtk_menu_button_set_icon_name: unsafe extern "C" fn(P, CStrP),
        gtk_menu_button_set_menu_model: unsafe extern "C" fn(P, P),
        gtk_widget_set_tooltip_text: unsafe extern "C" fn(P, CStrP),
        gtk_widget_add_css_class: unsafe extern "C" fn(P, CStrP),
        gtk_widget_set_focusable: unsafe extern "C" fn(P, c_int),
        gtk_widget_grab_focus: unsafe extern "C" fn(P) -> c_int,
        gtk_widget_set_hexpand: unsafe extern "C" fn(P, c_int),
        gtk_widget_set_vexpand: unsafe extern "C" fn(P, c_int),
        gtk_widget_set_halign: unsafe extern "C" fn(P, c_int),
        gtk_widget_set_valign: unsafe extern "C" fn(P, c_int),
        gtk_widget_get_width: unsafe extern "C" fn(P) -> c_int,
        gtk_widget_get_height: unsafe extern "C" fn(P) -> c_int,
        gtk_widget_add_controller: unsafe extern "C" fn(P, P),
        gtk_widget_get_display: unsafe extern "C" fn(P) -> P,
        gtk_widget_set_size_request: unsafe extern "C" fn(P, c_int, c_int),
        gtk_picture_new: unsafe extern "C" fn() -> P,
        gtk_picture_set_paintable: unsafe extern "C" fn(P, P),
        gtk_picture_set_content_fit: unsafe extern "C" fn(P, c_int),
        gtk_picture_set_can_shrink: unsafe extern "C" fn(P, c_int),
        gtk_css_provider_new: unsafe extern "C" fn() -> P,
        gtk_css_provider_load_from_string: unsafe extern "C" fn(P, CStrP),
        gtk_style_context_add_provider_for_display: unsafe extern "C" fn(P, P, c_uint),
        gtk_gesture_click_new: unsafe extern "C" fn() -> P,
        gtk_gesture_single_set_button: unsafe extern "C" fn(P, c_uint),
        gtk_event_controller_motion_new: unsafe extern "C" fn() -> P,
        gtk_event_controller_scroll_new: unsafe extern "C" fn(c_uint) -> P,
        gtk_event_controller_scroll_get_unit: unsafe extern "C" fn(P) -> c_int,
        gtk_event_controller_key_new: unsafe extern "C" fn() -> P,
        gtk_event_controller_key_set_im_context: unsafe extern "C" fn(P, P),
        gtk_event_controller_focus_new: unsafe extern "C" fn() -> P,
        gtk_im_multicontext_new: unsafe extern "C" fn() -> P,
        gtk_im_context_set_client_widget: unsafe extern "C" fn(P, P),
        gtk_im_context_focus_in: unsafe extern "C" fn(P),
        gtk_im_context_focus_out: unsafe extern "C" fn(P),
        gtk_im_context_set_cursor_location: unsafe extern "C" fn(P, *const GdkRectangle),
        gtk_im_context_get_preedit_string: unsafe extern "C" fn(P, *mut *mut c_char, *mut P, *mut c_int),
        gtk_im_context_reset: unsafe extern "C" fn(P),
        gtk_im_context_set_use_preedit: unsafe extern "C" fn(P, c_int),
        gtk_drop_target_new: unsafe extern "C" fn(GType, c_uint) -> P,
        gtk_file_dialog_new: unsafe extern "C" fn() -> P,
        gtk_file_dialog_set_title: unsafe extern "C" fn(P, CStrP),
        gtk_file_dialog_set_filters: unsafe extern "C" fn(P, P),
        gtk_file_dialog_open: unsafe extern "C" fn(P, P, P, Option<unsafe extern "C" fn(P, P, P)>, P),
        gtk_file_dialog_open_finish: unsafe extern "C" fn(P, P, *mut P) -> P,
        gtk_file_filter_new: unsafe extern "C" fn() -> P,
        gtk_file_filter_get_type: unsafe extern "C" fn() -> GType,
        gtk_file_filter_set_name: unsafe extern "C" fn(P, CStrP),
        gtk_file_filter_add_suffix: unsafe extern "C" fn(P, CStrP),
        gtk_file_filter_add_pattern: unsafe extern "C" fn(P, CStrP),
        gtk_alert_dialog_new: unsafe extern "C" fn(CStrP, ...) -> P,
        gtk_alert_dialog_set_detail: unsafe extern "C" fn(P, CStrP),
        gtk_alert_dialog_set_buttons: unsafe extern "C" fn(P, *const CStrP),
        gtk_alert_dialog_set_cancel_button: unsafe extern "C" fn(P, c_int),
        gtk_alert_dialog_set_default_button: unsafe extern "C" fn(P, c_int),
        gtk_alert_dialog_choose: unsafe extern "C" fn(P, P, P, Option<unsafe extern "C" fn(P, P, P)>, P),
        gtk_alert_dialog_choose_finish: unsafe extern "C" fn(P, P, *mut P) -> c_int,
        gdk_display_get_clipboard: unsafe extern "C" fn(P) -> P,
        gdk_clipboard_read_text_async: unsafe extern "C" fn(P, P, Option<unsafe extern "C" fn(P, P, P)>, P),
        gdk_clipboard_read_text_finish: unsafe extern "C" fn(P, P, *mut P) -> *mut c_char,
        gdk_memory_texture_new: unsafe extern "C" fn(c_int, c_int, c_int, P, usize) -> P,
        gdk_file_list_get_type: unsafe extern "C" fn() -> GType,
        gdk_file_list_get_files: unsafe extern "C" fn(P) -> *mut GSList,
        gdk_keyval_to_unicode: unsafe extern "C" fn(c_uint) -> u32,

        // libglib-2.0
        g_unix_fd_add: unsafe extern "C" fn(RawFd, c_uint, unsafe extern "C" fn(RawFd, c_uint, P) -> c_int, P) -> c_uint,
        g_timeout_add: unsafe extern "C" fn(c_uint, unsafe extern "C" fn(P) -> c_int, P) -> c_uint,
        g_free: unsafe extern "C" fn(P),
        g_source_remove: unsafe extern "C" fn(c_uint) -> c_int,
        g_bytes_new_take: unsafe extern "C" fn(P, usize) -> P,
        g_bytes_unref: unsafe extern "C" fn(P),
        g_slist_free: unsafe extern "C" fn(*mut GSList),
        g_variant_new_string: unsafe extern "C" fn(CStrP) -> P,
        g_variant_get_string: unsafe extern "C" fn(P, *mut usize) -> CStrP,
        g_error_free: unsafe extern "C" fn(P),

        // libgobject-2.0
        g_signal_connect_data: unsafe extern "C" fn(P, CStrP, P, P, P, c_int) -> usize,
        g_object_unref: unsafe extern "C" fn(P),
        g_value_get_boxed: unsafe extern "C" fn(P) -> P,

        // libgio-2.0
        g_application_run: unsafe extern "C" fn(P, c_int, *const CStrP) -> c_int,
        g_application_quit: unsafe extern "C" fn(P),
        g_simple_action_new: unsafe extern "C" fn(CStrP, P) -> P,
        g_simple_action_new_stateful: unsafe extern "C" fn(CStrP, P, P) -> P,
        g_simple_action_set_state: unsafe extern "C" fn(P, P),
        g_action_map_add_action: unsafe extern "C" fn(P, P),
        g_menu_new: unsafe extern "C" fn() -> P,
        g_menu_append_item: unsafe extern "C" fn(P, P),
        g_menu_append_section: unsafe extern "C" fn(P, CStrP, P),
        g_menu_item_new: unsafe extern "C" fn(CStrP, CStrP) -> P,
        g_menu_item_set_action_and_target_value: unsafe extern "C" fn(P, CStrP, P),
        g_menu_item_set_attribute_value: unsafe extern "C" fn(P, CStrP, P),
        g_list_store_new: unsafe extern "C" fn(GType) -> P,
        g_list_store_append: unsafe extern "C" fn(P, P),
        g_file_get_path: unsafe extern "C" fn(P) -> *mut c_char,
    }

    impl Libs {
        unsafe fn load() -> Result<Self, String> {
            let adw = load_lib!(c"libadwaita-1.so.0");
            let gtk = load_lib!(c"libgtk-4.so.1");
            let glib = load_lib!(c"libglib-2.0.so.0");
            let gobj = load_lib!(c"libgobject-2.0.so.0");
            let gio = load_lib!(c"libgio-2.0.so.0");
            Ok(Self {
                adw_application_new: sym!(adw, c"adw_application_new"),
                adw_application_window_new: sym!(adw, c"adw_application_window_new"),
                adw_application_window_set_content: sym!(adw, c"adw_application_window_set_content"),
                adw_toolbar_view_new: sym!(adw, c"adw_toolbar_view_new"),
                adw_toolbar_view_add_top_bar: sym!(adw, c"adw_toolbar_view_add_top_bar"),
                adw_toolbar_view_set_content: sym!(adw, c"adw_toolbar_view_set_content"),
                adw_toolbar_view_set_reveal_top_bars: sym!(adw, c"adw_toolbar_view_set_reveal_top_bars"),
                adw_toolbar_view_set_top_bar_style: sym!(adw, c"adw_toolbar_view_set_top_bar_style"),
                adw_toolbar_view_set_extend_content_to_top_edge: sym!(adw, c"adw_toolbar_view_set_extend_content_to_top_edge"),
                adw_header_bar_new: sym!(adw, c"adw_header_bar_new"),
                adw_header_bar_pack_start: sym!(adw, c"adw_header_bar_pack_start"),
                adw_header_bar_pack_end: sym!(adw, c"adw_header_bar_pack_end"),
                adw_header_bar_set_title_widget: sym!(adw, c"adw_header_bar_set_title_widget"),
                adw_window_title_new: sym!(adw, c"adw_window_title_new"),
                adw_window_title_set_title: sym!(adw, c"adw_window_title_set_title"),
                adw_window_title_set_subtitle: sym!(adw, c"adw_window_title_set_subtitle"),
                adw_toast_overlay_new: sym!(adw, c"adw_toast_overlay_new"),
                adw_toast_overlay_set_child: sym!(adw, c"adw_toast_overlay_set_child"),
                adw_toast_overlay_add_toast: sym!(adw, c"adw_toast_overlay_add_toast"),
                adw_toast_new: sym!(adw, c"adw_toast_new"),
                adw_toast_set_timeout: sym!(adw, c"adw_toast_set_timeout"),

                gtk_window_set_default_size: sym!(gtk, c"gtk_window_set_default_size"),
                gtk_window_set_title: sym!(gtk, c"gtk_window_set_title"),
                gtk_window_present: sym!(gtk, c"gtk_window_present"),
                gtk_window_fullscreen: sym!(gtk, c"gtk_window_fullscreen"),
                gtk_window_unfullscreen: sym!(gtk, c"gtk_window_unfullscreen"),
                gtk_button_new_from_icon_name: sym!(gtk, c"gtk_button_new_from_icon_name"),
                gtk_button_set_icon_name: sym!(gtk, c"gtk_button_set_icon_name"),
                gtk_toggle_button_new: sym!(gtk, c"gtk_toggle_button_new"),
                gtk_toggle_button_set_active: sym!(gtk, c"gtk_toggle_button_set_active"),
                gtk_menu_button_new: sym!(gtk, c"gtk_menu_button_new"),
                gtk_menu_button_set_icon_name: sym!(gtk, c"gtk_menu_button_set_icon_name"),
                gtk_menu_button_set_menu_model: sym!(gtk, c"gtk_menu_button_set_menu_model"),
                gtk_widget_set_tooltip_text: sym!(gtk, c"gtk_widget_set_tooltip_text"),
                gtk_widget_add_css_class: sym!(gtk, c"gtk_widget_add_css_class"),
                gtk_widget_set_focusable: sym!(gtk, c"gtk_widget_set_focusable"),
                gtk_widget_grab_focus: sym!(gtk, c"gtk_widget_grab_focus"),
                gtk_widget_set_hexpand: sym!(gtk, c"gtk_widget_set_hexpand"),
                gtk_widget_set_vexpand: sym!(gtk, c"gtk_widget_set_vexpand"),
                gtk_widget_set_halign: sym!(gtk, c"gtk_widget_set_halign"),
                gtk_widget_set_valign: sym!(gtk, c"gtk_widget_set_valign"),
                gtk_widget_get_width: sym!(gtk, c"gtk_widget_get_width"),
                gtk_widget_get_height: sym!(gtk, c"gtk_widget_get_height"),
                gtk_widget_add_controller: sym!(gtk, c"gtk_widget_add_controller"),
                gtk_widget_get_display: sym!(gtk, c"gtk_widget_get_display"),
                gtk_widget_set_size_request: sym!(gtk, c"gtk_widget_set_size_request"),
                gtk_picture_new: sym!(gtk, c"gtk_picture_new"),
                gtk_picture_set_paintable: sym!(gtk, c"gtk_picture_set_paintable"),
                gtk_picture_set_content_fit: sym!(gtk, c"gtk_picture_set_content_fit"),
                gtk_picture_set_can_shrink: sym!(gtk, c"gtk_picture_set_can_shrink"),
                gtk_css_provider_new: sym!(gtk, c"gtk_css_provider_new"),
                gtk_css_provider_load_from_string: sym!(gtk, c"gtk_css_provider_load_from_string"),
                gtk_style_context_add_provider_for_display: sym!(gtk, c"gtk_style_context_add_provider_for_display"),
                gtk_gesture_click_new: sym!(gtk, c"gtk_gesture_click_new"),
                gtk_gesture_single_set_button: sym!(gtk, c"gtk_gesture_single_set_button"),
                gtk_event_controller_motion_new: sym!(gtk, c"gtk_event_controller_motion_new"),
                gtk_event_controller_scroll_new: sym!(gtk, c"gtk_event_controller_scroll_new"),
                gtk_event_controller_scroll_get_unit: sym!(gtk, c"gtk_event_controller_scroll_get_unit"),
                gtk_event_controller_key_new: sym!(gtk, c"gtk_event_controller_key_new"),
                gtk_event_controller_key_set_im_context: sym!(gtk, c"gtk_event_controller_key_set_im_context"),
                gtk_event_controller_focus_new: sym!(gtk, c"gtk_event_controller_focus_new"),
                gtk_im_multicontext_new: sym!(gtk, c"gtk_im_multicontext_new"),
                gtk_im_context_set_client_widget: sym!(gtk, c"gtk_im_context_set_client_widget"),
                gtk_im_context_focus_in: sym!(gtk, c"gtk_im_context_focus_in"),
                gtk_im_context_focus_out: sym!(gtk, c"gtk_im_context_focus_out"),
                gtk_im_context_set_cursor_location: sym!(gtk, c"gtk_im_context_set_cursor_location"),
                gtk_im_context_get_preedit_string: sym!(gtk, c"gtk_im_context_get_preedit_string"),
                gtk_im_context_reset: sym!(gtk, c"gtk_im_context_reset"),
                gtk_im_context_set_use_preedit: sym!(gtk, c"gtk_im_context_set_use_preedit"),
                gtk_drop_target_new: sym!(gtk, c"gtk_drop_target_new"),
                gtk_file_dialog_new: sym!(gtk, c"gtk_file_dialog_new"),
                gtk_file_dialog_set_title: sym!(gtk, c"gtk_file_dialog_set_title"),
                gtk_file_dialog_set_filters: sym!(gtk, c"gtk_file_dialog_set_filters"),
                gtk_file_dialog_open: sym!(gtk, c"gtk_file_dialog_open"),
                gtk_file_dialog_open_finish: sym!(gtk, c"gtk_file_dialog_open_finish"),
                gtk_file_filter_new: sym!(gtk, c"gtk_file_filter_new"),
                gtk_file_filter_get_type: sym!(gtk, c"gtk_file_filter_get_type"),
                gtk_file_filter_set_name: sym!(gtk, c"gtk_file_filter_set_name"),
                gtk_file_filter_add_suffix: sym!(gtk, c"gtk_file_filter_add_suffix"),
                gtk_file_filter_add_pattern: sym!(gtk, c"gtk_file_filter_add_pattern"),
                gtk_alert_dialog_new: sym!(gtk, c"gtk_alert_dialog_new"),
                gtk_alert_dialog_set_detail: sym!(gtk, c"gtk_alert_dialog_set_detail"),
                gtk_alert_dialog_set_buttons: sym!(gtk, c"gtk_alert_dialog_set_buttons"),
                gtk_alert_dialog_set_cancel_button: sym!(gtk, c"gtk_alert_dialog_set_cancel_button"),
                gtk_alert_dialog_set_default_button: sym!(gtk, c"gtk_alert_dialog_set_default_button"),
                gtk_alert_dialog_choose: sym!(gtk, c"gtk_alert_dialog_choose"),
                gtk_alert_dialog_choose_finish: sym!(gtk, c"gtk_alert_dialog_choose_finish"),
                gdk_display_get_clipboard: sym!(gtk, c"gdk_display_get_clipboard"),
                gdk_clipboard_read_text_async: sym!(gtk, c"gdk_clipboard_read_text_async"),
                gdk_clipboard_read_text_finish: sym!(gtk, c"gdk_clipboard_read_text_finish"),
                gdk_memory_texture_new: sym!(gtk, c"gdk_memory_texture_new"),
                gdk_file_list_get_type: sym!(gtk, c"gdk_file_list_get_type"),
                gdk_file_list_get_files: sym!(gtk, c"gdk_file_list_get_files"),
                gdk_keyval_to_unicode: sym!(gtk, c"gdk_keyval_to_unicode"),

                g_unix_fd_add: sym!(glib, c"g_unix_fd_add"),
                g_timeout_add: sym!(glib, c"g_timeout_add"),
                g_free: sym!(glib, c"g_free"),
                g_source_remove: sym!(glib, c"g_source_remove"),
                g_bytes_new_take: sym!(glib, c"g_bytes_new_take"),
                g_bytes_unref: sym!(glib, c"g_bytes_unref"),
                g_slist_free: sym!(glib, c"g_slist_free"),
                g_variant_new_string: sym!(glib, c"g_variant_new_string"),
                g_variant_get_string: sym!(glib, c"g_variant_get_string"),
                g_error_free: sym!(glib, c"g_error_free"),

                g_signal_connect_data: sym!(gobj, c"g_signal_connect_data"),
                g_object_unref: sym!(gobj, c"g_object_unref"),
                g_value_get_boxed: sym!(gobj, c"g_value_get_boxed"),

                g_application_run: sym!(gio, c"g_application_run"),
                g_application_quit: sym!(gio, c"g_application_quit"),
                g_simple_action_new: sym!(gio, c"g_simple_action_new"),
                g_simple_action_new_stateful: sym!(gio, c"g_simple_action_new_stateful"),
                g_simple_action_set_state: sym!(gio, c"g_simple_action_set_state"),
                g_action_map_add_action: sym!(gio, c"g_action_map_add_action"),
                g_menu_new: sym!(gio, c"g_menu_new"),
                g_menu_append_item: sym!(gio, c"g_menu_append_item"),
                g_menu_append_section: sym!(gio, c"g_menu_append_section"),
                g_menu_item_new: sym!(gio, c"g_menu_item_new"),
                g_menu_item_set_action_and_target_value: sym!(gio, c"g_menu_item_set_action_and_target_value"),
                g_menu_item_set_attribute_value: sym!(gio, c"g_menu_item_set_attribute_value"),
                g_list_store_new: sym!(gio, c"g_list_store_new"),
                g_list_store_append: sym!(gio, c"g_list_store_append"),
                g_file_get_path: sym!(gio, c"g_file_get_path"),
            })
        }
    }

    // ---- Lazy PulseAudio playback thread ----
    struct AudioOut {
        tx: mpsc::SyncSender<Vec<u8>>,
    }

    impl AudioOut {
        fn start() -> Self {
            let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(16);
            std::thread::Builder::new()
                .name("td-audio".into())
                .spawn(move || unsafe {
                    type PaNew = unsafe extern "C" fn(CStrP, CStrP, c_int, CStrP, CStrP, *const PaSampleSpec, P, P, *mut c_int) -> P;
                    type PaWrite = unsafe extern "C" fn(P, *const c_void, usize, *mut c_int) -> c_int;
                    type PaFree = unsafe extern "C" fn(P);
                    let h = dlopen(c"libpulse-simple.so.0".as_ptr(), RTLD_NOW_GLOBAL);
                    if h.is_null() { return; }
                    let (p_new, p_write, p_free) = (
                        dlsym(h, c"pa_simple_new".as_ptr()),
                        dlsym(h, c"pa_simple_write".as_ptr()),
                        dlsym(h, c"pa_simple_free".as_ptr()),
                    );
                    if p_new.is_null() || p_write.is_null() || p_free.is_null() { return; }
                    let pa_new: PaNew = std::mem::transmute(p_new);
                    let pa_write: PaWrite = std::mem::transmute(p_write);
                    let pa_free: PaFree = std::mem::transmute(p_free);
                    let spec = PaSampleSpec { format: PA_SAMPLE_S16LE, rate: 48_000, channels: 2 };
                    let mut conn: P = std::ptr::null_mut();
                    let mut failed = false;
                    while let Ok(buf) = rx.recv() {
                        if buf.is_empty() || failed { continue; }
                        if conn.is_null() {
                            let mut err = 0;
                            conn = pa_new(
                                std::ptr::null(),
                                c"Tinydroid".as_ptr(),
                                PA_STREAM_PLAYBACK,
                                std::ptr::null(),
                                c"Android Audio".as_ptr(),
                                &spec,
                                std::ptr::null_mut(),
                                std::ptr::null_mut(),
                                &mut err,
                            );
                            if conn.is_null() {
                                failed = true;
                                continue;
                            }
                        }
                        let mut err = 0;
                        if pa_write(conn, buf.as_ptr() as *const c_void, buf.len(), &mut err) < 0 {
                            pa_free(conn);
                            conn = std::ptr::null_mut();
                        }
                    }
                    if !conn.is_null() {
                        pa_free(conn);
                    }
                })
                .ok();
            Self { tx }
        }
        fn push(&self, pcm_bytes: Vec<u8>) {
            let _ = self.tx.try_send(pcm_bytes);
        }
    }

    struct Ui {
        l: Libs,
        pipe: Pipe,
        shm: Shm,
        audio: AudioOut,
        data: String,
        dev: (i32, i32),
        net: bool,
        syncing_net: bool,
        full: bool,
        header_revealed: bool,
        typing: bool,
        half: bool,
        down: bool,
        held: Vec<(u32, i32)>,
        caret: [i32; 4],
        closing: bool,
        app: P,
        win: P,
        toolbar_view: P,
        toast_overlay: P,
        title_widget: P,
        net_btn: P,
        picture: P,
        key_ctrl: P,
        im: P,
        act_fps: P,
        act_game: P,
        fd_src: c_uint,
        quit_timer: c_uint,
        last_buf: Vec<u8>,
        last_size: (i32, i32),
    }

    static mut UI: *mut Ui = std::ptr::null_mut();
    unsafe fn ui() -> &'static mut Ui { &mut *UI }

    unsafe fn connect(l: &Libs, obj: P, sig: &CStr, cb: P, data: P) {
        (l.g_signal_connect_data)(obj, sig.as_ptr(), cb, data, std::ptr::null_mut(), 0);
    }

    fn cstr(s: &str) -> CString {
        CString::new(s.replace('\0', "")).unwrap_or_else(|_| CString::new("").unwrap())
    }

    fn fit_initial_size(w: i32, h: i32) -> (i32, i32) {
        let max_h = 840f32;
        let max_w = 1280f32;
        let k = (max_w / w.max(1) as f32).min(max_h / h.max(1) as f32).min(1.0);
        ((w as f32 * k).round() as i32, (h as f32 * k).round() as i32 + 48)
    }

    /// Compute the exact rectangle where `GtkPicture` (content-fit = CONTAIN) draws the device.
    fn image_rect(pw: i32, ph: i32, dw: i32, dh: i32) -> (f64, f64, f64, f64) {
        let (pw, ph, dw, dh) = (pw.max(1) as f64, ph.max(1) as f64, dw.max(1) as f64, dh.max(1) as f64);
        let k = (pw / dw).min(ph / dh);
        let (aw, ah) = (dw * k, dh * k);
        ((pw - aw) * 0.5, (ph - ah) * 0.5, aw, ah)
    }

    unsafe fn to_dev(x: f64, y: f64) -> Option<(f32, f32)> {
        let u = ui();
        let pw = (u.l.gtk_widget_get_width)(u.picture);
        let ph = (u.l.gtk_widget_get_height)(u.picture);
        let (ox, oy, aw, ah) = image_rect(pw, ph, u.dev.0, u.dev.1);
        let dx = (x - ox) * u.dev.0 as f64 / aw;
        let dy = (y - oy) * u.dev.1 as f64 / ah;
        if dx < 0.0 || dy < 0.0 || dx >= u.dev.0 as f64 || dy >= u.dev.1 as f64 {
            return None;
        }
        Some((dx as f32, dy as f32))
    }

    unsafe fn update_im_cursor() {
        let u = ui();
        if u.im.is_null() || u.picture.is_null() { return; }
        let pw = (u.l.gtk_widget_get_width)(u.picture);
        let ph = (u.l.gtk_widget_get_height)(u.picture);
        let (ox, oy, aw, ah) = image_rect(pw, ph, u.dev.0, u.dev.1);
        let [cl, ct, cr, cb] = u.caret;
        let sx = aw / u.dev.0.max(1) as f64;
        let sy = ah / u.dev.1.max(1) as f64;
        let rect = GdkRectangle {
            x: (ox + cl as f64 * sx).round() as c_int,
            y: (oy + ct as f64 * sy).round() as c_int,
            width: ((cr - cl).max(1) as f64 * sx).round().max(1.0) as c_int,
            height: ((cb - ct).max(1) as f64 * sy).round().max(1.0) as c_int,
        };
        (u.l.gtk_im_context_set_cursor_location)(u.im, &rect);
    }

    unsafe fn send_touch(a: i32, x: f32, y: f32) {
        let u = ui();
        let mut p = [0u8; 12];
        p[0..4].copy_from_slice(&a.to_le_bytes());
        p[4..8].copy_from_slice(&x.to_le_bytes());
        p[8..12].copy_from_slice(&y.to_le_bytes());
        u.pipe.queue(U_TOUCH, &p);
        u.pipe.flush();
    }

    unsafe fn send_wheel(x: f32, y: f32, dx: f32, dy: f32, notch: bool) {
        let u = ui();
        let mut p = [0u8; 17];
        p[0..4].copy_from_slice(&x.to_le_bytes());
        p[4..8].copy_from_slice(&y.to_le_bytes());
        p[8..12].copy_from_slice(&dx.to_le_bytes());
        p[12..16].copy_from_slice(&dy.to_le_bytes());
        p[16] = notch as u8;
        u.pipe.queue(U_WHEEL, &p);
        u.pipe.flush();
    }

    unsafe fn send_key(a: i32, code: i32, meta: i32) {
        let u = ui();
        let mut p = [0u8; 12];
        p[0..4].copy_from_slice(&a.to_le_bytes());
        p[4..8].copy_from_slice(&code.to_le_bytes());
        p[8..12].copy_from_slice(&meta.to_le_bytes());
        u.pipe.queue(U_KEY, &p);
        u.pipe.flush();
    }

    unsafe fn tap_key(code: i32) {
        send_key(0, code, 0);
        send_key(1, code, 0);
    }

    unsafe fn send_ask(kind: u8, payload: &[u8]) {
        let u = ui();
        let mut p = Vec::with_capacity(1 + payload.len());
        p.push(kind);
        p.extend_from_slice(payload);
        u.pipe.queue(U_ASK, &p);
        u.pipe.flush();
    }

    unsafe fn release_held() {
        let u = ui();
        for (_, c) in std::mem::take(&mut u.held) {
            send_key(1, c, 0);
        }
    }

    unsafe fn show_toast(msg: &str) {
        let u = ui();
        if u.toast_overlay.is_null() { return; }
        let c = cstr(msg);
        let toast = (u.l.adw_toast_new)(c.as_ptr());
        (u.l.adw_toast_set_timeout)(toast, 5);
        (u.l.adw_toast_overlay_add_toast)(u.toast_overlay, toast);
    }

    unsafe fn set_network_visual(on: bool) {
        let u = ui();
        u.net = on;
        if u.net_btn.is_null() { return; }
        u.syncing_net = true;
        (u.l.gtk_toggle_button_set_active)(u.net_btn, on as c_int);
        (u.l.gtk_button_set_icon_name)(
            u.net_btn,
            if on { c"network-wireless-symbolic".as_ptr() } else { c"network-wireless-offline-symbolic".as_ptr() },
        );
        let tip = cstr(if on { "Network on (click to block)" } else { "Network off (click to allow)" });
        (u.l.gtk_widget_set_tooltip_text)(u.net_btn, tip.as_ptr());
        u.syncing_net = false;
    }

    unsafe fn set_fullscreen(on: bool) {
        let u = ui();
        if u.full == on { return; }
        u.full = on;
        if on {
            u.header_revealed = false;
            (u.l.adw_toolbar_view_set_extend_content_to_top_edge)(u.toolbar_view, 1);
            (u.l.adw_toolbar_view_set_reveal_top_bars)(u.toolbar_view, 0);
            (u.l.gtk_window_fullscreen)(u.win);
        } else {
            u.header_revealed = true;
            (u.l.gtk_window_unfullscreen)(u.win);
            (u.l.adw_toolbar_view_set_extend_content_to_top_edge)(u.toolbar_view, 0);
            (u.l.adw_toolbar_view_set_reveal_top_bars)(u.toolbar_view, 1);
        }
    }

    unsafe fn toggle_fullscreen() {
        let on = !ui().full;
        set_fullscreen(on);
        send_ask(ASK_FULL, &[on as u8]);
    }

    unsafe fn set_typing(on: bool) {
        let u = ui();
        if u.typing == on { return; }
        u.typing = on;
        if on {
            release_held();
            (u.l.gtk_event_controller_key_set_im_context)(u.key_ctrl, u.im);
            (u.l.gtk_im_context_focus_in)(u.im);
        } else {
            if std::mem::take(&mut u.half) {
                u.pipe.queue(U_COMPOSE, &[]);
                u.pipe.flush();
            }
            (u.l.gtk_im_context_reset)(u.im);
            (u.l.gtk_im_context_focus_out)(u.im);
            (u.l.gtk_event_controller_key_set_im_context)(u.key_ctrl, std::ptr::null_mut());
        }
    }

    unsafe fn apply_frame(w: i32, h: i32, x: i32, y: i32, pw: i32, ph: i32) {
        let u = ui();
        if w <= 0 || h <= 0 { return; }
        let _ = u.shm.remap_current();
        let bytes_len = (w as usize) * (h as usize) * 4;
        if u.shm.ptr.is_null() || u.shm.cap < bytes_len {
            u.pipe.queue(U_FRAME_ACK, &[]);
            u.pipe.flush();
            return;
        }
        if u.last_size != (w, h) || u.last_buf.len() != bytes_len {
            u.last_buf.resize(bytes_len, 0);
            u.last_size = (w, h);
            let src = std::slice::from_raw_parts(u.shm.ptr, bytes_len);
            u.last_buf.copy_from_slice(src);
        } else {
            let x0 = x.clamp(0, w) as usize;
            let y0 = y.clamp(0, h) as usize;
            let x1 = (x + pw).clamp(0, w) as usize;
            let y1 = (y + ph).clamp(0, h) as usize;
            let stride = w as usize * 4;
            for r in y0..y1 {
                let off = r * stride + x0 * 4;
                let n = (x1 - x0) * 4;
                let src = std::slice::from_raw_parts(u.shm.ptr.add(off), n);
                u.last_buf[off..off + n].copy_from_slice(src);
            }
        }
        // Own a fresh copy for GBytes so GTK never reads while runtime writes next frame.
        let owned = libc::malloc(bytes_len) as *mut u8;
        if !owned.is_null() {
            std::ptr::copy_nonoverlapping(u.last_buf.as_ptr(), owned, bytes_len);
            let gbytes = (u.l.g_bytes_new_take)(owned as P, bytes_len);
            let tex = (u.l.gdk_memory_texture_new)(w, h, GDK_MEMORY_R8G8B8A8, gbytes, w as usize * 4);
            (u.l.gtk_picture_set_paintable)(u.picture, tex);
            (u.l.g_object_unref)(tex);
            (u.l.g_bytes_unref)(gbytes);
        }
        u.pipe.queue(U_FRAME_ACK, &[]);
        u.pipe.flush();
    }

    // ---- File installation (matches win/window.rs::helper) ----
    fn copy_recursive(a: &std::path::Path, b: &std::path::Path) -> std::io::Result<()> {
        if !a.is_dir() {
            return std::fs::copy(a, b).map(|_| ());
        }
        std::fs::create_dir_all(b)?;
        for e in std::fs::read_dir(a)? {
            let e = e?;
            copy_recursive(&e.path(), &b.join(e.file_name()))?;
        }
        Ok(())
    }

    fn copy_to_downloads(data: &str, f: &std::path::Path) -> std::io::Result<String> {
        let to = std::path::PathBuf::from(format!("{data}/storage/emulated/0/Download"));
        std::fs::create_dir_all(&to)?;
        let part = |x: Option<&std::ffi::OsStr>| x.map_or(String::new(), |x| x.to_string_lossy().into_owned());
        let (a, z) = if f.is_dir() {
            (part(f.file_name()), String::new())
        } else {
            (part(f.file_stem()), f.extension().map_or(String::new(), |x| format!(".{}", x.to_string_lossy())))
        };
        let mut n = format!("{a}{z}");
        let mut k = 1;
        while to.join(&n).exists() {
            n = format!("{a} ({k}){z}");
            k += 1;
        }
        copy_recursive(f, &to.join(&n))?;
        Ok(n)
    }

    unsafe fn install_files(files: &[String]) {
        let u = ui();
        let data = u.data.clone();
        let (mut app, mut kept) = (None, Vec::new());
        for f in files {
            let p = std::path::Path::new(f);
            let ext = p.extension().map_or(String::new(), |x| x.to_string_lossy().to_lowercase());
            let pack = crate::parts::archive(p);
            let ext = if pack || ext == "apk" { ext } else { String::new() };
            if ext.is_empty() || p.is_dir() {
                match copy_to_downloads(&data, p) {
                    Ok(n) => kept.push(n),
                    Err(e) => show_toast(&format!("{f}: {e}")),
                }
                continue;
            }
            let dir = format!("{data}/data/app");
            let _ = std::fs::create_dir_all(&dir);
            let stem: String = p.file_stem()
                .map_or("app".into(), |x| x.to_string_lossy().chars().map(|c| if c.is_alphanumeric() || " ._-()".contains(c) { c } else { '_' }).collect());
            let mut n = stem.trim().to_string();
            if n.is_empty() { n = "app".into(); }
            let base = n.clone();
            let place = |n: &str| format!("{dir}/{n}.{ext}");
            let same = std::fs::canonicalize(f).ok().is_some_and(|a| std::fs::canonicalize(place(&n)).ok() == Some(a));
            if !same {
                let mut k = 2;
                while std::path::Path::new(&place(&n)).exists() {
                    n = format!("{base}-{k}");
                    k += 1;
                }
            }
            let to = place(&n);
            if !same && !(pack && std::fs::hard_link(f, &to).is_ok()) {
                if let Err(e) = std::fs::copy(f, &to) {
                    show_toast(&format!("Cannot copy {f}: {e}"));
                    continue;
                }
            }
            app = Some(format!("/data/app/{n}.{ext}"));
        }
        if let Some(a) = app {
            send_ask(ASK_INSTALL, a.as_bytes());
        } else if kept.len() == 1 {
            show_toast(&format!("Copied to Downloads: {}", kept[0]));
        } else if kept.len() > 1 {
            show_toast(&format!("{} files copied to Downloads", kept.len()));
        }
    }

    unsafe fn open_file_dialog() {
        let u = ui();
        let dlg = (u.l.gtk_file_dialog_new)();
        (u.l.gtk_file_dialog_set_title)(dlg, c"Open APK".as_ptr());
        let f_apk = (u.l.gtk_file_filter_new)();
        (u.l.gtk_file_filter_set_name)(f_apk, c"Android apps (*.apk, *.xapk, *.apks, *.apkm, *.zip)".as_ptr());
        for s in [c"apk", c"xapk", c"apks", c"apkm", c"zip"] {
            (u.l.gtk_file_filter_add_suffix)(f_apk, s.as_ptr());
        }
        let f_all = (u.l.gtk_file_filter_new)();
        (u.l.gtk_file_filter_set_name)(f_all, c"All files".as_ptr());
        (u.l.gtk_file_filter_add_pattern)(f_all, c"*".as_ptr());
        let store = (u.l.g_list_store_new)((u.l.gtk_file_filter_get_type)());
        (u.l.g_list_store_append)(store, f_apk);
        (u.l.g_list_store_append)(store, f_all);
        (u.l.gtk_file_dialog_set_filters)(dlg, store);
        (u.l.g_object_unref)(f_apk);
        (u.l.g_object_unref)(f_all);
        (u.l.g_object_unref)(store);
        (u.l.gtk_file_dialog_open)(dlg, u.win, std::ptr::null_mut(), Some(on_file_picked), std::ptr::null_mut());
        (u.l.g_object_unref)(dlg);
    }

    unsafe extern "C" fn on_file_picked(dlg: P, res: P, _data: P) {
        let u = ui();
        let mut err: P = std::ptr::null_mut();
        let file = (u.l.gtk_file_dialog_open_finish)(dlg, res, &mut err);
        if !err.is_null() {
            (u.l.g_error_free)(err);
            return;
        }
        if file.is_null() { return; }
        let p = (u.l.g_file_get_path)(file);
        if !p.is_null() {
            let s = CStr::from_ptr(p).to_string_lossy().into_owned();
            (u.l.g_free)(p as P);
            install_files(&[s]);
        }
        (u.l.g_object_unref)(file);
    }

    unsafe fn ask_open_url(url: &str) {
        let u = ui();
        let dlg = (u.l.gtk_alert_dialog_new)(c"Open link in browser?".as_ptr());
        let detail = cstr(&url.chars().take(300).collect::<String>());
        (u.l.gtk_alert_dialog_set_detail)(dlg, detail.as_ptr());
        let btns: [CStrP; 3] = [c"Cancel".as_ptr(), c"Open".as_ptr(), std::ptr::null()];
        (u.l.gtk_alert_dialog_set_buttons)(dlg, btns.as_ptr());
        (u.l.gtk_alert_dialog_set_cancel_button)(dlg, 0);
        (u.l.gtk_alert_dialog_set_default_button)(dlg, 1);
        let boxed = Box::into_raw(Box::new(url.to_string())) as P;
        (u.l.gtk_alert_dialog_choose)(dlg, u.win, std::ptr::null_mut(), Some(on_url_choice), boxed);
        (u.l.g_object_unref)(dlg);
    }

    unsafe extern "C" fn on_url_choice(dlg: P, res: P, data: P) {
        let url = *Box::from_raw(data as *mut String);
        let u = ui();
        let mut err: P = std::ptr::null_mut();
        let choice = (u.l.gtk_alert_dialog_choose_finish)(dlg, res, &mut err);
        if !err.is_null() {
            (u.l.g_error_free)(err);
            return;
        }
        if choice == 1 {
            let _ = std::process::Command::new("xdg-open").arg(&url).spawn();
        }
    }

    // ---- Incoming runtime IPC handler ----
    unsafe extern "C" fn on_pipe_io(_fd: RawFd, cond: c_uint, _data: P) -> c_int {
        let u = ui();
        if cond & G_IO_IN != 0 {
            u.pipe.fill();
        }
        while let Some((tag, d)) = u.pipe.next() {
            match tag {
                M_FRAME if d.len() == 24 => {
                    let g = |i: usize| i32::from_le_bytes(d[i * 4..i * 4 + 4].try_into().unwrap());
                    apply_frame(g(0), g(1), g(2), g(3), g(4), g(5));
                }
                M_TITLE => {
                    let s = String::from_utf8_lossy(&d);
                    let (t, sub) = s.split_once('\0').unwrap_or((&s, ""));
                    let ct = cstr(t);
                    let cs = cstr(sub);
                    (u.l.adw_window_title_set_title)(u.title_widget, ct.as_ptr());
                    (u.l.adw_window_title_set_subtitle)(u.title_widget, cs.as_ptr());
                    (u.l.gtk_window_set_title)(u.win, ct.as_ptr());
                }
                M_FPS if d.len() == 4 => {
                    let n = u32::from_le_bytes(d[0..4].try_into().unwrap());
                    let s = cstr(&n.to_string());
                    let v = (u.l.g_variant_new_string)(s.as_ptr());
                    (u.l.g_simple_action_set_state)(u.act_fps, v);
                }
                M_GAME_HOW if d.len() == 1 => {
                    let s = match d[0] { 1 => c"on", 2 => c"off", _ => c"auto" };
                    let v = (u.l.g_variant_new_string)(s.as_ptr());
                    (u.l.g_simple_action_set_state)(u.act_game, v);
                }
                M_NET if d.len() == 1 => set_network_visual(d[0] != 0),
                M_FULL if d.len() == 1 => set_fullscreen(d[0] != 0),
                M_TYPING if d.len() == 1 => set_typing(d[0] != 0),
                M_KEYBOARD if d.len() == 1 => {
                    if d[0] != 0 {
                        let _ = (u.l.gtk_widget_grab_focus)(u.picture);
                        (u.l.gtk_im_context_focus_in)(u.im);
                    }
                }
                M_CARET if d.len() == 16 => {
                    for i in 0..4 {
                        u.caret[i] = i32::from_le_bytes(d[i * 4..i * 4 + 4].try_into().unwrap());
                    }
                    update_im_cursor();
                }
                M_TURN if d.len() == 8 => {
                    let w = i32::from_le_bytes(d[0..4].try_into().unwrap());
                    let h = i32::from_le_bytes(d[4..8].try_into().unwrap());
                    if w > 0 && h > 0 && u.dev != (w, h) {
                        u.dev = (w, h);
                        if !u.full {
                            let (dw, dh) = fit_initial_size(w, h);
                            (u.l.gtk_window_set_default_size)(u.win, dw, dh);
                        }
                        update_im_cursor();
                    }
                }
                M_TOAST => show_toast(&String::from_utf8_lossy(&d)),
                M_AUDIO => u.audio.push(d),
                M_OPEN_URL => ask_open_url(&String::from_utf8_lossy(&d)),
                M_REVEAL => {
                    let p = String::from_utf8_lossy(&d).into_owned();
                    let dir = std::path::Path::new(&p);
                    let target = if dir.is_dir() { p } else { dir.parent().map_or(p.clone(), |x| x.to_string_lossy().into_owned()) };
                    let _ = std::process::Command::new("xdg-open").arg(target).spawn();
                }
                M_PICK => open_file_dialog(),
                M_GAME_ON => {}
                M_QUIT => {
                    u.closing = true;
                    u.fd_src = 0;
                    (u.l.g_application_quit)(u.app);
                    return G_SOURCE_REMOVE;
                }
                _ => {}
            }
        }
        if u.pipe.closed || cond & (G_IO_ERR | G_IO_HUP) != 0 {
            u.closing = true;
            u.fd_src = 0;
            (u.l.g_application_quit)(u.app);
            return G_SOURCE_REMOVE;
        }
        u.pipe.flush();
        G_SOURCE_CONTINUE
    }

    // ---- GTK signal callbacks ----
    unsafe extern "C" fn on_back(_b: P, _d: P) { tap_key(4); }
    unsafe extern "C" fn on_home(_b: P, _d: P) { tap_key(3); }
    unsafe extern "C" fn on_open_apk(_b: P, _d: P) { open_file_dialog(); }
    unsafe extern "C" fn on_rotate(_b: P, _d: P) { send_ask(ASK_TURN, &[]); }
    unsafe extern "C" fn on_net_toggled(_b: P, _d: P) {
        let u = ui();
        if u.syncing_net { return; }
        send_ask(ASK_NET, &[]);
    }

    unsafe extern "C" fn on_action_fps(act: P, val: P, _d: P) {
        let u = ui();
        if val.is_null() { return; }
        let p = (u.l.g_variant_get_string)(val, std::ptr::null_mut());
        let s = CStr::from_ptr(p).to_string_lossy();
        let fps: u32 = s.parse().unwrap_or(0);
        let nv = (u.l.g_variant_new_string)(p);
        (u.l.g_simple_action_set_state)(act, nv);
        send_ask(ASK_FPS, &fps.to_le_bytes());
    }

    unsafe extern "C" fn on_action_game(act: P, val: P, _d: P) {
        let u = ui();
        if val.is_null() { return; }
        let p = (u.l.g_variant_get_string)(val, std::ptr::null_mut());
        let s = CStr::from_ptr(p).to_string_lossy();
        let g = match s.as_ref() { "on" => 1u8, "off" => 2u8, _ => 0u8 };
        let nv = (u.l.g_variant_new_string)(p);
        (u.l.g_simple_action_set_state)(act, nv);
        send_ask(ASK_GAME, &[g]);
    }

    unsafe extern "C" fn on_action_rotate(_a: P, _v: P, _d: P) { send_ask(ASK_TURN, &[]); }
    unsafe extern "C" fn on_action_meter(_a: P, _v: P, _d: P) { send_ask(ASK_METER, &[]); }
    unsafe extern "C" fn on_action_fullscreen(_a: P, _v: P, _d: P) { toggle_fullscreen(); }

    unsafe extern "C" fn on_click_left_press(_g: P, _n: c_int, x: c_double, y: c_double, _d: P) {
        let u = ui();
        let _ = (u.l.gtk_widget_grab_focus)(u.picture);
        if u.half {
            (u.l.gtk_im_context_reset)(u.im);
            u.half = false;
            u.pipe.queue(U_COMPOSE, &[]);
        }
        if let Some((dx, dy)) = to_dev(x, y) {
            u.down = true;
            send_touch(0, dx, dy);
        }
    }

    unsafe extern "C" fn on_click_left_release(_g: P, _n: c_int, x: c_double, y: c_double, _d: P) {
        let u = ui();
        if !std::mem::take(&mut u.down) { return; }
        let (dx, dy) = to_dev(x, y).unwrap_or_else(|| {
            let pw = (u.l.gtk_widget_get_width)(u.picture);
            let ph = (u.l.gtk_widget_get_height)(u.picture);
            let (ox, oy, aw, ah) = image_rect(pw, ph, u.dev.0, u.dev.1);
            (
                ((x - ox) * u.dev.0 as f64 / aw).clamp(0.0, (u.dev.0 - 1) as f64) as f32,
                ((y - oy) * u.dev.1 as f64 / ah).clamp(0.0, (u.dev.1 - 1) as f64) as f32,
            )
        });
        send_touch(1, dx, dy);
    }

    unsafe extern "C" fn on_click_left_cancel(_g: P, _seq: P, _d: P) {
        let u = ui();
        if std::mem::take(&mut u.down) {
            send_touch(3, 0.0, 0.0);
        }
    }

    unsafe extern "C" fn on_click_right(_g: P, _n: c_int, _x: c_double, _y: c_double, _d: P) {
        tap_key(4);
    }

    unsafe extern "C" fn on_picture_motion(_c: P, x: c_double, y: c_double, _d: P) {
        let u = ui();
        if !u.down { return; }
        let pw = (u.l.gtk_widget_get_width)(u.picture);
        let ph = (u.l.gtk_widget_get_height)(u.picture);
        let (ox, oy, aw, ah) = image_rect(pw, ph, u.dev.0, u.dev.1);
        let dx = ((x - ox) * u.dev.0 as f64 / aw).clamp(0.0, (u.dev.0 - 1) as f64) as f32;
        let dy = ((y - oy) * u.dev.1 as f64 / ah).clamp(0.0, (u.dev.1 - 1) as f64) as f32;
        send_touch(2, dx, dy);
    }

    unsafe extern "C" fn on_win_motion(_c: P, _x: c_double, y: c_double, _d: P) {
        let u = ui();
        if !u.full { return; }
        let show = if u.header_revealed { y <= 64.0 } else { y <= 6.0 };
        if show != u.header_revealed {
            u.header_revealed = show;
            (u.l.adw_toolbar_view_set_reveal_top_bars)(u.toolbar_view, show as c_int);
        }
    }

    unsafe extern "C" fn on_scroll(ctrl: P, dx: c_double, dy: c_double, _d: P) -> c_int {
        let u = ui();
        if u.down { return 0; }
        let unit = (u.l.gtk_event_controller_scroll_get_unit)(ctrl);
        let notch = unit == GDK_SCROLL_UNIT_WHEEL;
        let step = u.dev.0.min(u.dev.1) as f32 * 0.2;
        let (sx, sy) = if notch {
            ((-dx as f32) * step, (-dy as f32) * step)
        } else {
            ((-dx as f32) * 1.4, (-dy as f32) * 1.4)
        };
        send_wheel(u.dev.0 as f32 * 0.5, u.dev.1 as f32 * 0.5, sx, sy, notch);
        1
    }

    unsafe extern "C" fn on_paste_done(cb: P, res: P, _d: P) {
        let u = ui();
        let mut err: P = std::ptr::null_mut();
        let txt = (u.l.gdk_clipboard_read_text_finish)(cb, res, &mut err);
        if !err.is_null() {
            (u.l.g_error_free)(err);
            return;
        }
        if txt.is_null() { return; }
        let s = CStr::from_ptr(txt).to_string_lossy().into_owned();
        (u.l.g_free)(txt as P);
        if !s.is_empty() {
            u.pipe.queue(U_TEXT, s.as_bytes());
            u.pipe.flush();
        }
    }

    fn meta_from_state(state: c_uint) -> i32 {
        (if state & GDK_SHIFT_MASK != 0 { 0x41 } else { 0 })
            | (if state & GDK_CONTROL_MASK != 0 { 0x3000 } else { 0 })
            | (if state & GDK_LOCK_MASK != 0 { 0x10_0000 } else { 0 })
    }

    fn android_key(keyval: c_uint, typing: bool) -> i32 {
        let nav = match keyval {
            0xff08 => 67, // BackSpace
            0xff09 => 61, // Tab
            0xff0d | 0xff8d => 66, // Return / KP_Enter
            0xff1b => 4,  // Escape -> Back
            0xff55 => 92, // Page_Up
            0xff56 => 93, // Page_Down
            0xff57 => 123, // End
            0xff50 => 122, // Home
            0xff51 => 21, // Left
            0xff52 => 19, // Up
            0xff53 => 22, // Right
            0xff54 => 20, // Down
            0xffff => 112, // Delete
            0xff67 => 82, // Menu
            _ => 0,
        };
        if nav != 0 || typing { return nav; }
        match keyval {
            0x20 => 62,
            0x30..=0x39 => (keyval - 0x30 + 7) as i32,
            0x41..=0x5a => (keyval - 0x41 + 29) as i32,
            0x61..=0x7a => (keyval - 0x61 + 29) as i32,
            0xffb0..=0xffb9 => (keyval - 0xffb0 + 144) as i32,
            0xffe1 => 59, // Shift_L
            0xffe2 => 60, // Shift_R
            0xffe3 => 113, // Control_L
            0xffe4 => 114, // Control_R
            0xffbe..=0xffc6 => (keyval - 0xffbe + 131) as i32, // F1..F9
            0xffc9 => 142, // F12
            0x2c => 55,    // ','
            0x2e => 56,    // '.'
            0x2d => 69,    // '-'
            0x3d => 70,    // '='
            0x3b => 74,    // ';'
            0x27 => 75,    // '\''
            0x5b => 71,    // '['
            0x5d => 72,    // ']'
            0x5c => 73,    // '\\'
            0x2f => 76,    // '/'
            0x60 => 68,    // '`'
            0xffaa => 155, // KP_Multiply
            0xffab => 157, // KP_Add
            0xffad => 156, // KP_Subtract
            0xffae => 158, // KP_Decimal
            0xffaf => 154, // KP_Divide
            _ => 0,
        }
    }

    unsafe extern "C" fn on_key_pressed(_c: P, keyval: c_uint, keycode: c_uint, state: c_uint, _d: P) -> c_int {
        let u = ui();
        let ctrl = state & GDK_CONTROL_MASK != 0;
        let alt = state & GDK_ALT_MASK != 0;
        let shift = state & GDK_SHIFT_MASK != 0;
        let lower = if (b'A' as u32..=b'Z' as u32).contains(&keyval) { keyval + 32 } else { keyval };

        // Global shortcuts
        if ctrl && !alt && lower == b'v' as u32 {
            let dpy = (u.l.gtk_widget_get_display)(u.win);
            let cb = (u.l.gdk_display_get_clipboard)(dpy);
            (u.l.gdk_clipboard_read_text_async)(cb, std::ptr::null_mut(), Some(on_paste_done), std::ptr::null_mut());
            return 1;
        }
        if ctrl && !alt && lower == b'r' as u32 {
            send_ask(ASK_TURN, &[]);
            return 1;
        }
        if keyval == 0xffc8 || (alt && (keyval == 0xff0d || keyval == 0xff8d)) {
            toggle_fullscreen();
            return 1;
        }
        if keyval == 0xffc7 {
            send_ask(ASK_METER, &[]);
            return 1;
        }
        // Game keymap editor: Ctrl+Shift+F9
        if ctrl && shift && keyval == 0xffc6 {
            send_key(0, 139, 0x3001);
            u.held.push((keycode, 139));
            return 1;
        }

        let code = android_key(keyval, u.typing);
        if code != 0 && !alt {
            let meta = meta_from_state(state);
            if !u.held.iter().any(|h| h.0 == keycode) {
                u.held.push((keycode, code));
            }
            send_key(0, code, meta);
            return 1;
        }

        // Plain printable fallback when IME did not emit commit
        if !ctrl && !alt {
            let ch = (u.l.gdk_keyval_to_unicode)(keyval);
            if let Some(c) = char::from_u32(ch).filter(|c| !c.is_control()) {
                let s = c.to_string();
                u.pipe.queue(U_TEXT, s.as_bytes());
                u.pipe.flush();
                return 1;
            }
        }
        0
    }

    unsafe extern "C" fn on_key_released(_c: P, _keyval: c_uint, keycode: c_uint, state: c_uint, _d: P) {
        let u = ui();
        let meta = meta_from_state(state);
        if let Some(pos) = u.held.iter().position(|h| h.0 == keycode) {
            let (_, code) = u.held.remove(pos);
            send_key(1, code, meta);
        }
    }

    unsafe extern "C" fn on_focus_enter(_c: P, _d: P) {
        let u = ui();
        if u.typing {
            (u.l.gtk_im_context_focus_in)(u.im);
        }
    }

    unsafe extern "C" fn on_focus_leave(_c: P, _d: P) {
        let u = ui();
        release_held();
        (u.l.gtk_im_context_focus_out)(u.im);
    }

    unsafe extern "C" fn on_im_commit(_im: P, text: CStrP, _d: P) {
        if text.is_null() { return; }
        let u = ui();
        u.half = false;
        let s = CStr::from_ptr(text).to_string_lossy();
        if !s.is_empty() {
            u.pipe.queue(U_TEXT, s.as_bytes());
            u.pipe.flush();
        }
    }

    unsafe extern "C" fn on_im_preedit_changed(im: P, _d: P) {
        let u = ui();
        let mut s_ptr: *mut c_char = std::ptr::null_mut();
        (u.l.gtk_im_context_get_preedit_string)(im, &mut s_ptr, std::ptr::null_mut(), std::ptr::null_mut());
        if !s_ptr.is_null() {
            let s = CStr::from_ptr(s_ptr).to_string_lossy().into_owned();
            (u.l.g_free)(s_ptr as P);
            u.half = !s.is_empty();
            u.pipe.queue(U_COMPOSE, s.as_bytes());
            u.pipe.flush();
        }
    }

    unsafe extern "C" fn on_im_preedit_end(_im: P, _d: P) {
        let u = ui();
        if std::mem::take(&mut u.half) {
            u.pipe.queue(U_COMPOSE, &[]);
            u.pipe.flush();
        }
    }

    unsafe extern "C" fn on_drop(_t: P, val: P, _x: c_double, _y: c_double, _d: P) -> c_int {
        let u = ui();
        let file_list = (u.l.g_value_get_boxed)(val);
        if file_list.is_null() { return 0; }
        let head = (u.l.gdk_file_list_get_files)(file_list);
        let mut cur = head;
        let mut files = Vec::new();
        while !cur.is_null() {
            let f = (*cur).data;
            if !f.is_null() {
                let p = (u.l.g_file_get_path)(f);
                if !p.is_null() {
                    files.push(CStr::from_ptr(p).to_string_lossy().into_owned());
                    (u.l.g_free)(p as P);
                }
            }
            cur = (*cur).next;
        }
        if !head.is_null() {
            (u.l.g_slist_free)(head);
        }
        if !files.is_empty() {
            install_files(&files);
            return 1;
        }
        0
    }

    unsafe extern "C" fn on_quit_timeout(_d: P) -> c_int {
        let u = ui();
        u.quit_timer = 0;
        (u.l.g_application_quit)(u.app);
        G_SOURCE_REMOVE
    }

    unsafe extern "C" fn on_close_request(_win: P, _d: P) -> c_int {
        let u = ui();
        if u.closing || u.pipe.closed {
            return 0;
        }
        u.closing = true;
        send_ask(ASK_CLOSE, &[]);
        // Safety exit if runtime doesn't answer QUIT in time.
        if u.quit_timer == 0 {
            u.quit_timer = (u.l.g_timeout_add)(3000, on_quit_timeout, std::ptr::null_mut());
        }
        1
    }

    unsafe fn build_menu(win: P, u: &mut Ui) -> P {
        let l = &u.l;
        // Stateful actions on AdwApplicationWindow
        let v_fps = (l.g_variant_new_string)(c"0".as_ptr());
        let a_fps = (l.g_simple_action_new_stateful)(c"fps".as_ptr(), c"s".as_ptr() as P, v_fps);
        connect(l, a_fps, c"change-state", on_action_fps as P, std::ptr::null_mut());
        (l.g_action_map_add_action)(win, a_fps);

        let v_game = (l.g_variant_new_string)(c"auto".as_ptr());
        let a_game = (l.g_simple_action_new_stateful)(c"game".as_ptr(), c"s".as_ptr() as P, v_game);
        connect(l, a_game, c"change-state", on_action_game as P, std::ptr::null_mut());
        (l.g_action_map_add_action)(win, a_game);

        for (name, cb) in [
            (c"rotate", on_action_rotate as P),
            (c"meter", on_action_meter as P),
            (c"fullscreen", on_action_fullscreen as P),
        ] {
            let act = (l.g_simple_action_new)(name.as_ptr(), std::ptr::null_mut());
            connect(l, act, c"activate", cb, std::ptr::null_mut());
            (l.g_action_map_add_action)(win, act);
            (l.g_object_unref)(act);
        }

        let menu = (l.g_menu_new)();

        let sec_fps = (l.g_menu_new)();
        for (lbl, tgt) in [
            ("Dynamic FPS", "0"),
            ("30 FPS", "30"),
            ("60 FPS", "60"),
            ("90 FPS", "90"),
            ("120 FPS", "120"),
        ] {
            let cl = cstr(lbl);
            let ct = cstr(tgt);
            let item = (l.g_menu_item_new)(cl.as_ptr(), std::ptr::null());
            let v = (l.g_variant_new_string)(ct.as_ptr());
            (l.g_menu_item_set_action_and_target_value)(item, c"win.fps".as_ptr(), v);
            (l.g_menu_append_item)(sec_fps, item);
            (l.g_object_unref)(item);
        }
        (l.g_menu_append_section)(menu, c"Frame Rate".as_ptr(), sec_fps);
        (l.g_object_unref)(sec_fps);

        let sec_game = (l.g_menu_new)();
        for (lbl, tgt) in [
            ("Automatic", "auto"),
            ("On", "on"),
            ("Off", "off"),
        ] {
            let cl = cstr(lbl);
            let ct = cstr(tgt);
            let item = (l.g_menu_item_new)(cl.as_ptr(), std::ptr::null());
            let v = (l.g_variant_new_string)(ct.as_ptr());
            (l.g_menu_item_set_action_and_target_value)(item, c"win.game".as_ptr(), v);
            (l.g_menu_append_item)(sec_game, item);
            (l.g_object_unref)(item);
        }
        (l.g_menu_append_section)(menu, c"Game Mode".as_ptr(), sec_game);
        (l.g_object_unref)(sec_game);

        let sec_act = (l.g_menu_new)();
        for (lbl, act, accel) in [
            ("Rotate Screen", "win.rotate", "<Ctrl>r"),
            ("Show FPS", "win.meter", "F10"),
            ("Toggle Full Screen", "win.fullscreen", "F11"),
        ] {
            let cl = cstr(lbl);
            let ca = cstr(act);
            let ck = cstr(accel);
            let item = (l.g_menu_item_new)(cl.as_ptr(), ca.as_ptr());
            let v = (l.g_variant_new_string)(ck.as_ptr());
            (l.g_menu_item_set_attribute_value)(item, c"accel".as_ptr(), v);
            (l.g_menu_append_item)(sec_act, item);
            (l.g_object_unref)(item);
        }
        (l.g_menu_append_section)(menu, std::ptr::null(), sec_act);
        (l.g_object_unref)(sec_act);

        u.act_fps = a_fps;
        u.act_game = a_game;
        menu
    }

    unsafe extern "C" fn on_activate(app: P, _d: P) {
        let u = ui();
        let l = &u.l;
        let win = (l.adw_application_window_new)(app);
        u.win = win;
        let (dw, dh) = fit_initial_size(u.dev.0, u.dev.1);
        (l.gtk_window_set_default_size)(win, dw, dh);
        (l.gtk_window_set_title)(win, c"Tinydroid".as_ptr());

        // Styling: clean dark screen backdrop so letterbox areas blend seamlessly.
        let css = (l.gtk_css_provider_new)();
        (l.gtk_css_provider_load_from_string)(
            css,
            c".tinydroid-screen { background-color: #0e0e0e; }".as_ptr(),
        );
        let dpy = (l.gtk_widget_get_display)(win);
        (l.gtk_style_context_add_provider_for_display)(dpy, css, 600);
        (l.g_object_unref)(css);

        let toast_overlay = (l.adw_toast_overlay_new)();
        let toolbar_view = (l.adw_toolbar_view_new)();
        (l.adw_toolbar_view_set_top_bar_style)(toolbar_view, ADW_TOOLBAR_STYLE_RAISED_BORDER);
        u.toast_overlay = toast_overlay;
        u.toolbar_view = toolbar_view;

        // Top AdwHeaderBar (GNOME HIG)
        let header = (l.adw_header_bar_new)();
        let title_w = (l.adw_window_title_new)(c"Tinydroid".as_ptr(), c"".as_ptr());
        (l.adw_header_bar_set_title_widget)(header, title_w);
        u.title_widget = title_w;

        let mk_btn = |icon: &CStr, tip: &CStr, cb: P| -> P {
            let b = (l.gtk_button_new_from_icon_name)(icon.as_ptr());
            (l.gtk_widget_set_tooltip_text)(b, tip.as_ptr());
            (l.gtk_widget_set_focusable)(b, 0);
            connect(l, b, c"clicked", cb, std::ptr::null_mut());
            b
        };
        let b_back = mk_btn(c"go-previous-symbolic", c"Back (Esc)", on_back as P);
        let b_home = mk_btn(c"go-home-symbolic", c"Home", on_home as P);
        let b_open = mk_btn(c"document-open-symbolic", c"Open APK", on_open_apk as P);
        let b_net = (l.gtk_toggle_button_new)();
        (l.gtk_widget_set_focusable)(b_net, 0);
        connect(l, b_net, c"toggled", on_net_toggled as P, std::ptr::null_mut());
        u.net_btn = b_net;
        set_network_visual(u.net);
        let b_rot = mk_btn(c"object-rotate-right-symbolic", c"Rotate (Ctrl+R)", on_rotate as P);

        for b in [b_back, b_home, b_open, b_net, b_rot] {
            (l.adw_header_bar_pack_start)(header, b);
        }

        let menu = build_menu(win, u);
        let l = &u.l;
        let menu_btn = (l.gtk_menu_button_new)();
        (l.gtk_menu_button_set_icon_name)(menu_btn, c"open-menu-symbolic".as_ptr());
        (l.gtk_menu_button_set_menu_model)(menu_btn, menu);
        (l.gtk_widget_set_tooltip_text)(menu_btn, c"Menu".as_ptr());
        (l.gtk_widget_set_focusable)(menu_btn, 0);
        (l.g_object_unref)(menu);
        (l.adw_header_bar_pack_end)(header, menu_btn);

        (l.adw_toolbar_view_add_top_bar)(toolbar_view, header);

        // Main screen view
        let pic = (l.gtk_picture_new)();
        (l.gtk_picture_set_can_shrink)(pic, 1);
        (l.gtk_picture_set_content_fit)(pic, GTK_CONTENT_FIT_CONTAIN);
        (l.gtk_widget_set_hexpand)(pic, 1);
        (l.gtk_widget_set_vexpand)(pic, 1);
        (l.gtk_widget_set_halign)(pic, GTK_ALIGN_FILL);
        (l.gtk_widget_set_valign)(pic, GTK_ALIGN_FILL);
        (l.gtk_widget_set_size_request)(pic, 240, 240);
        (l.gtk_widget_set_focusable)(pic, 1);
        (l.gtk_widget_add_css_class)(pic, c"tinydroid-screen".as_ptr());
        u.picture = pic;

        // Touch (left click/release/cancel + motion)
        let g_left = (l.gtk_gesture_click_new)();
        (l.gtk_gesture_single_set_button)(g_left, 1);
        connect(l, g_left, c"pressed", on_click_left_press as P, std::ptr::null_mut());
        connect(l, g_left, c"released", on_click_left_release as P, std::ptr::null_mut());
        connect(l, g_left, c"cancel", on_click_left_cancel as P, std::ptr::null_mut());
        (l.gtk_widget_add_controller)(pic, g_left);

        // Back (right click)
        let g_right = (l.gtk_gesture_click_new)();
        (l.gtk_gesture_single_set_button)(g_right, 3);
        connect(l, g_right, c"pressed", on_click_right as P, std::ptr::null_mut());
        (l.gtk_widget_add_controller)(pic, g_right);

        // Motion for drag gestures
        let m_pic = (l.gtk_event_controller_motion_new)();
        connect(l, m_pic, c"motion", on_picture_motion as P, std::ptr::null_mut());
        (l.gtk_widget_add_controller)(pic, m_pic);

        // Fullscreen reveal when hovering top edge
        let m_win = (l.gtk_event_controller_motion_new)();
        connect(l, m_win, c"motion", on_win_motion as P, std::ptr::null_mut());
        (l.gtk_widget_add_controller)(win, m_win);

        // Scroll wheel / touchpad
        let sc = (l.gtk_event_controller_scroll_new)(GTK_SCROLL_BOTH_AXES);
        connect(l, sc, c"scroll", on_scroll as P, std::ptr::null_mut());
        (l.gtk_widget_add_controller)(pic, sc);

        // IME (GtkIMMulticontext) + keyboard controller
        let im = (l.gtk_im_multicontext_new)();
        (l.gtk_im_context_set_client_widget)(im, pic);
        (l.gtk_im_context_set_use_preedit)(im, 1);
        connect(l, im, c"commit", on_im_commit as P, std::ptr::null_mut());
        connect(l, im, c"preedit-changed", on_im_preedit_changed as P, std::ptr::null_mut());
        connect(l, im, c"preedit-end", on_im_preedit_end as P, std::ptr::null_mut());
        u.im = im;

        let kc = (l.gtk_event_controller_key_new)();
        connect(l, kc, c"key-pressed", on_key_pressed as P, std::ptr::null_mut());
        connect(l, kc, c"key-released", on_key_released as P, std::ptr::null_mut());
        (l.gtk_widget_add_controller)(pic, kc);
        u.key_ctrl = kc;

        // Focus controller
        let fc = (l.gtk_event_controller_focus_new)();
        connect(l, fc, c"enter", on_focus_enter as P, std::ptr::null_mut());
        connect(l, fc, c"leave", on_focus_leave as P, std::ptr::null_mut());
        (l.gtk_widget_add_controller)(pic, fc);

        // Drag & drop APK/files
        let dt = (l.gtk_drop_target_new)((l.gdk_file_list_get_type)(), GDK_ACTION_COPY);
        connect(l, dt, c"drop", on_drop as P, std::ptr::null_mut());
        (l.gtk_widget_add_controller)(pic, dt);

        (l.adw_toolbar_view_set_content)(toolbar_view, pic);
        (l.adw_toast_overlay_set_child)(toast_overlay, toolbar_view);
        (l.adw_application_window_set_content)(win, toast_overlay);

        connect(l, win, c"close-request", on_close_request as P, std::ptr::null_mut());

        // Watch parent IPC socket inside the GLib main loop
        u.fd_src = (l.g_unix_fd_add)(
            u.pipe.fd(),
            G_IO_IN | G_IO_ERR | G_IO_HUP,
            on_pipe_io,
            std::ptr::null_mut(),
        );

        (l.gtk_window_present)(win);
        let _ = (l.gtk_widget_grab_focus)(pic);
    }

    pub fn run(sock_fd: RawFd, shm_fd: RawFd, w: i32, h: i32, net: bool, data: String) -> Result<(), String> {
        unsafe {
            let l = Libs::load()?;
            let stream = UnixStream::from_raw_fd(sock_fd);
            let shm = Shm::adopt(shm_fd)?;
            let audio = AudioOut::start();
            let app = (l.adw_application_new)(c"id.tinydroid.Tinydroid".as_ptr(), G_APPLICATION_NON_UNIQUE);
            if app.is_null() {
                return Err("adw_application_new failed".into());
            }
            let boxed = Box::new(Ui {
                l,
                pipe: Pipe::new(stream),
                shm,
                audio,
                data,
                dev: (w, h),
                net,
                syncing_net: false,
                full: false,
                header_revealed: true,
                typing: false,
                half: false,
                down: false,
                held: Vec::new(),
                caret: [0; 4],
                closing: false,
                app,
                win: std::ptr::null_mut(),
                toolbar_view: std::ptr::null_mut(),
                toast_overlay: std::ptr::null_mut(),
                title_widget: std::ptr::null_mut(),
                net_btn: std::ptr::null_mut(),
                picture: std::ptr::null_mut(),
                key_ctrl: std::ptr::null_mut(),
                im: std::ptr::null_mut(),
                act_fps: std::ptr::null_mut(),
                act_game: std::ptr::null_mut(),
                fd_src: 0,
                quit_timer: 0,
                last_buf: Vec::new(),
                last_size: (0, 0),
            });
            UI = Box::into_raw(boxed);
            let u = ui();
            connect(&u.l, app, c"activate", on_activate as P, std::ptr::null_mut());
            let argv = [c"tinydroid".as_ptr()];
            let _code = (u.l.g_application_run)(app, 1, argv.as_ptr());
            if u.fd_src != 0 {
                (u.l.g_source_remove)(u.fd_src);
            }
            if u.quit_timer != 0 {
                (u.l.g_source_remove)(u.quit_timer);
            }
            (u.l.g_object_unref)(app);
            drop(Box::from_raw(UI));
            UI = std::ptr::null_mut();
        }
        Ok(())
    }
}
