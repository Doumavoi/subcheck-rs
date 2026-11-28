//! Which time shift (and framerate ratio) makes subtitle cues coincide with speech.

/// Resolution of the speech mask.
pub const BIN_MS: i64 = 10;
const MAX_OFFSET_MS: i64 = 60_000;
const STEP_MS: i64 = 20;
/// A second peak this close to the best one is the same peak.
const SAME_PEAK_MS: i64 = 3_000;
/// Usual PAL/NTSC/film mismatches. 1.0 comes first: it wins unless another one is clearly better.
const RATIOS: [f64; 7] = [
    1.0,
    25.0 / 23.976,
    23.976 / 25.0,
    24.0 / 23.976,
    23.976 / 24.0,
    25.0 / 24.0,
    24.0 / 25.0,
];
const RATIO_ADVANTAGE: f64 = 1.10;
const MIN_CUES: usize = 15;

/// One analysed stretch of audio: a "someone is talking" value per bin, kept as running sums.
pub struct Window {
    start_ms: i64,
    prefix: Vec<f64>,
    variance: f64,
}

impl Window {
    pub fn new(start_ms: i64, speech: &[f32]) -> Self {
        let mut prefix = Vec::with_capacity(speech.len() + 1);
        let (mut sum, mut squares) = (0.0, 0.0);
        prefix.push(0.0);
        for &s in speech {
            sum += f64::from(s);
            squares += f64::from(s) * f64::from(s);
            prefix.push(sum);
        }
        let n = speech.len().max(1) as f64;
        let variance = squares / n - (sum / n) * (sum / n);
        Self {
            start_ms,
            prefix,
            variance,
        }
    }

    fn bins(&self) -> i64 {
        self.prefix.len() as i64 - 1
    }

    /// Pearson correlation between the speech mask and the shifted cue mask, plus cues inside.
    fn score(&self, cues: &[(i64, i64)], ratio: f64, offset_ms: i64) -> (f64, usize) {
        let n = self.bins();
        let (mut hit, mut len, mut inside) = (0.0, 0i64, 0usize);
        for &(start, end) in cues {
            let at = |t: i64| {
                (((t as f64 * ratio) as i64 + offset_ms - self.start_ms) / BIN_MS).clamp(0, n)
            };
            let (a, b) = (at(start), at(end));
            if b > a {
                hit += self.prefix[b as usize] - self.prefix[a as usize];
                len += b - a;
                inside += 1;
            }
        }
        let p = self.prefix[n as usize] / n as f64;
        let q = len as f64 / n as f64;
        if self.variance <= 1e-9 || q <= 0.0 || q >= 1.0 {
            return (0.0, inside);
        }
        let cov = hit / n as f64 - p * q;
        (cov / (self.variance * q * (1.0 - q)).sqrt(), inside)
    }
}

#[derive(Debug)]
pub struct Fit {
    /// Multiply subtitle times by this, then add `offset_ms`, to be in sync.
    pub ratio: f64,
    pub offset_ms: i64,
    pub score: f64,
    /// Best score of a clearly different offset: close to `score` means an ambiguous result.
    pub runner_up: f64,
    /// Best offset of each window taken alone (`None`: too few cues there).
    pub windows: Vec<Option<i64>>,
}

fn offsets() -> impl Iterator<Item = i64> {
    (-MAX_OFFSET_MS / STEP_MS..=MAX_OFFSET_MS / STEP_MS).map(|i| i * STEP_MS)
}

fn best_offset(scores: &[(i64, f64)]) -> (i64, f64) {
    scores
        .iter()
        .copied()
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .unwrap_or((0, 0.0))
}

