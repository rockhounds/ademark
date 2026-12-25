//! One function per subcommand. The order of checks is the original's: arguments first, then the process, then the front
//! window, and nothing is ever posted while another app is in front.
use crate::capture::{write_frames, Capture, Frame, Options, Wanted};
use crate::rules::{self, EchoReadiness};
use crate::x::{self, Combo, X};
use crate::{bad, fail, jittered, now_ns, ocr, procs, sleep_ns, sleep_until, Args, Point, Rect, Res};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

fn stop_on_signals() {
    for s in [libc::SIGINT, libc::SIGTERM] {
        unsafe { libc::signal(s, on_signal as *const () as libc::sighandler_t) };
    }
}

fn stopped() -> bool {
    STOP.load(Ordering::Relaxed)
}

pub fn run(command: &str, a: &Args) -> Res<Value> {
    match command {
        "now" => Ok(json!({"t_ns": now_ns()})),
        "procs" => Ok(procs::all().iter().map(|p| json!({"pid": p.pid, "ppid": p.ppid, "path": p.path, "name": p.name, "responsible_pid": p.responsible})).collect()),
        "permissions" => Ok(json!({"accessibility": true, "screen_recording": true})),
        "idle" => idle(a),
        "sample" => sample(a),
        "window" => window(a),
        "keys" => keys(a),
        "click" => click(a),
        "echo" => echo(a),
        "watch" => watch(a),
        "lag" => lag(a),
        "scroll" => scroll(a),
        "cover" => cover(a),
        "screenshot" => {
            let (pid, out) = (a.pid(false)?, a.str("--out")?);
            let x = X::open()?;
            let Some((_, r)) = x.window(pid) else { return no_window(pid) };
            ocr::write_png(out, &x::screenshot(&x, r)?)?;
            Ok(json!({"path": out}))
        }
        "ocr" => {
            let image = ocr::read_png(a.str("--image")?)?;
            let part = match a.rect("--region")? { Some(r) => image.crop(r), None => image };
            Ok(json!({"lines": ocr::Ocr::new()?.lines(&part)}))
        }
        "probe-region" => probe_region(a),
        "open-app" => open_app(a),
        "quit-app" => quit_app(a),
        "activate" => {
            let (pid, x) = (a.pid(false)?, X::open()?);
            let Some((w, _)) = x.window(pid) else { return no_window(pid) };
            x.activate(w);
            Ok(json!({"window_id": w}))
        }
        "app-running" => Ok(json!({"pid": x::running(&find_app(a)?)})),
        "ax-tree" | "menu-shortcuts" | "ax-press" => fail("runtime_error", format!("{command} reads the macOS Accessibility tree and has no Linux version")),
        other => bad(format!("unknown subcommand: {other}")),
    }
}

fn no_window<T>(pid: i32) -> Res<T> {
    fail("window_not_found", format!("pid {pid} has no window on screen"))
}

// ---------- idle and sample ----------

/// (busy ticks, all ticks) of the whole machine. Waiting for the disk is idle, as on the Mac. Steal is not our work.
fn cpu_ticks() -> Res<(u64, u64)> {
    let text = std::fs::read_to_string("/proc/stat").or_else(|e| fail("runtime_error", format!("/proc/stat: {e}")))?;
    let v: Vec<u64> = text.lines().next().unwrap_or("").split_whitespace().skip(1).filter_map(|n| n.parse().ok()).collect();
    if v.len() < 8 {
        return fail("runtime_error", "/proc/stat has no cpu line".into());
    }
    let busy = v[0] + v[1] + v[2] + v[5] + v[6];
    Ok((busy, busy + v[3] + v[4] + v[7]))
}

fn idle(a: &Args) -> Res<Value> {
    let (limit, quiet_ms, cap) = (a.num("--cpu-cores")?, a.int("--quiet-ms")?, a.num("--cap-s")?);
    if limit <= 0.0 {
        return bad("--cpu-cores must be greater than 0");
    }
    if quiet_ms < 100 {
        return bad("--quiet-ms must be at least 100");
    }
    if cap <= 0.0 || cap > 600.0 {
        return bad("--cap-s must be greater than 0 and at most 600");
    }
    let started = now_ns();
    let deadline = started + (cap * 1e9) as u64;
    let cpus = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) } as f64;
    let (mut previous, mut samples, mut last, mut quiet) = (cpu_ticks()?, vec![], 0.0, false);
    while now_ns() < deadline {
        sleep_until(deadline.min(now_ns() + 100_000_000));
        let current = cpu_ticks()?;
        if current.1 > previous.1 {
            last = current.0.saturating_sub(previous.0) as f64 / (current.1 - previous.1) as f64 * cpus;
            samples.push((now_ns(), last));
        }
        previous = current;
        if now_ns() < deadline && rules::is_quiet(&samples, limit, quiet_ms as u64 * 1_000_000) {
            quiet = true;
            break;
        }
    }
    Ok(json!({"waited_ms": (now_ns() - started) as f64 / 1e6, "quiet": quiet, "cores_last": last}))
}

