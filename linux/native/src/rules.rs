//! The pure rules of bench/native (Swift), ported one for one: ProbeMatcher, EchoReadiness, TextMatcher, LagRule,
//! SettledFinder, FrameGaps, IdleRule, Stats, ColumnSignature. No X11 and no clock in here.
use std::collections::HashSet;

pub fn normalize(text: &str) -> Vec<char> {
    text.to_lowercase().replace('\u{2022}', "e").chars().filter(|c| c.is_alphanumeric()).collect()
}

fn contains(text: &[char], needle: &[char]) -> bool {
    !needle.is_empty() && text.len() >= needle.len() && text.windows(needle.len()).any(|w| w == needle)
}

type Run = (char, char);

fn probe_runs(probe: &[char]) -> HashSet<Run> {
    let doubled: Vec<char> = probe.iter().chain(probe).copied().collect();
    doubled.windows(2).map(|w| (w[0], w[1])).collect()
}

/// Ready (TESTS.md 1.3): a probe run that was typed, was not in the baseline, and now shows.
pub struct EchoReadiness {
    runs: HashSet<Run>,
    baseline: HashSet<Run>,
    saw_frame: bool,
    last_typed: Option<char>,
    typed_runs: HashSet<Run>,
    absent: Option<Vec<char>>,
    region_marker: Option<Vec<char>>,
    region_also: Option<Vec<char>>,
}

pub fn marker_edits(marker: &[char]) -> usize {
    (marker.len() / 7).max(1)
}

impl EchoReadiness {
    pub fn new(probe: &str, absent: Option<&str>, has_region: bool, also: Option<&str>) -> Self {
        let text = absent.map(normalize).filter(|t| !t.is_empty());
        let also = also.map(normalize).filter(|t| !t.is_empty());
        EchoReadiness {
            runs: probe_runs(&normalize(probe)),
            baseline: HashSet::new(),
            saw_frame: false,
            last_typed: None,
            typed_runs: HashSet::new(),
            absent: if has_region { None } else { text.clone() },
            region_marker: if has_region { text } else { None },
            region_also: if has_region { also } else { None },
        }
    }
    fn runs_in(&self, lines: &[String]) -> HashSet<Run> {
        let mut found = HashSet::new();
        for line in lines {
            for w in normalize(line).windows(2) {
                if self.runs.contains(&(w[0], w[1])) {
                    found.insert((w[0], w[1]));
                }
            }
        }
        found
    }
    pub fn region_marker_shown(&self, lines: &[String]) -> bool {
        let Some(marker) = &self.region_marker else { return false };
        let text = normalize(&lines.join(" "));
        nearly_contains(&text, marker, marker_edits(marker))
            || self.region_also.as_ref().is_some_and(|also| nearly_contains(&text, also, marker_edits(also)))
    }
    pub fn absent_still_shown(&self, lines: &[String]) -> bool {
        self.absent.as_ref().is_some_and(|a| contains(&normalize(&lines.join(" ")), a))
    }
    pub fn echoes(&self, lines: &[String]) -> bool {
        self.saw_frame
            && !self.absent_still_shown(lines)
            && self.runs_in(lines).difference(&self.baseline).any(|r| self.typed_runs.contains(r))
    }
    pub fn absorb(&mut self, lines: &[String]) {
        let found = self.runs_in(lines);
        self.baseline.extend(found);
        self.saw_frame = true;
    }
    pub fn typed(&mut self, c: char) {
        let Some(&next) = normalize(&c.to_string()).first() else { return };
        if let Some(last) = self.last_typed {
            self.typed_runs.insert((last, next));
        }
        self.last_typed = Some(next);
    }
    pub fn is_ready(&mut self, lines: &[String], absent_lines: Option<&[String]>) -> bool {
        if !self.saw_frame {
            self.absorb(lines);
            return false;
        }
        if !self.echoes(lines) {
            return false;
        }
        if self.region_marker.is_none() {
            return true;
        }
        absent_lines.is_some_and(|l| !self.region_marker_shown(l))
    }
}