/// Calibrated on real films and cartoons: wrong-episode subtitles stayed above 0.65.
const MAX_RUNNER_UP: f64 = 0.65;
/// Windows this close to the global offset agree with it.
const AGREE_MS: i64 = 600;
/// Controls with correct subtitles measured up to 0.4 s of bias.
const SHIFTED_MS: i64 = 1_000;
/// Rewriting a file asks for more than reporting it. Wrong pairs with two agreeing windows never
/// got below 0.68.
const FIX_MAX_RUNNER_UP: f64 = 0.5;
/// Audio alone: against embedded tracks, plain shifts this large were right, small ones and
/// framerate ratios sometimes were not (a file in sync would have ended 5 s late).
const UNCHECKED_MIN_MS: i64 = 5_000;
const FIXED_MS: i64 = 500;
/// A re-timed cue starting this close to an embedded one is taken to be the same line.
const NEAR_MS: i64 = 300;
const NEAR_STEP_MS: i64 = 100;
const MIN_REFERENCE_CUES: usize = 12;
/// Cues this close to the edge of a stretch may have their partner outside it.
const EDGE_MS: i64 = 5_000;

#[derive(Debug, PartialEq)]
pub enum Verdict {
    Ok,
    Shifted,
    /// Too much music, or subtitles of something else.
    Unknown,
}

impl Fit {
    fn agreeing(&self) -> usize {
        self.windows
            .iter()
            .flatten()
            .filter(|w| (*w - self.offset_ms).abs() <= AGREE_MS)
            .count()
    }

    /// Sure enough to rewrite the file with nothing but the audio to go by.
    pub fn safe_without_reference(&self) -> bool {
        self.verdict() == Verdict::Shifted
            && self.ratio == 1.0
            && self.offset_ms.abs() >= UNCHECKED_MIN_MS
            && self.runner_up <= self.score * FIX_MAX_RUNNER_UP
            && self.agreeing() == self.windows.iter().flatten().count()
    }

    pub fn in_sync(&self) -> bool {
        self.verdict() == Verdict::Ok && self.offset_ms.abs() <= FIXED_MS
    }

    pub fn verdict(&self) -> Verdict {
        if self.score <= 0.0 || self.runner_up > self.score * MAX_RUNNER_UP || self.agreeing() < 2 {
            Verdict::Unknown
        } else if self.offset_ms.abs() >= SHIFTED_MS || self.ratio != 1.0 {
            Verdict::Shifted
        } else {
            Verdict::Ok
        }
    }
}

/// Shift to add to `starts` so that most of them meet one of the `reference` starts (sorted).
fn residual(starts: &[i64], reference: &[i64]) -> i64 {
    let met = |d: i64| {
        starts
            .iter()
            .filter(|&&t| {
                let i = reference.partition_point(|&r| r < t + d - NEAR_MS);
                reference.get(i).is_some_and(|&r| r <= t + d + NEAR_MS)
            })
            .count()
    };
    let steps = MAX_OFFSET_MS / NEAR_STEP_MS;
    (-steps..=steps)
        .map(|i| i * NEAR_STEP_MS)
        .max_by_key(|&d| (met(d), -d.abs()))
        .unwrap_or(0)
}

/// May the re-timed `cues` be written? A video with its own text track (`embedded` cue starts,
/// sorted) must agree in every stretch; otherwise only an unambiguous, large, plain shift passes.
pub fn confirm(
    fit: &Fit,
    windows: &[Window],
    cues: &[(i64, i64)],
    spans: &[(i64, i64)],
    embedded: Option<&[i64]>,
) -> Result<(), &'static str> {
    let Some(embedded) = embedded else {
        if !fit.safe_without_reference() {
            return Err("no embedded track, and not a clear plain shift of 5 s or more");
        }
        return match align(windows, cues) {
            Some(after) if after.in_sync() => Ok(()),
            _ => Err("corrected timings do not check out"),
        };
    };
    let mut judged = 0;
    for &(from, to) in spans {
        let starts: Vec<i64> = cues
            .iter()
            .map(|c| c.0)
            .filter(|&t| t >= from + EDGE_MS && t < to - EDGE_MS)
            .collect();
        let there: Vec<i64> = embedded
            .iter()
            .copied()
            .filter(|&t| t >= from && t < to)
            .collect();
        if starts.len() < MIN_REFERENCE_CUES || there.len() < MIN_REFERENCE_CUES {
            continue;
        }
        if residual(&starts, &there).abs() > SHIFTED_MS {
            return Err("the embedded track disagrees");
        }
        judged += 1;
    }
    if judged < 2 {
        return Err("embedded track too sparse to confirm");
    }
    Ok(())
}