fn csv(value: &str) -> String {
    if value.contains([',', '"', '\n']) { format!("\"{}\"", value.replace('"', "\"\"")) } else { value.into() }
}

fn sample(a: &Args) -> Res<Value> {
    let Some(rules) = a.json("--rules")? else { return bad("missing --rules") };
    let (hz, duration, path) = (a.num("--hz")?, a.num("--duration-s")?, a.str("--csv")?);
    if hz <= 0.0 || hz > 1000.0 {
        return bad("--hz must be greater than 0 and at most 1000");
    }
    if !(0.0..=86_400.0).contains(&duration) {
        return bad("--duration-s must be between 0 and 86400");
    }
    let rules = procs::Rules::parse(&rules, &std::env::var("HOME").unwrap_or_default())?;
    stop_on_signals();
    if let Some(dir) = std::path::Path::new(path).parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let io = |e: std::io::Error| crate::Failure { code: "io_error", message: format!("cannot write {path}: {e}"), exit: 4 };
    let mut file = std::fs::File::create(path).map_err(io)?;
    writeln!(file, "t_ns,pid,ppid,group,exe,phys_footprint_b,lifetime_max_b,cpu_user_ns,cpu_sys_ns,wakeups_idle,wakeups_irq,energy_nj").map_err(io)?;

    let started = now_ns();
    let interval = ((1e9 / hz) as u64).max(1);
    let end = if duration == 0.0 { u64::MAX } else { started + (duration * 1e9) as u64 };
    let (mut tick, mut rows, mut refresh) = (0u64, 0u64, started);
    let mut table: Vec<(i32, i32, String, bool)> = vec![];
    let mut peak: HashMap<i32, i64> = HashMap::new();
    let (mut app, mut agents, mut total) = (vec![], vec![], vec![]);
    while !stopped() && now_ns() < end {
        let t = now_ns();
        if t >= refresh {
            let all = procs::all();
            let groups = procs::attribute(&rules, &all);
            table = all.into_iter().filter_map(|p| groups.get(&p.pid).map(|g| (p.pid, p.ppid, csv(&p.path), *g))).collect();
            refresh = t + 1_000_000_000;
        }
        let (mut sums, mut text) = ([0i64, 0i64], String::new());
        for (pid, ppid, path, agent) in &table {
            let Some(u) = procs::usage(*pid) else { continue };
            sums[*agent as usize] += u.memory_b;
            // The highest value this sampler saw. Linux keeps a peak for resident memory only, which is another number.
            let top = peak.entry(*pid).or_insert(0);
            *top = (*top).max(u.memory_b);
            // Energy has no counter in a virtual machine. -1 is the harness's "not readable".
            text += &format!("{t},{pid},{ppid},{},{path},{},{top},{},{},{},0,-1\n", if *agent { "agents" } else { "app" }, u.memory_b, u.user_ns, u.sys_ns, u.switches);
            rows += 1;
        }
        file.write_all(text.as_bytes()).map_err(io)?;
        app.push(sums[0]);
        agents.push(sums[1]);
        total.push(sums[0] + sums[1]);
        tick += 1;
        let next = started + tick * interval;
        while !stopped() && now_ns() < next {
            sleep_ns((next - now_ns().min(next)).min(50_000_000));
        }
    }
    Ok(json!({"ticks": tick, "rows": rows, "pids": peak.len(), "app_median_b": rules::median(&app), "app_p95_b": rules::percentile(&app, 0.95),
              "agents_median_b": rules::median(&agents), "total_median_b": rules::median(&total), "total_p95_b": rules::percentile(&total, 0.95)}))
}

// ---------- window, keys, click, cover ----------

fn window(a: &Args) -> Res<Value> {
    let pid = a.pid(false)?;
    let size: Vec<f64> = a.str("--size")?.to_lowercase().split('x').filter_map(|p| p.trim().parse().ok()).collect();
    if size.len() != 2 || size.iter().any(|v| *v <= 0.0) {
        return bad("--size must be WxH with positive numbers");
    }
    procs::alive(pid)?;
    let x = X::open()?;
    let Some((w, _)) = x.window(pid) else { return no_window(pid) };
    let want = Rect { x: 80.0, y: 60.0, w: size[0], h: size[1] };
    x.place(w, want);
    if a.has("--front") {
        x.activate(w);
    }
    // The window manager and the app answer in their own time; the original waits 150 ms.
    let deadline = now_ns() + 2_000_000_000;
    sleep_ns(150_000_000);
    while x.window(pid).is_some_and(|n| n.1 != want) && now_ns() < deadline {
        sleep_ns(20_000_000);
    }
    let Some((id, r)) = x.window(pid) else { return no_window(pid) };
    Ok(json!({"window_id": id, "frame": r.json()}))
}