/// Sellers: some stretch of `text` is within `max_edits` edits of `pattern`.
pub fn nearly_contains(text: &[char], pattern: &[char], max_edits: usize) -> bool {
    if pattern.is_empty() {
        return false;
    }
    let n = pattern.len();
    let mut previous: Vec<usize> = (0..=n).collect();
    if previous[n] <= max_edits {
        return true;
    }
    for &letter in text {
        let mut current = vec![0; n + 1];
        for j in 1..=n {
            let swap = previous[j - 1] + usize::from(pattern[j - 1] != letter);
            current[j] = swap.min(previous[j] + 1).min(current[j - 1] + 1);
        }
        if current[n] <= max_edits {
            return true;
        }
        previous = current;
    }
    false
}

pub fn first_needle<'a>(lines: &[String], needles: &'a [String], max_substitutions: usize) -> Option<&'a String> {
    needles.iter().find(|needle| {
        let target = normalize(needle);
        !target.is_empty()
            && lines.iter().any(|line| {
                let text = normalize(line);
                contains(&text, &target)
                    || (max_substitutions > 0
                        && text.len() >= target.len()
                        && text.windows(target.len()).any(|w| {
                            w.iter().zip(&target).filter(|(a, b)| a != b).count() <= max_substitutions
                        }))
            })
    })
}

pub fn first_nearly<'a>(lines: &[String], needles: &'a [String]) -> Option<&'a String> {
    let text = normalize(&lines.join(" "));
    needles.iter().find(|needle| {
        let p = normalize(needle);
        nearly_contains(&text, &p, marker_edits(&p))
    })
}

pub const MISS_NS: u64 = 2_000_000_000;
pub const RECENT_WINDOW_NS: u64 = 1_200_000_000;

fn occurrences(needle: &[char], text: &[char]) -> usize {
    if needle.is_empty() || text.len() < needle.len() {
        return 0;
    }
    text.windows(needle.len()).filter(|w| *w == needle).count()
}

pub fn text_echoed(frame: &[char], baseline: &[char], typed: &str) -> bool {
    if frame.len() > baseline.len() {
        return true;
    }
    let typed = normalize(typed);
    if typed.len() < 2 {
        return false;
    }
    let pair = &typed[typed.len() - 2..];
    occurrences(pair, frame) > occurrences(pair, baseline)
}

pub fn changed_columns(a: &[u32], b: &[u32]) -> usize {
    if a.len() != b.len() {
        return a.len().max(b.len());
    }
    a.iter().zip(b).filter(|(x, y)| x != y).count()
}

pub fn pixel_echoed(frame: &[u32], recent: &[&[u32]], min_columns: usize) -> bool {
    !recent.is_empty() && recent.iter().all(|r| changed_columns(frame, r) >= min_columns)
}

pub fn min_columns(scale: f64) -> usize {
    ((3.0 * scale).round() as usize).max(2)
}

pub fn probe_latency(post_ns: u64, echo_ns: Option<u64>) -> Option<f64> {
    let echo = echo_ns?;
    if echo > post_ns + MISS_NS {
        return None;
    }
    Some(echo.saturating_sub(post_ns) as f64 / 1e6)
}

/// Luma quantized to 32 levels, FNV-1a down each column of a BGRX image.
pub fn column_signature(pixels: &[u8], width: usize) -> Vec<u32> {
    let mut hashes = vec![2_166_136_261u32; width];
    for row in pixels.chunks_exact(width * 4) {
        for (hash, p) in hashes.iter_mut().zip(row.chunks_exact(4)) {
            let luma = (p[2] as u32 * 77 + p[1] as u32 * 150 + p[0] as u32 * 29) >> 11;
            *hash = (*hash ^ luma).wrapping_mul(16_777_619);
        }
    }
    hashes
}