/// A ratio with its score at every offset.
type Curve = (f64, Vec<(i64, f64)>);

/// `None` when there is not enough dialogue to say anything.
pub fn align(windows: &[Window], cues: &[(i64, i64)]) -> Option<Fit> {
    let enough: usize = windows.iter().map(|w| w.score(cues, 1.0, 0).1).sum();
    if windows.is_empty() || enough < MIN_CUES {
        return None;
    }
    let mut chosen: Option<(Curve, f64)> = None;
    for ratio in RATIOS {
        let scores: Vec<(i64, f64)> = offsets()
            .map(|d| {
                let total: f64 = windows.iter().map(|w| w.score(cues, ratio, d).0).sum();
                (d, total / windows.len() as f64)
            })
            .collect();
        let top = best_offset(&scores).1;
        if chosen
            .as_ref()
            .is_none_or(|(_, s)| top > s * RATIO_ADVANTAGE)
        {
            chosen = Some(((ratio, scores), top));
        }
    }
    let ((ratio, scores), _) = chosen?;
    let (offset_ms, score) = best_offset(&scores);
    let runner_up = scores
        .iter()
        .filter(|(d, _)| (d - offset_ms).abs() > SAME_PEAK_MS)
        .map(|s| s.1)
        .fold(0.0, f64::max);
    let per_window = windows
        .iter()
        .map(|w| {
            if w.score(cues, ratio, offset_ms).1 < MIN_CUES / 3 {
                return None;
            }
            let own: Vec<(i64, f64)> = offsets().map(|d| (d, w.score(cues, ratio, d).0)).collect();
            Some(best_offset(&own).0)
        })
        .collect();
    Some(Fit {
        ratio,
        offset_ms,
        score,
        runner_up,
        windows: per_window,
    })
}

fn timestamp(raw: &str) -> Option<i64> {
    let raw = raw.split_whitespace().next()?;
    let (hms, ms) = raw.split_once([',', '.'])?;
    let mut total = 0i64;
    for part in hms.split(':') {
        total = total * 60 + part.parse::<i64>().ok()?;
    }
    Some(total * 1000 + ms.parse::<i64>().ok()?)
}

fn stamp(ms: i64, separator: char) -> String {
    format!(
        "{:02}:{:02}:{:02}{separator}{:03}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1_000 % 60,
        ms % 1_000
    )
}

/// Where the first timestamp at or after `from` sits in `line`, its value and its separator.
fn find_stamp(line: &[u8], from: usize) -> Option<(usize, usize, i64, char)> {
    let start = from + line.get(from..)?.iter().position(u8::is_ascii_digit)?;
    let end = line[start..]
        .iter()
        .position(|b| !(b.is_ascii_digit() || b":,.".contains(b)))
        .map_or(line.len(), |n| start + n);
    let text = std::str::from_utf8(&line[start..end]).ok()?;
    let separator = if text.contains(',') { ',' } else { '.' };
    let value = timestamp(text).filter(|_| text.contains(':'))?;
    Some((start, end, value, separator))
}

