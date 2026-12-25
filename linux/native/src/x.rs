//! X11: windows by pid, the front window, keys and clicks (XTEST), pixels (MIT-SHM) and change events (DAMAGE).
use crate::ocr::Image;
use crate::{bad, fail, now_ns, procs, sleep_ns, Point, Rect, Res};
use std::collections::HashMap;
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::damage::{self, ConnectionExt as _};
use x11rb::protocol::shm::{self, ConnectionExt as _};
use x11rb::protocol::xproto::*;
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

pub type Win = (u32, Rect);

/// Same as the original: the hold between a key's down and up.
const HOLD_NS: u64 = 10_000_000;
const MINIMUM_SIDE: f64 = 100.0;

pub struct X {
    pub c: RustConnection,
    pub root: Window,
    depth: u8,
    atoms: HashMap<&'static str, Atom>,
    keymap: HashMap<u32, (u8, bool)>,
    spare: u8,
}

fn xerr<E: std::fmt::Display>(e: E) -> crate::Failure {
    crate::Failure { code: "runtime_error", message: format!("X11: {e}"), exit: 4 }
}

#[derive(Clone)]
pub struct Combo {
    mods: Vec<u32>,
    key: u32,
}

const CTRL: u32 = 0xffe3;
const SHIFT: u32 = 0xffe1;
const ALT: u32 = 0xffe9;
const ENTER: u32 = 0xff0d;

/// The original's combo syntax. `cmd` is Control here: that is the key Electron's CmdOrCtrl means on Linux. `delete` is
/// the Mac's delete key, which is Backspace.
pub fn parse_combo(text: &str) -> Res<Combo> {
    let lower = text.trim().to_lowercase();
    if lower.is_empty() {
        return bad("empty key combination");
    }
    let mut parts: Vec<&str> = lower.split('+').collect();
    let last = parts.pop().unwrap_or("");
    let mut mods = vec![];
    for p in parts {
        let m = match p {
            "cmd" | "command" | "meta" | "ctrl" | "control" => CTRL,
            "shift" => SHIFT,
            "alt" | "option" | "opt" => ALT,
            other => return bad(format!("unknown modifier: {other}")),
        };
        if !mods.contains(&m) {
            mods.push(m);
        }
    }
    let key = match last {
        "" => return bad("key combination has no key"),
        "enter" => ENTER,
        "tab" => 0xff09,
        "escape" => 0xff1b,
        "delete" => 0xff08,
        "space" => 0x20,
        "left" => 0xff51,
        "up" => 0xff52,
        "right" => 0xff53,
        "down" => 0xff54,
        k if k.len() == 1 && k.as_bytes()[0].is_ascii_alphanumeric() => k.as_bytes()[0] as u32,
        other => return bad(format!("unknown key: {other}")),
    };
    Ok(Combo { mods, key })
}

pub fn enter() -> Combo {
    Combo { mods: vec![], key: ENTER }
}

pub fn parse_clear(value: Option<&str>) -> Res<Vec<Combo>> {
    let combos: Vec<Combo> = value.unwrap_or("cmd+a,delete").split(',').filter(|s| !s.is_empty()).map(parse_combo).collect::<Res<_>>()?;
    if combos.is_empty() { bad("--clear needs at least one combo") } else { Ok(combos) }
}

impl X {
    pub fn open() -> Res<X> {
        let (c, screen) = x11rb::connect(None).map_err(xerr)?;
        let (root, depth) = { let s = &c.setup().roots[screen]; (s.root, s.root_depth) };
        let mut atoms = HashMap::new();
        for n in ["_NET_CLIENT_LIST_STACKING", "_NET_WM_PID", "_NET_ACTIVE_WINDOW", "_NET_MOVERESIZE_WINDOW", "_NET_WM_STATE", "_NET_WM_STATE_MAXIMIZED_VERT", "_NET_WM_STATE_MAXIMIZED_HORZ"] {
            atoms.insert(n, c.intern_atom(false, n.as_bytes()).map_err(xerr)?.reply().map_err(xerr)?.atom);
        }
        let mut x = X { c, root, depth, atoms, keymap: HashMap::new(), spare: 0 };
        x.load_keymap()?;
        Ok(x)
    }

    fn load_keymap(&mut self) -> Res<()> {
        let (min, max) = (self.c.setup().min_keycode, self.c.setup().max_keycode);
        let m = self.c.get_keyboard_mapping(min, max - min + 1).map_err(xerr)?.reply().map_err(xerr)?;
        let per = m.keysyms_per_keycode as usize;
        for (i, syms) in m.keysyms.chunks_exact(per).enumerate() {
            let code = min + i as u8;
            if syms.iter().all(|s| *s == 0) {
                self.spare = code;
            }
            for (level, sym) in syms.iter().take(2).enumerate().filter(|(_, s)| **s != 0) {
                let old = self.keymap.get(sym);
                if old.is_none() || (old.unwrap().1 && level == 0) {
                    self.keymap.insert(*sym, (code, level == 1));
                }
            }
        }
        Ok(())
    }