/// `samples`: (time, dirty rects outside the masks).
pub fn first_settled(samples: &[(u64, usize)], t0: u64, cap_ns: u64, quiet_ns: u64) -> Option<u64> {
    let limit = t0 + cap_ns;
    let mut sorted: Vec<_> = samples.iter().copied().filter(|s| s.0 >= t0 && s.0 <= limit).collect();
    sorted.sort_by_key(|s| s.0);
    if sorted.last()?.0 < t0 + quiet_ns {
        return None;
    }
    for (i, s) in sorted.iter().enumerate() {
        if s.1 > 0 {
            continue;
        }
        let quiet_end = s.0 + quiet_ns;
        if quiet_end > limit {
            return None;
        }
        if !sorted[i + 1..].iter().take_while(|c| c.0 <= quiet_end).any(|c| c.1 > 0) {
            return Some(s.0);
        }
    }
    None
}

/// (gaps over 33 ms, longest gap in ms)
pub fn frame_gaps(times: &[u64], t0: u64, t_end: u64) -> (usize, f64) {
    if t_end < t0 {
        return (0, 0.0);
    }
    let mut all: Vec<u64> = times.iter().copied().filter(|t| *t > t0 && *t <= t_end).collect();
    all.sort_unstable();
    all.insert(0, t0);
    all.push(t_end);
    let gaps: Vec<u64> = all.windows(2).map(|w| w[1] - w[0]).collect();
    (gaps.iter().filter(|g| **g > 33_000_000).count(), *gaps.iter().max().unwrap_or(&0) as f64 / 1e6)
}

/// Quiet when every interval in the last `quiet_ns` is under `threshold`, and the samples cover that whole window.
pub fn is_quiet(samples: &[(u64, f64)], threshold: f64, quiet_ns: u64) -> bool {
    let (Some(first), Some(last)) = (samples.first(), samples.last()) else { return false };
    if last.0 - first.0 < quiet_ns {
        return false;
    }
    samples.iter().filter(|s| s.0 >= last.0 - quiet_ns).all(|s| s.1 < threshold)
}

pub fn median(values: &[i64]) -> i64 {
    if values.is_empty() {
        return 0;
    }
    let mut v = values.to_vec();
    v.sort_unstable();
    let m = v.len() / 2;
    if v.len() % 2 == 1 { v[m] } else { (v[m - 1] + v[m]) / 2 }
}

/// Nearest-rank percentile.
pub fn percentile<T: Copy + PartialOrd + Default>(values: &[T], fraction: f64) -> T {
    if values.is_empty() {
        return T::default();
    }
    let mut v = values.to_vec();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let rank = (fraction.clamp(0.0, 1.0) * v.len() as f64).ceil() as usize;
    v[rank.saturating_sub(1).min(v.len() - 1)]
}

