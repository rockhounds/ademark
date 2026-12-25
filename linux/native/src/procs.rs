//! Processes from /proc: the table, attribution to an app (Attribution.swift), and what one process uses.
use crate::{bad, fail, Res};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;

pub struct Proc {
    pub pid: i32,
    pub ppid: i32,
    pub path: String,
    pub name: String,
    pub responsible: Option<i32>,
    pub start: u64,
}

/// `open-app` puts its own pid in this variable. Everything the app starts inherits it, also after its parent died,
/// which is what macOS calls the responsible process.
pub const RESPONSIBLE_ENV: &str = "ADEMARK_RESPONSIBLE_PID";

/// The fields of /proc/<pid>/stat after the command name, which may hold spaces and brackets.
fn stat(pid: i32) -> Option<(String, Vec<String>)> {
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (open, close) = (text.find('(')?, text.rfind(')')?);
    Some((text[open + 1..close].to_string(), text[close + 1..].split_whitespace().map(String::from).collect()))
}

pub fn read(pid: i32) -> Option<Proc> {
    let (name, f) = stat(pid)?;
    if f[0] == "Z" {
        return None;
    }
    let path = fs::read_link(format!("/proc/{pid}/exe")).ok()?.to_string_lossy().trim_end_matches(" (deleted)").to_string();
    let prefix = format!("{RESPONSIBLE_ENV}=");
    let responsible = fs::read(format!("/proc/{pid}/environ")).ok().and_then(|env| {
        env.split(|b| *b == 0).find_map(|v| std::str::from_utf8(v).ok()?.strip_prefix(&prefix)?.parse().ok())
    });
    Some(Proc { pid, ppid: f[1].parse().ok()?, path, name, responsible, start: f[19].parse().ok()? })
}

/// Every process this user can read. Kernel threads have no executable and are left out.
pub fn all() -> Vec<Proc> {
    let Ok(dir) = fs::read_dir("/proc") else { return vec![] };
    let mut procs: Vec<Proc> = dir.flatten().filter_map(|e| read(e.file_name().to_str()?.parse().ok()?)).collect();
    procs.sort_by_key(|p| p.pid);
    procs
}

pub fn alive(pid: i32) -> Res<()> {
    if read(pid).is_some() { Ok(()) } else { fail("process_not_found", format!("pid {pid} is not running")) }
}

pub fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

pub struct Rules {
    root_pids: Vec<i32>,
    prefixes: Vec<String>,
    agents: Vec<String>,
    exclude: HashSet<String>,
    harness: Vec<i32>,
}

fn normalize_prefix(prefix: &str, home: &str) -> String {
    let p = prefix.trim();
    let full = if p == "~" { home.to_string() } else if let Some(rest) = p.strip_prefix("~/") { format!("{home}/{rest}") } else { p.to_string() };
    if full.len() > 1 { full.trim_end_matches('/').to_string() } else { full }
}

pub fn has_prefix(path: &str, prefix: &str) -> bool {
    !prefix.is_empty() && (path == prefix || path.starts_with(&format!("{}/", prefix.trim_end_matches('/'))))
}

impl Rules {
    pub fn parse(v: &Value, home: &str) -> Res<Rules> {
        if !v.is_object() {
            return bad("rules file is not a JSON object");
        }
        let strings = |k: &str| -> Vec<String> { v[k].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default() };
        let pids = |k: &str| -> Vec<i32> { v[k].as_array().map(|a| a.iter().filter_map(|x| x.as_i64().map(|n| n as i32)).collect()).unwrap_or_default() };
        let mut paths = strings("bundlePaths");
        paths.extend(strings("vendorDirs"));
        let fixed = ["systemd", "Xvfb", "Xorg", "openbox"];
        // Vendor folders can sit behind a symlink (~/Library/Application Support is ~/.config here), and /proc shows
        // the resolved path, so both spellings count.
        let mut prefixes = Vec::new();
        for p in paths.iter().map(|p| normalize_prefix(p, home)).filter(|p| !p.is_empty()) {
            if let Ok(real) = fs::canonicalize(&p) {
                let real = real.to_string_lossy().to_string();
                if real != p {
                    prefixes.push(real);
                }
            }
            prefixes.push(p);
        }
        Ok(Rules {
            root_pids: pids("rootPids"),
            prefixes,
            agents: strings("agentExecutables"),
            exclude: strings("excludeNames").iter().map(|s| s.to_lowercase()).chain(fixed.iter().map(|s| s.to_lowercase())).collect(),
            harness: pids("harnessPids"),
        })
    }
    fn in_app(&self, path: &str) -> bool {
        self.prefixes.iter().any(|p| has_prefix(path, p))
    }
    fn is_agent(&self, p: &Proc) -> bool {
        self.agents.iter().map(|a| a.trim()).filter(|a| !a.is_empty()).any(|a| {
            if a.contains('/') { has_prefix(&p.path, a) } else { basename(&p.path) == a || p.name == a }
        })
    }
}