fn keys(a: &Args) -> Res<Value> {
    let pid = a.pid(false)?;
    let (text, combo) = (a.opt("--text"), a.opt("--combo").map(x::parse_combo).transpose()?);
    if [text.is_some(), combo.is_some(), a.has("--enter")].iter().filter(|b| **b).count() != 1 {
        return bad("keys needs exactly one of --text, --combo, --enter");
    }
    procs::alive(pid)?;
    let x = X::open()?;
    x.require_front(pid)?;
    let t = now_ns();
    match (text, combo) {
        (Some(text), _) => text.chars().for_each(|c| x.type_char(c)),
        (_, Some(c)) => x.press(&c),
        _ => x.press(&x::enter()),
    }
    Ok(json!({"t_ns": t}))
}

fn click(a: &Args) -> Res<Value> {
    let pid = a.pid(false)?;
    let Some(p) = a.point("--at")? else { return bad("missing --at") };
    let count = if a.has("--count") { a.int("--count")? } else { 1 };
    if !(1..=3).contains(&count) {
        return bad("--count must be 1, 2 or 3");
    }
    procs::alive(pid)?;
    let x = X::open()?;
    let Some((_, r)) = x.window(pid) else { return no_window(pid) };
    x.require_front(pid)?;
    let before = x.pointer();
    let t = now_ns();
    x.warp(Point { x: r.x + p.x, y: r.y + p.y });
    for i in 0..count {
        x.button(1);
        if i + 1 < count {
            sleep_ns(10_000_000);
        }
    }
    if let Some(p) = before {
        x.warp(p);
    }
    Ok(json!({"t_ns": t}))
}

fn cover(a: &Args) -> Res<Value> {
    let (pid, duration) = (a.pid(false)?, a.num("--duration-s")?);
    if !(0.0..=86_400.0).contains(&duration) {
        return bad("--duration-s must be between 0 and 86400");
    }
    let x = X::open()?;
    let Some((id, r)) = x.wait_window(pid, now_ns() + 5_000_000_000) else { return no_window(pid) };
    stop_on_signals();
    let w = x.cover(r)?;
    let shown = now_ns();
    while !stopped() && now_ns() < shown + (duration * 1e9) as u64 {
        sleep_ns(20_000_000);
    }
    x.uncover(w);
    Ok(json!({"window_id": id, "frame": r.json(), "shown_ns": shown, "closed_ns": now_ns()}))
}

// ---------- triggers and the capture run shared by echo and watch ----------

enum Trigger {
    Open(x::App, Vec<String>),
    Keys(Combo),
    Type(String),
    Click(Point),
    Enter,
    Wait(u64),
}

fn app_by(id: Option<&str>, path: Option<&str>) -> Res<x::App> {
    let found = match (path.filter(|p| !p.is_empty()), id) {
        (Some(p), _) => x::app_at(p),
        (None, Some(id)) => x::apps().into_iter().find(|a| a.id == id),
        _ => None,
    };
    found.ok_or(crate::Failure { code: "app_not_found", message: format!("cannot resolve {}", path.or(id).unwrap_or("application")), exit: 4 })
}

fn triggers(a: &Args) -> Res<Vec<Trigger>> {
    let Some(v) = a.json("--triggers")? else { return bad("missing --triggers") };
    let Some(list) = v.as_array() else { return bad("triggers must be a JSON array") };
    list.iter().map(|t| Ok(match t["kind"].as_str() {
        Some("open") => {
            if t["bundleId"].as_str().or(t["appPath"].as_str()).is_none() {
                return bad("open trigger needs bundleId or appPath");
            }
            let args = t["args"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
            Trigger::Open(app_by(t["bundleId"].as_str(), t["appPath"].as_str())?, args)
        }
        Some("keys") => match t["combo"].as_str() { Some(c) => Trigger::Keys(x::parse_combo(c)?), None => return bad("keys trigger needs combo") },
        Some("type") => match t["text"].as_str() { Some(s) => Trigger::Type(s.into()), None => return bad("type trigger needs text") },
        Some("click") => match (t["point"]["x"].as_f64(), t["point"]["y"].as_f64()) { (Some(x), Some(y)) => Trigger::Click(Point { x, y }), _ => return bad("click trigger needs point {x,y}") },
        Some("enter") => Trigger::Enter,
        Some("wait") => match t["ms"].as_u64() { Some(ms) => Trigger::Wait(ms), None => return bad("wait trigger needs ms") },
        Some(k) => return bad(format!("unknown trigger kind: {k}")),
        None => return bad("trigger is missing kind"),
    })).collect()
}

struct Run {
    x: X,
    pid: i32,
    t0: u64,
    capture: Capture,
    /// Set when the triggers moved the app's window and the capture followed it.
    moved: Option<u64>,
}

struct Begin<'a> {
    pid: i32,
    triggers: &'a [Trigger],
    focus: Option<Point>,
    timeout: f64,
    options: &'a dyn Fn() -> Options,
}