    fn sync(&self) {
        let _ = self.c.sync();
    }

    fn cards(&self, w: Window, name: &str) -> Vec<u32> {
        self.c.get_property(false, w, self.atoms[name], AtomEnum::ANY, 0, 4096).ok()
            .and_then(|r| r.reply().ok()).and_then(|r| r.value32().map(|v| v.collect())).unwrap_or_default()
    }

    fn rect(&self, w: Window) -> Option<Rect> {
        let g = self.c.get_geometry(w).ok()?.reply().ok()?;
        let o = self.c.translate_coordinates(w, self.root, 0, 0).ok()?.reply().ok()?;
        Some(Rect { x: o.dst_x as f64, y: o.dst_y as f64, w: g.width as f64, h: g.height as f64 })
    }

    /// The pid's front window that is at least 100 px on each side, else its first one.
    pub fn window(&self, pid: i32) -> Option<Win> {
        let mut all: Vec<Win> = vec![];
        for w in self.cards(self.root, "_NET_CLIENT_LIST_STACKING").into_iter().rev() {
            if self.cards(w, "_NET_WM_PID").first() != Some(&(pid as u32)) {
                continue;
            }
            let viewable = self.c.get_window_attributes(w).ok().and_then(|r| r.reply().ok()).is_some_and(|a| a.map_state == MapState::VIEWABLE);
            if let (true, Some(r)) = (viewable, self.rect(w)) {
                all.push((w, r));
            }
        }
        all.iter().find(|w| w.1.w >= MINIMUM_SIDE && w.1.h >= MINIMUM_SIDE).or(all.first()).copied()
    }

    pub fn wait_window(&self, pid: i32, deadline: u64) -> Option<Win> {
        loop {
            if let Some(w) = self.window(pid) {
                return Some(w);
            }
            if now_ns() >= deadline {
                return None;
            }
            sleep_ns(20_000_000);
        }
    }

    pub fn is_front(&self, pid: i32) -> bool {
        self.cards(self.root, "_NET_ACTIVE_WINDOW").first().filter(|w| **w != 0)
            .is_some_and(|w| self.cards(*w, "_NET_WM_PID").first() == Some(&(pid as u32)))
    }

    pub fn require_front(&self, pid: i32) -> Res<()> {
        if self.is_front(pid) { Ok(()) } else { fail("not_frontmost", format!("pid {pid} is not the frontmost application; nothing was posted")) }
    }

    /// At most 5 s, so a trigger that can never post cannot use up the measurement window.
    pub fn wait_front(&self, pid: i32, deadline: u64) -> bool {
        let limit = deadline.min(now_ns() + 5_000_000_000);
        while now_ns() < limit {
            if self.is_front(pid) {
                return true;
            }
            sleep_ns(20_000_000);
        }
        self.is_front(pid)
    }

    fn message(&self, w: Window, name: &str, data: [u32; 5]) {
        let e = ClientMessageEvent::new(32, w, self.atoms[name], data);
        let _ = self.c.send_event(false, self.root, EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY, e);
        self.sync();
    }

    pub fn activate(&self, w: Window) {
        self.message(w, "_NET_ACTIVE_WINDOW", [2, 0, 0, 0, 0]);
    }

    pub fn place(&self, w: Window, r: Rect) {
        // A maximized window ignores a size request.
        self.message(w, "_NET_WM_STATE", [0, self.atoms["_NET_WM_STATE_MAXIMIZED_VERT"], self.atoms["_NET_WM_STATE_MAXIMIZED_HORZ"], 2, 0]);
        // Static gravity (10), x y w h given, from a pager.
        self.message(w, "_NET_MOVERESIZE_WINDOW", [10 | 0xf << 8 | 2 << 12, r.x as u32, r.y as u32, r.w as u32, r.h as u32]);
    }

    fn fake(&self, kind: u8, detail: u8) {
        let _ = self.c.xtest_fake_input(kind, detail, 0, self.root, 0, 0, 0);
        self.sync();
    }

    fn code(&self, sym: u32) -> (u8, bool) {
        if let Some(k) = self.keymap.get(&sym) {
            return *k;
        }
        // A character no key has: put it on an unused key first.
        let _ = self.c.change_keyboard_mapping(1, self.spare, 1, &[sym]);
        self.sync();
        sleep_ns(20_000_000);
        (self.spare, false)
    }

