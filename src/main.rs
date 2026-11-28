//! Checks that sidecar subtitles are in sync with the audio of their video, and fixes shifted
//! ones when asked to (`FIX=1`) and the correction can be trusted.
mod align;

use crate::align::{
    BIN_MS, Fit, Verdict, Window, align, align_to_track, confirm_by_audio, parse_srt, retime,
    same_text,
};
use anyhow::{Context, bail};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

const SAMPLE_RATE: usize = 8_000;
const SAMPLES_PER_BIN: usize = SAMPLE_RATE / 1000 * BIN_MS as usize;
/// Three stretches of audio instead of the whole file, to spare the disks.
const WINDOW_SECS: f64 = 240.0;
const POSITIONS: [f64; 3] = [0.2, 0.5, 0.8];

/// RBJ biquad, high-pass or low-pass.
fn biquad(x: &mut [f32], cutoff: f32, high: bool) {
    let w = std::f32::consts::TAU * cutoff / SAMPLE_RATE as f32;
    let (cos, alpha) = (w.cos(), w.sin() / std::f32::consts::SQRT_2);
    let b1 = if high { -(1.0 + cos) } else { 1.0 - cos };
    let b0 = b1.abs() / 2.0;
    let (a0, a1, a2) = (1.0 + alpha, -2.0 * cos, 1.0 - alpha);
    let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
    for v in x {
        let y = (b0 * *v + b1 * x1 + b0 * x2 - a1 * y1 - a2 * y2) / a0;
        (x2, x1, y2, y1) = (x1, *v, y1, y);
        *v = y;
    }
}

/// "Someone is talking" per bin, from mono 8 kHz s16le: loudness in the voice band minus its
/// 3 s average. Dialogue comes in bursts, a music bed does not; a classic voice detector
/// (WebRTC) took cartoon music for speech.
pub fn speech(pcm: &[u8]) -> Vec<f32> {
    let (samples, _) = pcm.as_chunks::<2>();
    let mut band: Vec<f32> = samples
        .iter()
        .map(|&c| f32::from(i16::from_le_bytes(c)))
        .collect();
    biquad(&mut band, 300.0, true);
    biquad(&mut band, 3000.0, false);
    let (bins, _) = band.as_chunks::<SAMPLES_PER_BIN>();
    let energy: Vec<f32> = bins
        .iter()
        .map(|f| (1.0 + (f.iter().map(|v| v * v).sum::<f32>() / f.len() as f32).sqrt()).ln())
        .collect();
    let half = 1_500 / BIN_MS as usize;
    (0..energy.len())
        .map(|i| {
            let around = &energy[i.saturating_sub(half)..(i + half + 1).min(energy.len())];
            energy[i] - around.iter().sum::<f32>() / around.len() as f32
        })
        .collect()
}

fn run(program: &str, command: &mut Command) -> anyhow::Result<Vec<u8>> {
    let out = command
        .output()
        .with_context(|| format!("cannot run {program}"))?;
    if !out.status.success() {
        bail!(
            "{program}: {}",
            String::from_utf8_lossy(&out.stderr)
                .trim()
                .replace('\n', " ")
        );
    }
    Ok(out.stdout)
}

fn duration_secs(video: &Path) -> anyhow::Result<f64> {
    let mut cmd = Command::new("ffprobe");
    cmd.args(["-v", "error", "-show_entries", "format=duration"])
        .args(["-of", "csv=p=0"])
        .arg(video);
    let out = run("ffprobe", &mut cmd)?;
    Ok(String::from_utf8_lossy(&out).trim().parse()?)
}

/// (from, to) in ms of the three stretches that are looked at.
fn stretches(total: f64) -> [(i64, i64); 3] {
    let length = WINDOW_SECS.min(total * 0.25).floor() as i64;
    POSITIONS.map(|position| {
        let start = (total * position - length as f64 / 2.0).max(0.0) as i64;
        (start * 1000, (start + length) * 1000)
    })
}