/// `None` when the line is not a timing line.
fn retime_line(line: &[u8], ratio: f64, offset_ms: i64) -> Option<Vec<u8>> {
    let arrow = line.windows(3).position(|w| w == b"-->")?;
    let from = find_stamp(&line[..arrow], 0)?;
    let to = find_stamp(line, arrow + 3)?;
    let moved = |t: i64| ((t as f64 * ratio) as i64 + offset_ms).max(0);
    let mut out = line[..from.0].to_vec();
    out.extend(stamp(moved(from.2), from.3).bytes());
    out.extend_from_slice(&line[from.1..to.0]);
    out.extend(stamp(moved(to.2), to.3).bytes());
    out.extend_from_slice(&line[to.1..]);
    Some(out)
}

/// The same file with every timing moved to `t * ratio + offset_ms`; other bytes are kept as they
/// are, whatever the encoding.
/// shortcut: UTF-16 files are only reported, add decoding if one ever needs fixing.
pub fn retime(raw: &[u8], ratio: f64, offset_ms: i64) -> Option<Vec<u8>> {
    if raw.starts_with(&[0xFF, 0xFE]) || raw.starts_with(&[0xFE, 0xFF]) {
        return None;
    }
    let mut out = Vec::with_capacity(raw.len());
    for line in raw.split_inclusive(|&b| b == b'\n') {
        match retime_line(line, ratio, offset_ms) {
            Some(new) => out.extend(new),
            None => out.extend_from_slice(line),
        }
    }
    Some(out)
}

/// Sound descriptions and song lines do not line up with speech.
fn is_dialogue(text: &str) -> bool {
    let mut clean = String::new();
    let mut depth = 0u32;
    for c in text.chars() {
        match c {
            '<' | '{' => depth += 1,
            '>' | '}' => depth = depth.saturating_sub(1),
            _ if depth == 0 => clean.push(c),
            _ => {}
        }
    }
    let t = clean.trim();
    !(t.is_empty()
        || t.starts_with('♪')
        || (t.starts_with('[') && t.ends_with(']'))
        || (t.starts_with('(') && t.ends_with(')')))
}

/// `(start_ms, end_ms)` of every spoken cue. Providers ship mixed encodings: only digits matter here.
pub fn parse_srt(raw: &[u8]) -> Vec<(i64, i64)> {
    let text = match raw {
        [0xFF, 0xFE, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, u16::from_be_bytes),
        _ => String::from_utf8_lossy(raw).into_owned(),
    };
    let mut lines = text.lines();
    let mut cues = Vec::new();
    while let Some(line) = lines.next() {
        let Some((from, to)) = line.split_once("-->") else {
            continue;
        };
        let body: Vec<&str> = lines
            .by_ref()
            .take_while(|l| !l.trim().is_empty())
            .collect();
        if let (Some(start), Some(end)) = (timestamp(from), timestamp(to))
            && end > start
            && is_dialogue(&body.join(" "))
        {
            cues.push((start, end));
        }
    }
    cues
}