    pub fn press(&self, combo: &Combo) {
        let (code, shifted) = self.code(combo.key);
        let mut mods: Vec<u8> = combo.mods.iter().map(|m| self.code(*m).0).collect();
        if shifted && !combo.mods.contains(&SHIFT) {
            mods.push(self.code(SHIFT).0);
        }
        mods.iter().for_each(|m| self.fake(KEY_PRESS_EVENT, *m));
        self.fake(KEY_PRESS_EVENT, code);
        sleep_ns(HOLD_NS);
        self.fake(KEY_RELEASE_EVENT, code);
        mods.iter().rev().for_each(|m| self.fake(KEY_RELEASE_EVENT, *m));
    }

    pub fn type_char(&self, c: char) {
        let sym = match c as u32 {
            0x0a => ENTER,
            u @ (0x20..=0x7e | 0xa0..=0xff) => u,
            u => 0x0100_0000 | u,
        };
        self.press(&Combo { mods: vec![], key: sym });
    }

    pub fn warp(&self, p: Point) {
        let _ = self.c.warp_pointer(x11rb::NONE, self.root, 0, 0, 0, 0, p.x as i16, p.y as i16);
        self.sync();
    }

    pub fn pointer(&self) -> Option<Point> {
        let p = self.c.query_pointer(self.root).ok()?.reply().ok()?;
        Some(Point { x: p.root_x as f64, y: p.root_y as f64 })
    }

    pub fn button(&self, button: u8) {
        self.fake(BUTTON_PRESS_EVENT, button);
        sleep_ns(HOLD_NS);
        self.fake(BUTTON_RELEASE_EVENT, button);
    }

    /// A wheel step: button 4 is toward the top. No hold, so the caller's rate stays right.
    pub fn wheel(&self, lines: i64) {
        let b = if lines > 0 { 4 } else { 5 };
        for _ in 0..lines.unsigned_abs() {
            let _ = self.c.xtest_fake_input(BUTTON_PRESS_EVENT, b, 0, self.root, 0, 0, 0);
            let _ = self.c.xtest_fake_input(BUTTON_RELEASE_EVENT, b, 0, self.root, 0, 0, 0);
        }
        self.sync();
    }

    pub fn click(&self, p: Point) {
        self.warp(p);
        self.button(1);
    }

    /// An opaque black window over `r` that takes no focus and no clicks from the window manager.
    pub fn cover(&self, r: Rect) -> Res<Window> {
        let w = self.c.generate_id().map_err(xerr)?;
        let aux = CreateWindowAux::new().background_pixel(0).override_redirect(1);
        self.c.create_window(x11rb::COPY_DEPTH_FROM_PARENT, w, self.root, r.x as i16, r.y as i16, r.w as u16, r.h as u16, 0, WindowClass::INPUT_OUTPUT, 0, &aux).map_err(xerr)?;
        self.c.map_window(w).map_err(xerr)?;
        self.sync();
        Ok(w)
    }

    pub fn uncover(&self, w: Window) {
        let _ = self.c.destroy_window(w);
        self.sync();
    }

    fn screen(&self) -> Rect {
        self.rect(self.root).unwrap_or(Rect { x: 0.0, y: 0.0, w: 1.0, h: 1.0 })
    }
}

/// Reads one rectangle of the screen through shared memory.
pub struct Grabber {
    seg: shm::Seg,
    mem: *mut u8,
    area: Rect,
}

impl Grabber {
    pub fn new(x: &X, area: Rect) -> Res<Grabber> {
        if x.depth < 24 {
            return fail("capture_failed", format!("the display has {} bit colour, 24 is needed", x.depth));
        }
        let area = area.clip(x.screen());
        if area.w < 1.0 || area.h < 1.0 {
            return fail("capture_failed", "the area to capture is off screen".into());
        }
        let size = (area.w * area.h) as usize * 4;
        unsafe {
            let id = libc::shmget(libc::IPC_PRIVATE, size, libc::IPC_CREAT | 0o600);
            if id < 0 {
                return fail("capture_failed", "shmget failed".into());
            }
            let mem = libc::shmat(id, std::ptr::null(), 0) as *mut u8;
            let seg = x.c.generate_id().map_err(xerr)?;
            let attached = x.c.shm_attach(seg, id as u32, false).map_err(xerr)?.check();
            // Marked now, freed by the kernel once both sides let go.
            libc::shmctl(id, libc::IPC_RMID, std::ptr::null_mut());
            attached.map_err(xerr)?;
            Ok(Grabber { seg, mem, area })
        }
    }