fn listen(video: &Path, spans: &[(i64, i64)]) -> anyhow::Result<Vec<Window>> {
    spans
        .iter()
        .map(|&(from, to)| {
            let mut cmd = Command::new("ffmpeg");
            cmd.args(["-v", "error", "-nostdin"])
                .args(["-ss", &(from / 1000).to_string()])
                .args(["-t", &((to - from) / 1000).to_string()])
                .arg("-i")
                .arg(video)
                .args(["-map", "0:a:0", "-vn", "-ac", "1"])
                .args(["-ar", &SAMPLE_RATE.to_string(), "-f", "s16le", "-"]);
            let pcm = run("ffmpeg", &mut cmd)?;
            Ok(Window::new(from, &speech(&pcm)))
        })
        .collect()
}

/// Stream index of the video's own subtitles to compare with: text, not forced, English first.
/// Reads `ffprobe -of compact=p=0` lines.
fn pick_track(streams: &str) -> Option<u32> {
    let mut first = None;
    for line in streams.lines() {
        let field = |key: &str| {
            line.split('|')
                .filter_map(|f| f.split_once('='))
                .find_map(|(k, v)| (k == key).then_some(v))
        };
        let text = matches!(field("codec_name"), Some("subrip" | "ass" | "mov_text"));
        if !text || field("disposition:forced") == Some("1") {
            continue;
        }
        let Some(index) = field("index").and_then(|i| i.parse().ok()) else {
            continue;
        };
        if field("tag:language") == Some("eng") {
            return Some(index);
        }
        first = first.or(Some(index));
    }
    first
}

/// Cue starts (ms, sorted) of that track inside the stretches; `None` without such a track.
fn embedded_starts(video: &Path, spans: &[(i64, i64)]) -> anyhow::Result<Option<Vec<i64>>> {
    let mut cmd = Command::new("ffprobe");
    cmd.args(["-v", "error", "-select_streams", "s", "-show_entries"])
        .arg("stream=index,codec_name:stream_disposition=forced:stream_tags=language")
        .args(["-of", "compact=p=0"])
        .arg(video);
    let Some(index) = pick_track(&String::from_utf8_lossy(&run("ffprobe", &mut cmd)?)) else {
        return Ok(None);
    };
    let intervals: Vec<String> = spans
        .iter()
        .map(|&(from, to)| format!("{}%+{}", from / 1000, (to - from) / 1000))
        .collect();
    let mut cmd = Command::new("ffprobe");
    cmd.args(["-v", "error", "-select_streams", &index.to_string()])
        .args(["-show_entries", "packet=pts_time", "-of", "csv=p=0"])
        .args(["-read_intervals", &intervals.join(",")])
        .arg(video);
    let out = run("ffprobe", &mut cmd)?;
    let mut starts: Vec<i64> = String::from_utf8_lossy(&out)
        .lines()
        .filter_map(|l| l.trim().trim_end_matches(',').parse::<f64>().ok())
        .map(|secs| (secs * 1000.0) as i64)
        .collect();
    starts.sort_unstable();
    starts.dedup();
    Ok(Some(starts))
}

/// `Movie.fr.srt`, `Movie.fr.sdh.srt`… but not forced tracks: too few lines to judge.
fn is_sidecar(name: &str, video_stem: &str, languages: &[String]) -> bool {
    let Some(rest) = name
        .strip_prefix(video_stem)
        .and_then(|r| r.strip_prefix('.'))
        .and_then(|r| r.strip_suffix(".srt"))
    else {
        return false;
    };
    let mut parts = rest.split('.');
    parts
        .next()
        .is_some_and(|lang| languages.iter().any(|l| l.eq_ignore_ascii_case(lang)))
        && parts.all(|p| !p.eq_ignore_ascii_case("forced"))
}

fn files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        eprintln!("cannot read {}", dir.display());
        return;
    };
    for entry in entries.flatten() {
        match entry.file_type() {
            Ok(t) if t.is_dir() => files_under(&entry.path(), out),
            Ok(t) if t.is_file() => out.push(entry.path()),
            _ => {}
        }
    }
}

/// Every video with its sidecars changed after `since`.
fn to_check(
    files: &[PathBuf],
    languages: &[String],
    since: SystemTime,
) -> Vec<(PathBuf, Vec<PathBuf>)> {
    let name = |p: &PathBuf| p.file_name().and_then(|n| n.to_str()).map(str::to_owned);
    let recent = |p: &PathBuf| {
        std::fs::metadata(p)
            .and_then(|m| m.modified())
            .is_ok_and(|m| m >= since)
    };
    files
        .iter()
        .filter(|f| {
            f.extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("mkv") || e.eq_ignore_ascii_case("mp4"))
        })
        .filter_map(|video| {
            let stem = video.file_stem()?.to_str()?;
            let subs: Vec<PathBuf> = files
                .iter()
                .filter(|f| f.parent() == video.parent())
                .filter(|f| name(f).is_some_and(|n| is_sidecar(&n, stem, languages)))
                .filter(|f| recent(f))
                .cloned()
                .collect();
            (!subs.is_empty()).then(|| (video.clone(), subs))
        })
        .collect()
}