/// CaptureRunStarter.begin: capture first when the window exists, t0 right before the last trigger that is not a wait.
fn begin(b: Begin) -> Res<Run> {
    let x = X::open()?;
    let deadline = now_ns() + (b.timeout * 1e9) as u64;
    let target = b.triggers.iter().find_map(|t| if let Trigger::Open(app, _) = t { Some(app) } else { None });
    // --pid 0 is the app that the first open trigger starts.
    let mut known = b.pid;
    let mut current = || {
        if known == 0 {
            known = target.and_then(x::running).unwrap_or(0);
        }
        (known > 0).then_some(known)
    };
    let mut capture = match current().and_then(|p| x.window(p)) {
        Some((_, r)) => Some(Capture::start(r, (b.options)())?),
        None => None,
    };
    let mut t0 = now_ns();
    let mut skipped = 0;
    let commit = b.triggers.iter().rposition(|t| !matches!(t, Trigger::Wait(_)));
    for (i, t) in b.triggers.iter().enumerate() {
        if Some(i) == commit {
            t0 = now_ns();
        }
        match t {
            Trigger::Open(app, args) => { launch(&x, app, args)?; }
            Trigger::Wait(ms) => sleep_ns(ms * 1_000_000),
            Trigger::Click(p) => {
                let mut r = None;
                while r.is_none() && now_ns() < deadline {
                    r = current().and_then(|pid| x.window(pid));
                    if r.is_none() { sleep_ns(20_000_000) }
                }
                let Some((_, r)) = r else { return fail("window_not_found", "click trigger found no window".into()) };
                if current().is_some_and(|pid| x.wait_front(pid, deadline)) { x.click(Point { x: r.x + p.x, y: r.y + p.y }) } else { skipped += 1 }
            }
            post => {
                if !current().is_some_and(|pid| x.wait_front(pid, deadline)) {
                    skipped += 1;
                    continue;
                }
                match post {
                    Trigger::Keys(c) => x.press(c),
                    Trigger::Type(s) => s.chars().for_each(|c| x.type_char(c)),
                    _ => x.press(&x::enter()),
                }
            }
        }
    }
    if skipped > 0 {
        if let Some(c) = &mut capture { let _ = c.finish(); }
        return fail("trigger_skipped", format!("{skipped} trigger(s) skipped: pid {} was not frontmost", current().unwrap_or(0)));
    }
    let mut pid = current();
    while pid.is_none() && now_ns() < deadline {
        sleep_ns(5_000_000);
        pid = current();
    }
    let Some(pid) = pid else { return fail("app_not_found", "the app did not start in time".into()) };
    let mut moved = None;
    let capture = match capture {
        None => match x.wait_window(pid, deadline) {
            Some((_, r)) => Capture::start(r, (b.options)())?,
            None => return fail("window_not_found", format!("pid {pid} showed no window within {} s", b.timeout)),
        },
        Some(mut c) => match x.window(pid) {
            Some((_, r)) if r != c.window => {
                c.finish()?;
                let earlier = c.snapshot();
                moved = Some(now_ns());
                let next = Capture::start(r, (b.options)())?;
                next.frames.lock().unwrap().splice(0..0, earlier);
                next
            }
            _ => c,
        },
    };
    if let Some(p) = b.focus {
        if x.wait_front(pid, deadline) {
            x.click(Point { x: capture.window.x + p.x, y: capture.window.y + p.y });
        }
    }
    Ok(Run { x, pid, t0, capture, moved })
}

fn timeout(a: &Args) -> Res<f64> {
    let t = a.num("--timeout-s")?;
    if t > 0.0 { Ok(t) } else { bad("--timeout-s must be positive") }
}

fn ms(from: u64, to: u64) -> f64 {
    to.saturating_sub(from) as f64 / 1e6
}

