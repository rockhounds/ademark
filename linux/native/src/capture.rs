//! The capture behind echo, watch, lag and scroll. One thread waits for draws and copies pixels with a timestamp; a
//! second one reads the text. Reading never delays a timestamp, and equal pixels are read once.
use crate::ocr::{Image, Ocr};
use crate::x::{Changes, Grabber, X};
use crate::{fail, now_ns, rules, sleep_until, Rect, Res};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;

const FRAME_NS: u64 = 1_000_000_000 / 60;
/// Frames waiting to be read. Past this the capture fails loudly: a dropped frame could hide the one that counts.
const BACKLOG: usize = 1200;

#[derive(Clone)]
pub struct Frame {
    pub t: u64,
    pub lines: Vec<String>,
    pub dirty: usize,
    pub rects: Vec<Rect>,
    pub columns: Option<Vec<u32>>,
    pub absent: Option<Vec<String>>,
}

pub type Wanted = Arc<dyn Fn(&[String]) -> bool + Send + Sync>;

pub struct Options {
    pub region: Rect,
    pub masks: Vec<Rect>,
    pub signatures: bool,
    /// echo --absent-region: a second region of the same pixels, read only when the first one's text asks for it.
    pub secondary: Option<(Rect, Wanted)>,
}

pub struct Capture {
    pub frames: Arc<Mutex<Vec<Frame>>>,
    pub window: Rect,
    stop: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

struct Raw {
    t: u64,
    region: Image,
    secondary: Option<Image>,
    rects: Vec<Rect>,
}

fn key(image: &Image) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    image.bgrx.hash(&mut h);
    h.finish()
}

impl Capture {
    pub fn start(window: Rect, o: Options) -> Res<Capture> {
        let x = X::open()?;
        let changes = Changes::new(&x)?;
        let bounds = Rect { x: 0.0, y: 0.0, w: window.w, h: window.h };
        let region = o.region.clip(bounds);
        let second = o.secondary.as_ref().map(|s| s.0.clip(bounds));
        // Both regions come from one copy, so they show the same moment.
        let area = match second {
            None => region,
            Some(s) => {
                let (x0, y0) = (region.x.min(s.x), region.y.min(s.y));
                Rect { x: x0, y: y0, w: (region.x + region.w).max(s.x + s.w) - x0, h: (region.y + region.h).max(s.y + s.h) - y0 }
            }
        };
        let grabber = Grabber::new(&x, area.shift(window.x, window.y))?;
        let ocr = Ocr::new()?;
        let frames = Arc::new(Mutex::new(vec![]));
        let (stop, failed, waiting) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)), Arc::new(AtomicUsize::new(0)));
        let (send, receive) = mpsc::channel::<Raw>();

        // Raw pointers in Grabber keep it from being Send; it lives on this one thread only.
        struct Only<T>(T);
        unsafe impl<T> Send for Only<T> {}
        let owned = Only((x, changes, grabber));
        let (stop2, failed2, waiting2) = (stop.clone(), failed.clone(), waiting.clone());
        let reader = std::thread::spawn(move || {
            let owned = owned;
            let Only((x, changes, grabber)) = owned;
            // The first frame is the window as it is, all of it new.
            let mut drawn = vec![window];
            while !stop2.load(Ordering::Relaxed) {
                let rects: Vec<Rect> = drawn.iter().map(|r| r.clip(window)).filter(|r| r.w > 0.0 && r.h > 0.0).map(|r| r.shift(-window.x, -window.y)).collect();
                if !rects.is_empty() {
                    let t = now_ns();
                    let Ok(all) = grabber.grab(&x) else { failed2.store(true, Ordering::Relaxed); break };
                    let raw = Raw {
                        t,
                        region: all.crop(region.shift(-area.x, -area.y)),
                        secondary: second.map(|s| all.crop(s.shift(-area.x, -area.y))),
                        rects,
                    };
                    if waiting2.fetch_add(1, Ordering::Relaxed) > BACKLOG || send.send(raw).is_err() {
                        failed2.store(true, Ordering::Relaxed);
                        break;
                    }
                    sleep_until(t + FRAME_NS);
                }
                match changes.wait(&x, 20) {
                    Ok(d) => drawn = d,
                    Err(_) => { failed2.store(true, Ordering::Relaxed); break }
                }
            }
            grabber.free(&x);
        });

        let mut settle_masks = o.masks.clone();
        settle_masks.push(o.region);
        let store = frames.clone();
        let ocr_thread = std::thread::spawn(move || {
            let mut seen: HashMap<u64, Vec<String>> = HashMap::new();
            let mut read = |image: &Image| seen.entry(key(image)).or_insert_with(|| ocr.lines(image)).clone();
            for raw in receive {
                let lines = read(&raw.region);
                let absent = match (&o.secondary, &raw.secondary) {
                    (Some((_, wanted)), Some(image)) if wanted(&lines) => Some(read(image)),
                    _ => None,
                };
                let outside: Vec<Rect> = raw.rects.into_iter().filter(|r| !settle_masks.iter().any(|m| m.contains(*r))).collect();
                store.lock().unwrap().push(Frame {
                    t: raw.t,
                    columns: o.signatures.then(|| rules::column_signature(&raw.region.bgrx, raw.region.w)),
                    lines,
                    dirty: outside.len(),
                    rects: outside.into_iter().take(8).collect(),
                    absent,
                });
                waiting.fetch_sub(1, Ordering::Relaxed);
            }
        });
        Ok(Capture { frames, window, stop, failed, threads: vec![reader, ocr_thread] })
    }

    pub fn snapshot(&self) -> Vec<Frame> {
        self.frames.lock().unwrap().clone()
    }

    pub fn last_text(&self) -> Option<Vec<char>> {
        self.frames.lock().unwrap().last().map(|f| rules::normalize(&f.lines.join(" ")))
    }

    /// The first frame from `cursor` on that matches; moves the cursor past what was looked at.
    pub fn first(&self, cursor: &mut usize, mut matches: impl FnMut(&Frame) -> bool) -> Option<Frame> {
        let frames = self.frames.lock().unwrap();
        while *cursor < frames.len() {
            *cursor += 1;
            if matches(&frames[*cursor - 1]) {
                return Some(frames[*cursor - 1].clone());
            }
        }
        None
    }

    /// Stops and reads what is still waiting. The frames stay available.
    pub fn finish(&mut self) -> Res<()> {
        self.stop.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
        if self.failed.load(Ordering::Relaxed) { fail("capture_failed", "the capture stopped before its end".into()) } else { Ok(()) }
    }
}

pub fn write_frames(path: &str, frames: &[Frame], cleared: Option<bool>) -> Res<()> {
    let list: Vec<Value> = frames.iter().map(|f| {
        let mut v = json!({"t_ns": f.t, "source": "arrival", "ocr": f.lines, "dirty_outside_masks": f.dirty,
                           "dirty_rects": f.rects.iter().map(|r| r.json()).collect::<Vec<_>>()});
        if let Some(a) = &f.absent {
            v["absent_ocr"] = json!(a);
        }
        v
    }).collect();
    let doc = json!({"cleared": cleared, "time_sources": {"pts": 0, "display": 0, "arrival": frames.len()}, "frames": list});
    if let Some(dir) = std::path::Path::new(path).parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    std::fs::write(path, format!("{doc}\n")).or_else(|e| fail("io_error", format!("cannot write {path}: {e}")))
}