    pub fn grab(&self, x: &X) -> Res<Image> {
        let a = self.area;
        x.c.shm_get_image(x.root, a.x as i16, a.y as i16, a.w as u16, a.h as u16, !0, ImageFormat::Z_PIXMAP.into(), self.seg, 0).map_err(xerr)?.reply().map_err(xerr)?;
        let (w, h) = (a.w as usize, a.h as usize);
        let bgrx = unsafe { std::slice::from_raw_parts(self.mem, w * h * 4) }.to_vec();
        Ok(Image { w, h, bgrx })
    }

    pub fn free(self, x: &X) {
        let _ = x.c.shm_detach(self.seg);
        x.sync();
        unsafe { libc::shmdt(self.mem as *const libc::c_void) };
    }
}

pub fn screenshot(x: &X, area: Rect) -> Res<Image> {
    let g = Grabber::new(x, area)?;
    let image = g.grab(x);
    g.free(x);
    image
}

/// Change events for the whole screen, so every window of the app inside the measured area counts.
pub struct Changes {
    id: damage::Damage,
}

impl Changes {
    pub fn new(x: &X) -> Res<Changes> {
        x.c.extension_information(damage::X11_EXTENSION_NAME).map_err(xerr)?;
        x.c.damage_query_version(1, 1).map_err(xerr)?.reply().map_err(xerr)?;
        let id = x.c.generate_id().map_err(xerr)?;
        x.c.damage_create(id, x.root, damage::ReportLevel::RAW_RECTANGLES).map_err(xerr)?.check().map_err(xerr)?;
        Ok(Changes { id })
    }

    /// The rectangles drawn since the last call, waiting up to `timeout_ms` for the first. One app frame can arrive as
    /// several draws, so reading goes on until 0.5 ms pass without one, at most 3 ms.
    pub fn wait(&self, x: &X, timeout_ms: i32) -> Res<Vec<Rect>> {
        let mut out = vec![];
        let mut first = 0;
        loop {
            while let Some(e) = x.c.poll_for_event().map_err(xerr)? {
                if let Event::DamageNotify(d) = e {
                    out.push(Rect { x: d.area.x as f64, y: d.area.y as f64, w: d.area.width as f64, h: d.area.height as f64 });
                }
            }
            if !out.is_empty() && first == 0 {
                first = now_ns();
            }
            if first != 0 && now_ns() - first > 3_000_000 {
                break;
            }
            let ns = if out.is_empty() { timeout_ms as i64 * 1_000_000 } else { 500_000 };
            let mut fd = libc::pollfd { fd: std::os::fd::AsRawFd::as_raw_fd(x.c.stream()), events: libc::POLLIN, revents: 0 };
            let ts = libc::timespec { tv_sec: ns / 1_000_000_000, tv_nsec: ns % 1_000_000_000 };
            if unsafe { libc::ppoll(&mut fd, 1, &ts, std::ptr::null()) } <= 0 {
                break;
            }
        }
        x.c.damage_subtract(self.id, x11rb::NONE, x11rb::NONE).map_err(xerr)?;
        x.c.flush().map_err(xerr)?;
        Ok(out)
    }
}

// ---------- Applications: /Applications/<Name>.app, laid out like a Mac bundle by linux/setup ----------

pub struct App {
    pub path: String,
    pub id: String,
    pub name: String,
    pub exe: String,
}

fn plist_string(text: &str, key: &str) -> Option<String> {
    let rest = text.split_once(&format!("<key>{key}</key>"))?.1;
    Some(rest.split_once("<string>")?.1.split_once("</string>")?.0.replace("&amp;", "&"))
}

pub fn app_at(path: &str) -> Option<App> {
    let path = path.trim_end_matches('/');
    let text = std::fs::read_to_string(format!("{path}/Contents/Info.plist")).ok()?;
    let exe = plist_string(&text, "CFBundleExecutable")?;
    Some(App {
        path: path.into(),
        id: plist_string(&text, "CFBundleIdentifier")?,
        name: procs::basename(path).trim_end_matches(".app").into(),
        exe: format!("{path}/Contents/MacOS/{exe}"),
    })
}

pub fn apps() -> Vec<App> {
    let root = std::env::var("ADEMARK_APPLICATIONS").unwrap_or("/Applications".into());
    std::fs::read_dir(root).map(|d| d.flatten().filter_map(|e| app_at(e.path().to_str()?)).collect()).unwrap_or_default()
}

/// The app's own process: its executable, not started by another process of the same app. The newest one wins.
pub fn running(app: &App) -> Option<i32> {
    let all = procs::all();
    let mine: Vec<_> = all.iter().filter(|p| p.path == app.exe).collect();
    mine.iter().filter(|p| !mine.iter().any(|q| q.pid == p.ppid)).filter(|p| p.responsible.is_none_or(|r| r == p.pid))
        .max_by_key(|p| p.start).map(|p| p.pid)
}