fn watch(a: &Args) -> Res<Value> {
    let pid = a.pid(true)?;
    let needles: Vec<String> = match (a.opt("--text"), a.json("--texts")?) {
        (Some(t), None) => vec![t.into()],
        (None, Some(v)) => {
            let list: Vec<String> = v.as_array().map(|l| l.iter().filter_map(|s| s.as_str().filter(|s| !s.is_empty()).map(String::from)).collect()).unwrap_or_default();
            if list.is_empty() || Some(list.len()) != v.as_array().map(|l| l.len()) {
                return bad("--texts must be a JSON array of strings that are not empty");
            }
            list
        }
        (None, None) => return bad("missing --text"),
        _ => return bad("--text and --texts cannot both be set"),
    };
    let region = a.need_rect("--region")?;
    let list = triggers(a)?;
    let (limit, frames) = (timeout(a)?, a.str("--frames")?);
    let fuzzy = if a.has("--fuzzy") { a.int("--fuzzy")? } else { 0 };
    if !(0..=3).contains(&fuzzy) {
        return bad("--fuzzy must be 0 to 3");
    }
    let nearly = a.has("--nearly");
    if nearly && fuzzy > 0 {
        return bad("--nearly and --fuzzy cannot both be set");
    }
    let find = |lines: &[String]| if nearly { rules::first_nearly(lines, &needles) } else { rules::first_needle(lines, &needles, fuzzy as usize) };
    let mut run = begin(Begin { pid, triggers: &list, focus: None, timeout: limit, options: &|| Options { region, masks: vec![], signatures: false, secondary: None } })?;
    let earliest = run.t0.max(run.moved.unwrap_or(0));
    let deadline = run.t0 + (limit * 1e9) as u64;
    let matches = |f: &Frame| f.t >= earliest && f.t <= deadline && find(&f.lines).is_some();
    let (mut cursor, mut seen) = (0, None);
    while seen.is_none() && now_ns() < deadline {
        seen = run.capture.first(&mut cursor, matches);
        if seen.is_none() { sleep_ns(2_000_000) }
    }
    run.capture.finish()?;
    // Frames taken in time but read after the deadline still count: their timestamps decide.
    seen = seen.or_else(|| run.capture.first(&mut cursor, matches));
    write_frames(frames, &run.capture.snapshot(), None)?;
    Ok(json!({"t0_ns": run.t0, "seen_ns": seen.as_ref().map(|f| f.t), "ms": seen.as_ref().map(|f| ms(run.t0, f.t)),
              "timed_out": seen.is_none(), "seen_text": seen.as_ref().and_then(|f| find(&f.lines).cloned())}))
}

fn echo(a: &Args) -> Res<Value> {
    let pid = a.pid(true)?;
    let list = triggers(a)?;
    let region = a.need_rect("--region")?;
    let focus = a.point("--focus-click")?;
    let probe: Vec<char> = a.str("--probe")?.chars().collect();
    let interval = a.int("--interval-ms")?;
    if interval <= 0 {
        return bad("--interval-ms must be positive");
    }
    let limit = timeout(a)?;
    let cap = if a.has("--settle-cap-s") { a.num("--settle-cap-s")? } else { 5.0 };
    if cap <= 0.0 || cap > 30.0 {
        return bad("--settle-cap-s must be greater than 0 and at most 30");
    }
    let frames = a.str("--frames")?;
    let mut masks = vec![];
    if let Some(v) = a.json("--masks")? {
        let Some(l) = v.as_array() else { return bad("--masks must hold a JSON array") };
        for m in l {
            match (m["x"].as_f64(), m["y"].as_f64(), m["w"].as_f64(), m["h"].as_f64()) {
                (Some(x), Some(y), Some(w), Some(h)) => masks.push(Rect { x, y, w, h }),
                _ => return bad("mask must be {x,y,w,h}"),
            }
        }
    }
    let clear = x::parse_clear(a.opt("--clear"))?;
    let (absent, absent_region, also) = (a.opt("--absent"), a.rect("--absent-region")?, a.opt("--absent-also"));
    if absent_region.is_some() && absent.is_none() {
        return bad("--absent-region needs --absent");
    }
    if also.is_some() && absent_region.is_none() {
        return bad("--absent-also needs --absent-region");
    }
    let probe_text: String = probe.iter().collect();
    let new_readiness = || EchoReadiness::new(&probe_text, absent, absent_region.is_some(), also);
    let readiness = Arc::new(Mutex::new(new_readiness()));
    let options = || {
        let shared = readiness.clone();
        let wanted: Wanted = Arc::new(move |lines: &[String]| shared.lock().unwrap().echoes(lines));
        Options { region, masks: masks.clone(), signatures: false, secondary: absent_region.map(|r| (r, wanted)) }
    };
    let mut run = begin(Begin { pid, triggers: &list, focus, timeout: limit, options: &options })?;
    let t0 = run.t0;
    let ready = type_until_ready(&mut run, &probe, interval as u64 * 1_000_000, t0 + (limit * 1e9) as u64, &readiness);

    let cleared = run.x.is_front(run.pid);
    if cleared {
        clear.iter().for_each(|c| run.x.press(c));
    }
    let (cap_ns, quiet) = ((cap * 1e9) as u64, 1_000_000_000);
    let settled = |c: &Capture| rules::first_settled(&c.frames.lock().unwrap().iter().map(|f| (f.t, f.dirty)).collect::<Vec<_>>(), t0, cap_ns, quiet);
    let mut settled_ns = None;
    while settled_ns.is_none() && now_ns() < t0 + cap_ns {
        settled_ns = settled(&run.capture);
        if settled_ns.is_none() { sleep_ns(20_000_000) }
    }
    run.capture.finish()?;
    settled_ns = settled_ns.or_else(|| settled(&run.capture));
    let records = run.capture.snapshot();
    write_frames(frames, &records, Some(cleared))?;

    let check = new_readiness();
    let ready_at = ready.as_ref().map_or(u64::MAX, |f| f.t);
    let absent_seen = absent.is_some() && records.iter().filter(|f| f.t < ready_at).any(|f| match absent_region {
        Some(_) => f.absent.as_ref().is_some_and(|l| check.region_marker_shown(l)),
        None => check.absent_still_shown(&f.lines),
    });
    let absent_checked = absent_region.is_some() && ready.as_ref().and_then(|f| f.absent.as_ref()).is_some_and(|l| !check.region_marker_shown(l));
    Ok(json!({"t0_ns": t0, "ready_ns": ready.as_ref().map(|f| f.t), "ready_ms": ready.as_ref().map(|f| ms(t0, f.t)),
              "settled_ms": settled_ns.map(|s| ms(t0, s)), "frames": records.len(), "timed_out": ready.is_none(),
              "absent_seen": absent_seen, "absent_checked": absent_checked}))
}