#[cfg(test)]
mod tests {
    use super::*;
    fn l(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| x.to_string()).collect()
    }
    const MS: u64 = 1_000_000;

    #[test]
    fn ready_needs_a_typed_run_that_is_new() {
        let mut r = EchoReadiness::new("ademarkqz", None, false, None);
        assert!(!r.is_ready(&l(&["ad"]), None), "the first frame is the starting state");
        r.typed('a');
        r.typed('d');
        assert!(!r.is_ready(&l(&["ad"]), None), "a run of the baseline never counts");
        r.typed('e');
        assert!(!r.is_ready(&l(&["m a r"]), None), "a run that was not typed never counts");
        assert!(r.is_ready(&l(&["ade"]), None));
        assert!(!EchoReadiness::new("ad", None, false, None).echoes(&l(&["ad"])));
    }
    #[test]
    fn runs_do_not_cross_lines_and_a_bullet_is_an_e() {
        let mut r = EchoReadiness::new("ademarkqz", None, false, None);
        r.absorb(&[]);
        r.typed('d');
        r.typed('e');
        assert!(!r.is_ready(&l(&["d", "e"]), None));
        assert!(r.is_ready(&l(&["d\u{2022}"]), None));
    }
    #[test]
    fn a_marker_in_its_region_holds_ready_back() {
        let mut r = EchoReadiness::new("ademarkqz", Some("unchanged"), true, Some("repository is unchanged"));
        r.absorb(&[]);
        r.typed('a');
        r.typed('d');
        let echo = l(&["ad"]);
        assert!(!r.is_ready(&echo, None), "a region that was not read proves nothing");
        assert!(!r.is_ready(&echo, Some(&l(&["the repository is unch&nged"]))));
        assert!(r.is_ready(&echo, Some(&l(&["New thread"]))));
    }
    #[test]
    fn text_matching() {
        let n = l(&["LEDGERMARK"]);
        assert!(first_needle(&l(&["x ledger mark 4"]), &n, 0).is_some());
        assert!(first_needle(&l(&["LEDGEPNARK"]), &n, 0).is_none());
        assert!(first_needle(&l(&["LEDGEPNARK"]), &n, 2).is_some());
        assert!(first_nearly(&l(&["LEDG", "RMARK"]), &n).is_some());
        assert!(first_nearly(&l(&["threaded"]), &l(&["THREAD-END-OF-LOG"])).is_none());
    }
    #[test]
    fn lag_ignores_a_blinking_caret() {
        let (off, on, glyph) = (vec![0u32; 20], { let mut v = vec![0; 20]; v[3] = 1; v[4] = 1; v[5] = 1; v }, { let mut v = vec![0; 20]; for x in 6..12 { v[x] = 9 } v });
        assert!(!pixel_echoed(&on, &[&off, &on], 3));
        assert!(pixel_echoed(&glyph, &[&off, &on], 3));
        assert!(!pixel_echoed(&glyph, &[], 3));
        assert_eq!((min_columns(1.0), min_columns(2.0), min_columns(0.1)), (3, 6, 2));
        assert_eq!(probe_latency(0, Some(5 * MS)), Some(5.0));
        assert_eq!(probe_latency(0, Some(MISS_NS + 1)), None);
        assert!(text_echoed(&normalize("ade"), &normalize("adl"), "ade"));
    }
    #[test]
    fn settling() {
        let q = 1000 * MS;
        assert_eq!(first_settled(&[(0, 1), (100 * MS, 0), (1200 * MS, 0)], 0, 5 * q, q), Some(100 * MS));
        assert_eq!(first_settled(&[(0, 1), (100 * MS, 0), (600 * MS, 1), (700 * MS, 0), (1800 * MS, 0)], 0, 5 * q, q), Some(700 * MS));
        assert_eq!(first_settled(&[(0, 0), (500 * MS, 0)], 0, 5 * q, q), None);
        assert_eq!(first_settled(&[], 0, 5 * q, q), None);
    }
    #[test]
    fn gaps() {
        assert_eq!(frame_gaps(&[], 0, 100 * MS), (1, 100.0));
        assert_eq!(frame_gaps(&[33 * MS, 66 * MS], 0, 99 * MS), (0, 33.0));
        assert_eq!(frame_gaps(&[10 * MS, 60 * MS, 500 * MS], 0, 70 * MS), (1, 50.0));
    }
    #[test]
    fn stats_and_quiet() {
        assert_eq!(median(&[4, 1, 3, 2]), 2);
        assert_eq!(percentile(&[1.0, 2.0, 3.0, 4.0], 0.95), 4.0);
        assert_eq!(percentile(&[1i64, 2, 3, 4], 0.5), 2);
        assert!(!is_quiet(&[(0, 0.0), (200 * MS, 0.0)], 0.1, 300 * MS));
        assert!(is_quiet(&[(0, 9.0), (100 * MS, 0.0), (400 * MS, 0.0)], 0.1, 300 * MS));
    }
}