fn utf16(bytes: &[u8], read: fn([u8; 2]) -> u16) -> String {
    let (pairs, _) = bytes.as_chunks::<2>();
    let units: Vec<u16> = pairs.iter().map(|&c| read(c)).collect();
    String::from_utf16_lossy(&units)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Irregular dialogue, so that only one shift can match.
    fn dialogue() -> Vec<(i64, i64)> {
        let mut t = 2_000;
        (0..80)
            .map(|i: i64| {
                let start = t;
                let end = start + 900 + (i * 373) % 2_100;
                t = end + 300 + (i * 911) % 4_700;
                (start, end)
            })
            .collect()
    }

    fn speech_for(cues: &[(i64, i64)], start_ms: i64, len_ms: i64) -> Window {
        let mask: Vec<f32> = (0..len_ms / BIN_MS)
            .map(|i| {
                let t = start_ms + i * BIN_MS;
                f32::from(u8::from(cues.iter().any(|&(s, e)| t >= s && t < e)))
            })
            .collect();
        Window::new(start_ms, &mask)
    }

    #[test]
    fn recovers_a_shift() {
        let spoken = dialogue();
        let late: Vec<_> = spoken
            .iter()
            .map(|&(s, e)| (s + 5_000, e + 5_000))
            .collect();
        let fit = align(&[speech_for(&spoken, 60_000, 120_000)], &late).unwrap();
        assert_eq!((fit.ratio, fit.offset_ms), (1.0, -5_000));
        assert!(fit.runner_up < fit.score / 2.0);
    }

    #[test]
    fn recovers_a_framerate_mismatch() {
        let spoken = dialogue();
        let ratio = 25.0 / 23.976;
        let slow: Vec<_> = spoken
            .iter()
            .map(|&(s, e)| ((s as f64 / ratio) as i64, (e as f64 / ratio) as i64))
            .collect();
        let windows = [
            speech_for(&spoken, 0, 90_000),
            speech_for(&spoken, 200_000, 90_000),
        ];
        let fit = align(&windows, &slow).unwrap();
        assert!((fit.ratio - ratio).abs() < 1e-9, "{fit:?}");
        assert!(fit.offset_ms.abs() <= 40, "{fit:?}");
    }

    #[test]
    fn verdicts_separate_right_shifted_and_wrong_subtitles() {
        let spoken = dialogue();
        let windows: Vec<Window> = [0, 100_000, 200_000]
            .into_iter()
            .map(|start| speech_for(&spoken, start, 60_000))
            .collect();
        let shifted = |by: i64| -> Vec<(i64, i64)> {
            spoken.iter().map(|&(s, e)| (s + by, e + by)).collect()
        };
        let verdict = |cues: &[(i64, i64)]| align(&windows, cues).unwrap().verdict();
        assert_eq!(verdict(&shifted(300)), Verdict::Ok);
        assert_eq!(verdict(&shifted(-4_000)), Verdict::Shifted);
        // Another episode: same rhythm statistics, unrelated timings.
        let mut t = 500;
        let other: Vec<(i64, i64)> = (0..80)
            .map(|i: i64| {
                let start = t;
                let end = start + 700 + (i * 1_291) % 2_300;
                t = end + 200 + (i * 2_203) % 5_100;
                (start, end)
            })
            .collect();
        assert_eq!(verdict(&other), Verdict::Unknown);
    }

    /// Re-tune on real audio: `SUBCHECK_SAMPLES=<dir>` with `<video>/sub.srt` and
    /// `<video>/<start seconds>.pcm` (mono 8 kHz s16le), then `cargo test -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs local samples, which are not committed"]
    fn calibration() {
        let root = std::env::var("SUBCHECK_SAMPLES").expect("SUBCHECK_SAMPLES");
        let mut dirs: Vec<_> = std::fs::read_dir(root).unwrap().flatten().collect();
        dirs.sort_by_key(|d| d.file_name());
        for dir in dirs {
            let mut windows = Vec::new();
            for file in std::fs::read_dir(dir.path()).unwrap().flatten() {
                let path = file.path();
                if path.extension().is_some_and(|e| e == "pcm") {
                    let start: i64 = path.file_stem().unwrap().to_str().unwrap().parse().unwrap();
                    let mask = crate::speech(&std::fs::read(&path).unwrap());
                    windows.push(Window::new(start * 1000, &mask));
                }
            }
            let cues = parse_srt(&std::fs::read(dir.path().join("sub.srt")).unwrap());
            let fit = align(&windows, &cues);
            println!(
                "{:?} {:?} {fit:?}",
                dir.file_name(),
                fit.as_ref().map(Fit::verdict)
            );
        }
    }

    #[test]
    fn retiming_a_shifted_file_puts_it_back_in_sync() {
        let spoken = dialogue();
        let srt: Vec<u8> = spoken
            .iter()
            .flat_map(|&(s, e)| {
                let times = format!(
                    "1\r\n{} --> {}\r\n",
                    stamp(s + 6_000, ','),
                    stamp(e + 6_000, ',')
                );
                [times.as_bytes(), b"\xe9t\xe9\r\n\r\n"].concat()
            })
            .collect();
        let windows: Vec<Window> = [0, 100_000, 200_000]
            .into_iter()
            .map(|start| speech_for(&spoken, start, 60_000))
            .collect();
        let fit = align(&windows, &parse_srt(&srt)).unwrap();
        assert!(fit.safe_without_reference(), "{fit:?}");
        let fixed = retime(&srt, fit.ratio, fit.offset_ms).unwrap();
        assert!(align(&windows, &parse_srt(&fixed)).unwrap().in_sync());
        assert_eq!(parse_srt(&fixed), spoken);
        assert_eq!(fixed.len(), srt.len());
        assert_eq!(
            fixed.iter().filter(|&&b| b == 0xE9).count(),
            2 * spoken.len()
        );
    }

    #[test]
    fn retime_keeps_the_layout_and_never_goes_negative() {
        let srt = b"\xef\xbb\xbf1\n00:00:01.000 --> 00:00:03.000 X1:5\n<i>a --> b</i>\n";
        let expected = b"\xef\xbb\xbf1\n00:00:00.000 --> 00:00:01.000 X1:5\n<i>a --> b</i>\n";
        assert_eq!(retime(srt, 1.0, -2_000).unwrap(), expected.to_vec());
        assert_eq!(retime(&[0xFF, 0xFE, b'1', 0], 1.0, 0), None);
    }

    #[test]
    fn the_embedded_track_has_the_last_word() {
        let spoken = dialogue();
        let spans = [(0, 100_000), (100_000, 200_000), (200_000, 300_000)];
        let embedded: Vec<i64> = spoken.iter().map(|c| c.0).collect();
        let by = |ms: i64| -> Vec<(i64, i64)> {
            spoken.iter().map(|&(s, e)| (s + ms, e + ms)).collect()
        };
        let nothing_heard = Fit {
            ratio: 1.001,
            offset_ms: 200,
            score: 1.0,
            runner_up: 0.9,
            windows: vec![],
        };
        let check = |cues: &[(i64, i64)], embedded: Option<&[i64]>| {
            confirm(&nothing_heard, &[], cues, &spans, embedded)
        };
        assert_eq!(check(&by(500), Some(&embedded)), Ok(()));
        let off = Err("the embedded track disagrees");
        assert_eq!(check(&by(2_000), Some(&embedded)), off);
        let sparse = Err("embedded track too sparse to confirm");
        assert_eq!(check(&by(0), Some(&embedded[..5])), sparse);
        assert!(check(&by(0), None).is_err());
    }

    #[test]
    fn without_a_reference_only_large_plain_shifts_are_fixed() {
        let fit = |offset_ms: i64, ratio: f64, runner_up: f64, third: i64| Fit {
            ratio,
            offset_ms,
            score: 1.0,
            runner_up,
            windows: vec![Some(offset_ms), Some(offset_ms), Some(third)],
        };
        assert!(fit(5_000, 1.0, 0.3, 5_100).safe_without_reference());
        assert!(!fit(9_000, 0.96, 0.3, 9_000).safe_without_reference());
        assert!(!fit(4_000, 1.0, 0.3, 4_000).safe_without_reference());
        assert!(!fit(5_000, 1.0, 0.6, 5_000).safe_without_reference());
        assert!(!fit(5_000, 1.0, 0.3, -30_000).safe_without_reference());
    }

    #[test]
    fn parses_cues_and_skips_sound_descriptions() {
        let srt = b"1\r\n00:00:01,500 --> 00:00:03,000\r\n<i>Salut</i>\r\n\r\n2\r\n00:00:04,000 --> 00:00:05,000\r\n[musique]\r\n\r\n3\r\n01:02:03.004 --> 01:02:04.000 X1:10\r\n\xe9t\xe9\r\n";
        assert_eq!(parse_srt(srt), vec![(1_500, 3_000), (3_723_004, 3_724_000)]);
    }
}