/// EchoRunner.typeUntilReady: one probe character per interval, only while the app is in front.
fn type_until_ready(run: &mut Run, probe: &[char], interval: u64, deadline: u64, readiness: &Mutex<EchoReadiness>) -> Option<Frame> {
    let earliest = run.t0.max(run.moved.unwrap_or(0));
    if let Some(moved) = run.moved {
        // The new window's first frame is its starting state.
        let until = deadline.min(now_ns() + 500_000_000);
        while now_ns() < until && run.capture.snapshot().last().is_none_or(|f| f.t < moved) {
            sleep_ns(5_000_000);
        }
    }
    let mut cursor = 0;
    for f in run.capture.snapshot() {
        cursor += 1;
        if f.t >= run.moved.unwrap_or(0) {
            readiness.lock().unwrap().absorb(&f.lines);
        }
    }
    let ready = |f: &Frame| f.t >= earliest && f.t <= deadline && readiness.lock().unwrap().is_ready(&f.lines, f.absent.as_deref());
    let (mut index, mut next) = (0, now_ns());
    while now_ns() < deadline {
        if let Some(f) = run.capture.first(&mut cursor, ready) {
            return Some(f);
        }
        let now = now_ns();
        if now >= next {
            if run.x.is_front(run.pid) {
                let c = probe[index % probe.len()];
                readiness.lock().unwrap().typed(c);
                run.x.type_char(c);
                index += 1;
            }
            next += jittered(interval);
            if next < now {
                next = now + jittered(interval);
            }
        }
        sleep_ns(2_000_000);
    }
    // Give the reader a moment for frames taken before the deadline.
    sleep_ns(500_000_000);
    run.capture.first(&mut cursor, ready)
}

