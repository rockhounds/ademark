//! ademark-native for Linux: the same commands, arguments, JSON and exit codes as the macOS helper in bench/native
//! (its README is the contract). linux/README.md lists what is different.
mod capture;
mod commands;
mod ocr;
mod procs;
mod rules;
mod x;

use serde_json::{json, Value};
use std::collections::HashMap;

#[derive(Debug)]
pub struct Failure {
    pub code: &'static str,
    pub message: String,
    pub exit: i32,
}
pub type Res<T> = Result<T, Failure>;

pub fn fail<T>(code: &'static str, message: String) -> Res<T> {
    Err(Failure { code, message, exit: 4 })
}
pub fn bad<T>(message: impl Into<String>) -> Res<T> {
    Err(Failure { code: "bad_arguments", message: message.into(), exit: 2 })
}

/// CLOCK_MONOTONIC stops while the machine sleeps, like the Mac's CLOCK_UPTIME_RAW. Bun reads the same clock.
pub fn now_ns() -> u64 {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut t) };
    t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
}
pub fn sleep_ns(ns: u64) {
    std::thread::sleep(std::time::Duration::from_nanos(ns));
}
pub fn sleep_until(t: u64) {
    sleep_ns(t.saturating_sub(now_ns()));
}
/// `interval` spread evenly over +-20 %, so probes never lock to the display's rhythm.
pub fn jittered(interval: u64) -> u64 {
    let mut r = [0u8; 8];
    unsafe { libc::getrandom(r.as_mut_ptr() as *mut libc::c_void, 8, 0) };
    let spread = interval / 5;
    interval - spread + u64::from_ne_bytes(r) % (2 * spread + 1)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}
impl Rect {
    pub fn clip(self, o: Rect) -> Rect {
        let (x, y) = (self.x.max(o.x), self.y.max(o.y));
        Rect { x, y, w: ((self.x + self.w).min(o.x + o.w) - x).max(0.0), h: ((self.y + self.h).min(o.y + o.h) - y).max(0.0) }
    }
    pub fn contains(self, o: Rect) -> bool {
        o.x >= self.x && o.y >= self.y && o.x + o.w <= self.x + self.w && o.y + o.h <= self.y + self.h
    }
    pub fn shift(self, x: f64, y: f64) -> Rect {
        Rect { x: self.x + x, y: self.y + y, ..self }
    }
    pub fn json(self) -> Value {
        json!({"x": self.x, "y": self.y, "w": self.w, "h": self.h})
    }
}

pub struct Args(HashMap<String, String>);

impl Args {
    fn new(tokens: &[String]) -> Args {
        let mut values = HashMap::new();
        let mut i = 0;
        while i < tokens.len() {
            let t = &tokens[i];
            if t.starts_with("--") {
                if let Some((k, v)) = t.split_once('=') {
                    values.insert(k.to_string(), v.to_string());
                } else if tokens.get(i + 1).is_some_and(|n| !n.starts_with("--")) {
                    values.insert(t.clone(), tokens[i + 1].clone());
                    i += 1;
                } else {
                    values.insert(t.clone(), String::new());
                }
            }
            i += 1;
        }
        Args(values)
    }
    pub fn has(&self, k: &str) -> bool {
        self.0.contains_key(k)
    }
    pub fn opt(&self, k: &str) -> Option<&str> {
        self.0.get(k).map(|s| s.as_str()).filter(|s| !s.is_empty())
    }
    pub fn str(&self, k: &str) -> Res<&str> {
        self.opt(k).ok_or(Failure { code: "bad_arguments", message: format!("missing {k}"), exit: 2 })
    }
    pub fn num(&self, k: &str) -> Res<f64> {
        match self.str(k)?.parse::<f64>() {
            Ok(v) if v.is_finite() => Ok(v),
            _ => bad(format!("{k} must be a number")),
        }
    }
    pub fn int(&self, k: &str) -> Res<i64> {
        self.str(k)?.parse().or_else(|_| bad(format!("{k} must be an integer")))
    }
    pub fn pid(&self, zero_ok: bool) -> Res<i32> {
        let v = self.int("--pid")?;
        if v > i32::MAX as i64 || v < i64::from(!zero_ok) { bad("--pid must be a positive pid") } else { Ok(v as i32) }
    }
    fn numbers(&self, k: &str, n: usize) -> Res<Option<Vec<f64>>> {
        let Some(text) = self.opt(k) else { return Ok(None) };
        let v: Vec<f64> = text.split(',').filter_map(|p| p.trim().parse().ok()).filter(|v: &f64| v.is_finite()).collect();
        if v.len() != n || text.split(',').count() != n { bad(format!("{k} must be {n} numbers")) } else { Ok(Some(v)) }
    }
    pub fn rect(&self, k: &str) -> Res<Option<Rect>> {
        match self.numbers(k, 4)? {
            Some(v) if v[2] < 0.0 || v[3] < 0.0 => bad(format!("{k} must have a size of at least 0")),
            v => Ok(v.map(|v| Rect { x: v[0], y: v[1], w: v[2], h: v[3] })),
        }
    }
    pub fn need_rect(&self, k: &str) -> Res<Rect> {
        self.str(k)?;
        Ok(self.rect(k)?.unwrap())
    }
    pub fn point(&self, k: &str) -> Res<Option<Point>> {
        Ok(self.numbers(k, 2)?.map(|v| Point { x: v[0], y: v[1] }))
    }
    /// A JSON value, or the path of a file that holds one.
    pub fn json(&self, k: &str) -> Res<Option<Value>> {
        let Some(text) = self.opt(k) else { return Ok(None) };
        let t = text.trim();
        let text = if t.starts_with('[') || t.starts_with('{') { t.to_string() } else {
            std::fs::read_to_string(t).or_else(|e| bad(format!("{k}: cannot read {t}: {e}")))?
        };
        serde_json::from_str(&text).map(Some).or_else(|e| bad(format!("{k} is not valid JSON: {e}")))
    }
}

fn main() {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let result = match raw.first() {
        Some(command) if command == "exec-app" => commands::exec_app(&raw[1..]),
        Some(command) => commands::run(command, &Args::new(&raw[1..])),
        None => bad("missing subcommand"),
    };
    match result {
        Ok(v) => println!("{v}"),
        Err(e) => {
            println!("{}", json!({"error": e.code, "message": e.message}));
            std::process::exit(e.exit);
        }
    }
}