fn backup_of(sub: &Path) -> PathBuf {
    sub.with_extension("srt.orig")
}

/// Whether the backup holds this very subtitle, as opposed to one that was replaced since (Bazarr
/// upgrades). Restoring a backup by copying it over the file therefore stays restored.
fn already_corrected(sub: &Path, raw: &[u8]) -> bool {
    let backup = backup_of(sub);
    backup.exists() && std::fs::read(backup).map_or(true, |old| same_text(&old, raw))
}

/// A backup of a subtitle that has since been replaced would restore the wrong one: it is moved to
/// `.srt.orig.old`. `true` when that happened.
fn retire_stale_backup(sub: &Path, raw: &[u8]) -> std::io::Result<bool> {
    let backup = backup_of(sub);
    match std::fs::read(&backup) {
        Ok(old) if !same_text(&old, raw) => {
            std::fs::rename(&backup, sub.with_extension("srt.orig.old"))?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

struct Correction {
    ratio: f64,
    offset_ms: i64,
    source: String,
    fixed: Vec<u8>,
}

/// What to write over a file the audio finds shifted, or why it is left alone. The video's own
/// subtitles, when present, give the correction, but they can be off the sound themselves: the
/// audio must not clearly disagree with the result. Without them the audio decides, under stricter
/// conditions.
fn plan(
    sub: &Path,
    raw: &[u8],
    fit: &Fit,
    windows: &[Window],
    spans: &[(i64, i64)],
    embedded: Option<&[i64]>,
) -> Result<Correction, &'static str> {
    const DISAGREE: &str = "the audio and the embedded track disagree";
    let (ratio, offset_ms, source) = match embedded {
        Some(embedded) => {
            let track = align_to_track(&parse_srt(raw), spans, embedded)
                .ok_or("the embedded track cannot tell")?;
            // The audio found the file shifted: a track that calls it fine contradicts it.
            if track.in_sync() {
                return Err(DISAGREE);
            }
            (track.ratio, track.offset_ms, "embedded track".to_owned())
        }
        None => {
            let peak = format!("audio, second peak {:.2}", fit.runner_up / fit.score);
            (fit.ratio, fit.offset_ms, peak)
        }
    };
    // One correction per subtitle: a second one would stack on the first.
    if already_corrected(sub, raw) {
        return Err("already corrected once");
    }
    let fixed = retime(raw, ratio, offset_ms).ok_or("UTF-16 file")?;
    let corrected = parse_srt(&fixed);
    if embedded.is_none() {
        confirm_by_audio(fit, windows, &corrected)?;
    } else if align(windows, &corrected).is_some_and(|a| a.verdict() == Verdict::Shifted) {
        return Err(DISAGREE);
    }
    Ok(Correction {
        ratio,
        offset_ms,
        source,
        fixed,
    })
}

/// Rewrites `sub` in place, keeping what it held next to it as `.srt.orig`.
fn rewrite(sub: &Path, raw: &[u8], fixed: &[u8]) -> anyhow::Result<()> {
    if std::fs::read(sub)? != raw {
        bail!("changed while it was being checked, left alone");
    }
    let backup = backup_of(sub);
    std::fs::copy(sub, &backup).context("backup")?;
    // In place, not by rename: on a union filesystem a new file could land on another disk.
    std::fs::write(sub, fixed).context("write")?;
    if std::fs::read(sub)? != fixed {
        bail!("read back differs, original kept in {}", backup.display());
    }
    Ok(())
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_owned())
}

fn list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

fn main() -> anyhow::Result<()> {
    let dirs = list(&env_or("MEDIA_DIRS", "/media/movies,/media/tv"));
    let languages = list(&env_or("LANGUAGES", "fr"));
    // 0: check everything. Otherwise only subtitles written in the last N days.
    let since_days: u64 = env_or("SINCE_DAYS", "0").parse().context("SINCE_DAYS")?;
    let max_files: usize = env_or("MAX_FILES", "0").parse().context("MAX_FILES")?;
    let apply = matches!(env_or("FIX", "0").as_str(), "1" | "true");
    let since = match since_days {
        0 => SystemTime::UNIX_EPOCH,
        days => SystemTime::now() - Duration::from_secs(days * 86_400),
    };

    let mut files = Vec::new();
    for dir in &dirs {
        files_under(Path::new(dir), &mut files);
    }
    files.sort();
    let mut videos = to_check(&files, &languages, since);
    if max_files > 0 {
        videos.truncate(max_files);
    }
    println!("{} videos with subtitles to check", videos.len());

    let (mut ok, mut fixed, mut shifted, mut unknown, mut errors) = (0, 0, 0, 0, 0);
    for (video, subs) in &videos {
        // Decode the audio once, then judge every sidecar of that video.
        let heard = duration_secs(video).and_then(|total| {
            let spans = stretches(total);
            Ok((listen(video, &spans)?, spans))
        });
        let (windows, spans) = match heard {
            Ok(heard) => heard,
            Err(err) => {
                errors += 1;
                println!("ERREUR   {}: {err:#}", video.display());
                continue;
            }
        };
        for sub in subs {
            let raw = match std::fs::read(sub) {
                Ok(raw) => raw,
                Err(err) => {
                    errors += 1;
                    println!("ERREUR   {}: {err}", sub.display());
                    continue;
                }
            };
            // Whatever the verdict: a replacement that is already fine must not keep the old backup.
            if apply {
                match retire_stale_backup(sub, &raw) {
                    Ok(true) => println!(
                        "ORIG     replaced subtitle, old backup now .srt.orig.old  {}",
                        sub.display()
                    ),
                    Ok(false) => {}
                    Err(err) => {
                        errors += 1;
                        println!("ERREUR   {}: backup: {err}", sub.display());
                        continue;
                    }
                }
            }
            let fit = align(&windows, &parse_srt(&raw));
            match fit.as_ref().map(|f| (f.verdict(), f)) {
                Some((Verdict::Ok, _)) => {
                    ok += 1;
                    println!("OK       {}", sub.display());
                }
                Some((Verdict::Shifted, f)) => {
                    let heard = format!(
                        "{:+.1} s, ratio {:.4}",
                        f.offset_ms as f64 / 1000.0,
                        f.ratio
                    );
                    let planned = embedded_starts(video, &spans)
                        .map(|embedded| plan(sub, &raw, f, &windows, &spans, embedded.as_deref()));
                    match planned {
                        Ok(Ok(c)) => {
                            let found = format!(
                                "{:+.1} s, ratio {:.4}, {}",
                                c.offset_ms as f64 / 1000.0,
                                c.ratio,
                                c.source
                            );
                            if !apply {
                                shifted += 1;
                                println!(
                                    "DECALE   {found} (would be corrected with FIX=1)  {}",
                                    sub.display()
                                );
                            } else if let Err(err) = rewrite(sub, &raw, &c.fixed) {
                                errors += 1;
                                println!("ERREUR   {}: {err:#}", sub.display());
                            } else {
                                fixed += 1;
                                println!("CORRIGE  {found}  {}", sub.display());
                            }
                        }
                        Ok(Err(why)) => {
                            shifted += 1;
                            println!("DECALE   {heard} ({why})  {}", sub.display());
                        }
                        Err(err) => {
                            errors += 1;
                            println!("ERREUR   {}: {err:#}", sub.display());
                        }
                    }
                }
                _ => {
                    unknown += 1;
                    println!("INCONNU  {}", sub.display());
                }
            }
        }
    }
    println!("done: ok={ok} corrige={fixed} decale={shifted} inconnu={unknown} erreurs={errors}");
    if errors > 0 && ok + fixed + shifted + unknown == 0 {
        bail!("nothing could be checked");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixes_once_and_keeps_the_original() {
        let dir = std::env::temp_dir().join(format!("subcheck-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sub = dir.join("Film.fr.srt");
        // Speech exactly under the cues once they are moved 4 s earlier.
        let spoken: Vec<(i64, i64)> = (0..60)
            .map(|i: i64| {
                let start = i * 3_000 + (i * i * 137) % 1_500;
                (start, start + 600 + (i * 373) % 900)
            })
            .collect();
        let at = |t: i64| {
            format!(
                "00:{:02}:{:02},{:03}",
                t / 60_000,
                t / 1_000 % 60,
                t % 1_000
            )
        };
        let srt: String = spoken
            .iter()
            .map(|&(s, e)| format!("1\n{} --> {}\nbonjour\n\n", at(s + 6_000), at(e + 6_000)))
            .collect();
        std::fs::write(&sub, &srt).unwrap();
        let windows: Vec<Window> = [0i64, 60_000, 120_000]
            .into_iter()
            .map(|start| {
                let mask: Vec<f32> = (0..50_000 / BIN_MS)
                    .map(|i| {
                        let t = start + i * BIN_MS;
                        f32::from(u8::from(spoken.iter().any(|&(s, e)| t >= s && t < e)))
                    })
                    .collect();
                Window::new(start, &mask)
            })
            .collect();
        let fit = align(&windows, &parse_srt(srt.as_bytes())).unwrap();
        let spans = [(0, 50_000), (60_000, 110_000), (120_000, 170_000)];
        let check = |raw: &str| plan(&sub, raw.as_bytes(), &fit, &windows, &spans, None);
        let correction = check(&srt).expect("a plain 6 s shift");
        assert!(rewrite(&sub, b"something else", &correction.fixed).is_err());
        rewrite(&sub, srt.as_bytes(), &correction.fixed).unwrap();
        assert_ne!(std::fs::read_to_string(&sub).unwrap(), srt);
        let backup = dir.join("Film.fr.srt.orig");
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), srt);
        // Neither the corrected file nor a restored original is touched again.
        let done = Some("already corrected once");
        let corrected = std::fs::read_to_string(&sub).unwrap();
        assert_eq!(check(&corrected).err(), done);
        assert_eq!(check(&srt).err(), done);
        // A different subtitle in its place (Bazarr upgrade) is judged afresh.
        let upgraded = srt.replace("bonjour", "salut");
        assert!(check(&upgraded).is_ok());
        // A track that agrees with the sound gives the correction; one that is off it does not.
        let with_track = |by: i64| {
            let embedded: Vec<i64> = spoken.iter().map(|c| c.0 + by).collect();
            plan(
                &sub,
                upgraded.as_bytes(),
                &fit,
                &windows,
                &spans,
                Some(&embedded),
            )
        };
        assert_eq!(with_track(0).map(|c| c.offset_ms).ok(), Some(-6_000));
        let disagree = Some("the audio and the embedded track disagree");
        assert_eq!(with_track(2_000).err(), disagree);
        assert_eq!(with_track(6_000).err(), disagree);
        // The backup stays with its own subtitle, and is moved aside once that one is replaced.
        assert!(!retire_stale_backup(&sub, corrected.as_bytes()).unwrap());
        assert!(backup.exists());
        assert!(retire_stale_backup(&sub, upgraded.as_bytes()).unwrap());
        assert!(!backup.exists());
        assert!(dir.join("Film.fr.srt.orig.old").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn compares_with_the_full_english_text_track() {
        let streams = "index=2|codec_name=hdmv_pgs_subtitle|tag:language=eng\n\
            index=3|codec_name=subrip|disposition:forced=1|tag:language=eng\n\
            index=4|codec_name=subrip|disposition:forced=0|tag:language=fre\n\
            index=5|codec_name=ass|disposition:forced=0|tag:language=eng\n";
        assert_eq!(pick_track(streams), Some(5));
        assert_eq!(pick_track("index=4|codec_name=subrip\n"), Some(4));
        assert_eq!(pick_track(""), None);
    }

    #[test]
    fn picks_sidecars_of_the_right_video_and_language() {
        let fr = vec!["fr".to_owned()];
        assert!(is_sidecar("Film (2024).fr.srt", "Film (2024)", &fr));
        assert!(is_sidecar("Film (2024).FR.sdh.srt", "Film (2024)", &fr));
        assert!(!is_sidecar("Film (2024).fr.forced.srt", "Film (2024)", &fr));
        assert!(!is_sidecar("Film (2024).en.srt", "Film (2024)", &fr));
        assert!(!is_sidecar("Film (2024) part 2.fr.srt", "Film (2024)", &fr));
    }
}