fn lag(a: &Args) -> Res<Value> {
    let pid = a.pid(false)?;
    let region = a.need_rect("--region")?;
    let (count, interval) = (a.int("--count")?, a.int("--interval-ms")?);
    if count <= 0 || interval <= 0 {
        return bad("--count and --interval-ms must be positive");
    }
    let frames = a.str("--frames")?;
    let clear = x::parse_clear(a.opt("--clear"))?;
    let x = X::open()?;
    let Some((_, r)) = x.wait_window(pid, now_ns() + 30_000_000_000) else { return no_window(pid) };
    let mut capture = Capture::start(r, Options { region, masks: vec![], signatures: true, secondary: None })?;
    let min_columns = rules::min_columns(1.0);
    let probe: Vec<char> = "ademarkqz".chars().collect();
    let (mut posts, mut echoes, mut cursor, mut typed) = (vec![], vec![], 0, String::new());
    let mut baseline = capture.last_text().unwrap_or_default();
    for i in 0..count as usize {
        baseline = capture.last_text().unwrap_or(baseline);
        let c = probe[i % probe.len()];
        let post = now_ns();
        let posted = x.is_front(pid);
        if posted {
            x.type_char(c);
            typed.push(c);
        }
        let mut seen = None;
        while posted && seen.is_none() && now_ns() < post + rules::MISS_NS {
            let earlier: Vec<Frame> = capture.snapshot().into_iter().filter(|f| f.t < post).collect();
            let recent: Vec<&[u32]> = earlier.iter().filter(|f| f.t + rules::RECENT_WINDOW_NS >= post).chain(earlier.last()).filter_map(|f| f.columns.as_deref()).collect();
            seen = capture.first(&mut cursor, |f| f.t >= post && match &f.columns {
                Some(columns) if !recent.is_empty() => rules::pixel_echoed(columns, &recent, min_columns),
                _ => rules::text_echoed(&rules::normalize(&f.lines.join(" ")), &baseline, &typed),
            }).map(|f| f.t);
            if seen.is_none() { sleep_ns(2_000_000) }
        }
        posts.push(post);
        echoes.push(seen);
        sleep_until(post + jittered(interval as u64 * 1_000_000));
    }
    if x.is_front(pid) {
        clear.iter().for_each(|c| x.press(c));
    }
    capture.finish()?;
    write_frames(frames, &capture.snapshot(), None)?;
    let probes: Vec<Option<f64>> = posts.iter().zip(&echoes).map(|(p, e)| rules::probe_latency(*p, *e)).collect();
    let samples: Vec<f64> = probes.iter().flatten().copied().collect();
    Ok(json!({"samples_ms": samples, "p50": rules::percentile(&samples, 0.5), "p95": rules::percentile(&samples, 0.95), "lost": probes.len() - samples.len(), "probes_ms": probes}))
}

fn scroll(a: &Args) -> Res<Value> {
    let pid = a.pid(false)?;
    let region = a.need_rect("--region")?;
    let (count, hz, lines, frames) = (a.int("--count")?, a.num("--hz")?, a.int("--lines")?, a.str("--frames")?);
    if region.w <= 0.0 || region.h <= 0.0 || count <= 0 || hz <= 0.0 || hz > 1000.0 {
        return bad("--region and --count must be positive, --hz over 0 and at most 1000");
    }
    let x = X::open()?;
    let Some((_, r)) = x.wait_window(pid, now_ns() + 30_000_000_000) else { return no_window(pid) };
    let mut capture = Capture::start(r, Options { region, masks: vec![], signatures: false, secondary: None })?;
    if x.is_front(pid) {
        x.warp(Point { x: r.x + region.x + region.w / 2.0, y: r.y + region.y + region.h / 2.0 });
    }
    let interval = ((1e9 / hz) as u64).max(1);
    let t0 = now_ns();
    let (mut posted, mut skipped, mut last) = (0, 0, t0);
    for i in 0..count as u64 {
        if x.is_front(pid) {
            x.wheel(lines);
            last = now_ns();
            posted += 1;
        } else {
            skipped += 1;
        }
        sleep_until(t0 + (i + 1) * interval);
    }
    let end = last + interval;
    sleep_ns(1_000_000_000);
    capture.finish()?;
    if skipped > 0 {
        return fail("trigger_skipped", format!("{skipped} trigger(s) skipped: pid {pid} was not frontmost"));
    }
    let records = capture.snapshot();
    write_frames(frames, &records, None)?;
    let (gaps, longest) = rules::frame_gaps(&records.iter().map(|f| f.t).collect::<Vec<_>>(), t0, end);
    Ok(json!({"t0_ns": t0, "t_end_ns": end, "posted": posted, "frames": records.len(), "gaps_over_33ms": gaps, "max_gap_ms": longest}))
}