/// pid -> true when it belongs to the agents group, false for the app group.
pub fn attribute(rules: &Rules, procs: &[Proc]) -> HashMap<i32, bool> {
    let parents: HashMap<i32, i32> = procs.iter().map(|p| (p.pid, p.ppid)).collect();
    let by_pid: HashMap<i32, &Proc> = procs.iter().map(|p| (p.pid, p)).collect();
    let chain = |pid: i32| -> Vec<i32> {
        let mut out = vec![];
        let mut current = parents.get(&pid).copied();
        while let Some(p) = current.filter(|p| *p > 0 && *p != pid && !out.contains(p)) {
            out.push(p);
            current = parents.get(&p).copied();
        }
        out
    };
    let mut excluded: HashSet<i32> = procs.iter()
        .filter(|p| rules.exclude.contains(&p.name.to_lowercase()) || rules.exclude.contains(&basename(&p.path).to_lowercase()))
        .map(|p| p.pid).collect();
    // The harness can run in a tab of the measured terminal (Attribution.harnessTree).
    for &pid in rules.harness.iter().filter(|p| by_pid.contains_key(p) && !rules.root_pids.contains(p)) {
        excluded.insert(pid);
        for a in chain(pid) {
            match by_pid.get(&a) {
                Some(p) if a != 1 && !rules.root_pids.contains(&a) && !rules.in_app(&p.path) => { excluded.insert(a); }
                _ => break,
            }
        }
    }
    for p in procs.iter().filter(|p| !rules.root_pids.contains(&p.pid)) {
        if chain(p.pid).iter().take_while(|a| !rules.root_pids.contains(a)).any(|a| rules.harness.contains(a)) {
            excluded.insert(p.pid);
        }
    }
    let mut mine: HashSet<i32> = procs.iter()
        .filter(|p| !excluded.contains(&p.pid) && (rules.root_pids.contains(&p.pid) || rules.in_app(&p.path)))
        .map(|p| p.pid).collect();
    loop {
        let more: Vec<i32> = procs.iter()
            .filter(|p| !excluded.contains(&p.pid) && !mine.contains(&p.pid))
            .filter(|p| p.responsible.is_some_and(|r| mine.contains(&r)) || chain(p.pid).iter().any(|a| mine.contains(a)))
            .map(|p| p.pid).collect();
        if more.is_empty() { break }
        mine.extend(more);
    }
    let seeds: HashSet<i32> = mine.iter().copied().filter(|p| rules.is_agent(by_pid[p])).collect();
    mine.iter().map(|&p| (p, seeds.contains(&p) || chain(p).iter().any(|a| seeds.contains(a)))).collect()
}

pub struct Usage {
    pub memory_b: i64,
    pub user_ns: u64,
    pub sys_ns: u64,
    pub switches: u64,
}

/// Memory: this process's proportional share of anonymous and shared-memory pages, plus its swapped pages. Like the
/// macOS footprint it leaves out clean file pages (program code), and shared pages are never counted twice.
pub fn usage(pid: i32) -> Option<Usage> {
    let rollup = fs::read_to_string(format!("/proc/{pid}/smaps_rollup")).ok()?;
    let kb = |key: &str| -> i64 {
        rollup.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix(':')?.trim().split(' ').next()?.parse().ok()).unwrap_or(0)
    };
    let (_, f) = stat(pid)?;
    let tick = 1_000_000_000 / unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as u64;
    let mut switches = 0;
    if let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) {
        for t in tasks.flatten() {
            let Ok(s) = fs::read_to_string(t.path().join("status")) else { continue };
            switches += s.lines().find_map(|l| l.strip_prefix("voluntary_ctxt_switches:")?.trim().parse::<u64>().ok()).unwrap_or(0);
        }
    }
    Some(Usage {
        memory_b: (kb("Pss_Anon") + kb("Pss_Shmem") + kb("SwapPss")) * 1024,
        user_ns: f[11].parse::<u64>().ok()? * tick,
        sys_ns: f[12].parse::<u64>().ok()? * tick,
        switches,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn p(pid: i32, ppid: i32, path: &str, responsible: Option<i32>) -> Proc {
        Proc { pid, ppid, path: path.into(), name: basename(path).into(), responsible, start: 0 }
    }
    fn groups(rules: Value, procs: &[Proc]) -> Vec<(i32, bool)> {
        let mut g: Vec<_> = attribute(&Rules::parse(&rules, "/home/x").unwrap(), procs).into_iter().collect();
        g.sort();
        g
    }
    #[test]
    fn attribution() {
        let procs = [
            p(1, 0, "/sbin/init", None),
            p(10, 1, "/Applications/A.app/Contents/MacOS/a", None),
            p(11, 10, "/usr/bin/node", None),
            p(12, 11, "/home/x/.local/bin/claude", None),
            p(13, 12, "/usr/bin/git", None),
            p(20, 1, "/usr/bin/orphan", Some(10)),
            p(30, 1, "/Applications/A.app.old/Contents/MacOS/a", None),
            p(40, 1, "/home/x/.vendor/bin/d", None),
            p(50, 10, "/x/crashpad_handler", None),
        ];
        let r = serde_json::json!({"rootPids": [], "bundlePaths": ["/Applications/A.app"], "vendorDirs": ["~/.vendor"], "agentExecutables": ["claude"], "excludeNames": ["crashpad_handler"]});
        assert_eq!(groups(r, &procs), vec![(10, false), (11, false), (12, true), (13, true), (20, false), (40, false)]);
    }
    #[test]
    fn the_harness_in_a_terminal_tab_is_not_the_app() {
        let procs = [p(1, 0, "/sbin/init", None), p(10, 1, "/t/term", None), p(11, 10, "/bin/bash", None), p(12, 11, "/bin/bun", None), p(13, 12, "/bin/x", None), p(14, 10, "/bin/claude", None)];
        let r = serde_json::json!({"rootPids": [10], "bundlePaths": [], "vendorDirs": [], "agentExecutables": ["claude"], "excludeNames": [], "harnessPids": [12]});
        assert_eq!(groups(r, &procs), vec![(10, false), (14, true)]);
    }
    #[test]
    fn reads_itself() {
        let me = std::process::id() as i32;
        assert!(read(me).is_some());
        assert!(usage(me).unwrap().memory_b > 0);
    }
}