fn probe_region(a: &Args) -> Res<Value> {
    let pid = a.pid(false)?;
    let (search, text) = (a.need_rect("--search")?, a.str("--text")?);
    let clear = x::parse_clear(a.opt("--clear"))?;
    let x = X::open()?;
    let Some((_, r)) = x.window(pid) else { return no_window(pid) };
    x.require_front(pid)?;
    let before = x::screenshot(&x, r)?;
    text.chars().for_each(|c| x.type_char(c));
    sleep_ns(400_000_000);
    let after = x::screenshot(&x, r)?;
    let s = search.clip(Rect { x: 0.0, y: 0.0, w: r.w, h: r.h });
    let (mut x0, mut y0, mut x1, mut y1) = (usize::MAX, usize::MAX, 0, 0);
    for py in s.y as usize..(s.y + s.h) as usize {
        for px in s.x as usize..(s.x + s.w) as usize {
            let i = (py * before.w + px) * 4;
            if (0..3).any(|k| before.bgrx[i + k].abs_diff(after.bgrx[i + k]) > 24) {
                (x0, y0, x1, y1) = (x0.min(px), y0.min(py), x1.max(px + 1), y1.max(py + 1));
            }
        }
    }
    let rect = (x1 > 0).then(|| Rect { x: x0 as f64, y: y0 as f64, w: (x1 - x0) as f64, h: (y1 - y0) as f64 });
    let found = match rect {
        Some(c) => {
            let part = after.crop(Rect { x: c.x - 8.0, y: c.y - 8.0, w: c.w + 16.0, h: c.h + 16.0 });
            rules::first_needle(&ocr::Ocr::new()?.lines(&part), &[text.to_string()], 0).is_some()
        }
        None => false,
    };
    let cleared = x.is_front(pid);
    if cleared {
        clear.iter().for_each(|c| x.press(c));
    }
    Ok(json!({"rect": rect.map(|r| r.json()), "ocr_found": found, "cleared": cleared}))
}

// ---------- opening and closing apps: what `open`, launchctl and AppleScript do on a Mac ----------

fn find_app(a: &Args) -> Res<x::App> {
    if let Some(name) = a.opt("--name") {
        let name = name.trim_end_matches(".app");
        return x::apps().into_iter().find(|p| p.name == name).ok_or(crate::Failure { code: "app_not_found", message: format!("no app named {name}"), exit: 4 });
    }
    app_by(a.opt("--bundle-id"), a.opt("--path"))
}

/// `launchctl setenv` values, kept by linux/bin/launchctl. An app started from now on sees them.
fn launch_env() -> Vec<(String, String)> {
    let path = std::env::var("ADEMARK_LAUNCH_ENV").unwrap_or(format!("{}/.ademark-launch-env.json", std::env::var("HOME").unwrap_or_default()));
    std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str::<HashMap<String, String>>(&t).ok()).unwrap_or_default().into_iter().collect()
}

fn launch(x: &X, app: &x::App, args: &[String]) -> Res<()> {
    if let Some(pid) = x::running(app) {
        // `open` on a running app brings it to the front.
        if let Some((w, _)) = x.window(pid) {
            x.activate(w);
        }
        return Ok(());
    }
    let me = std::env::current_exe().or_else(|e| fail("runtime_error", e.to_string()))?;
    let mut c = std::process::Command::new(me);
    c.arg("exec-app").arg(&app.exe).args(args).current_dir("/").stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    // The app gets a clean login environment, as launchd gives it, never the harness's own.
    let keep: HashSet<&str> = ["HOME", "USER", "LOGNAME", "SHELL", "LANG", "PATH", "DISPLAY", "XAUTHORITY", "XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS", "TMPDIR"].into();
    c.env_clear().envs(std::env::vars().filter(|(k, _)| keep.contains(k.as_str())));
    if let Ok(path) = std::env::var("ADEMARK_LOGIN_PATH") {
        c.env("PATH", path);
    }
    c.envs(launch_env());
    unsafe {
        c.pre_exec(|| {
            // A second fork, so the app is a child of init like every app a Mac opens.
            match libc::fork() {
                -1 => return Err(std::io::Error::last_os_error()),
                0 => {}
                _ => libc::_exit(0),
            }
            libc::setsid();
            Ok(())
        });
    }
    match c.spawn() {
        Ok(mut child) => { let _ = child.wait(); Ok(()) }
        Err(e) => fail("app_not_found", format!("cannot start {}: {e}", app.exe)),
    }
}

/// `exec-app <executable> <args...>`: becomes the app, with its own pid as the marker everything it starts inherits.
pub fn exec_app(argv: &[String]) -> Res<Value> {
    let Some(exe) = argv.first() else { return bad("missing executable") };
    let e = std::process::Command::new(exe).args(&argv[1..]).env(procs::RESPONSIBLE_ENV, std::process::id().to_string()).exec();
    fail("app_not_found", format!("cannot start {exe}: {e}"))
}

fn open_app(a: &Args) -> Res<Value> {
    let app = find_app(a)?;
    let args: Vec<String> = a.json("--args")?.and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default();
    launch(&X::open()?, &app, &args)?;
    Ok(json!({"path": app.path}))
}

/// AppleScript `quit app`. Electron answers SIGTERM on Linux as it answers the quit event on a Mac: it quits by itself.
fn quit_app(a: &Args) -> Res<Value> {
    let app = find_app(a)?;
    let pid = x::running(&app);
    if let Some(pid) = pid {
        unsafe { libc::kill(pid, libc::SIGTERM) };
    }
    Ok(json!({"pid": pid}))
}
