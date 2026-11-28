//! Checks that sidecar subtitles are in sync with the audio of their video. Read-only.
mod align;

use crate::align::{BIN_MS, Verdict, Window, align, parse_srt};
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

fn listen(video: &Path) -> anyhow::Result<Vec<Window>> {
    let total = duration_secs(video)?;
    let length = WINDOW_SECS.min(total * 0.25);
    POSITIONS
        .iter()
        .map(|position| {
            let start = (total * position - length / 2.0).max(0.0).floor();
            let mut cmd = Command::new("ffmpeg");
            cmd.args(["-v", "error", "-nostdin"])
                .args(["-ss", &start.to_string(), "-t", &length.floor().to_string()])
                .arg("-i")
                .arg(video)
                .args(["-map", "0:a:0", "-vn", "-ac", "1"])
                .args(["-ar", &SAMPLE_RATE.to_string(), "-f", "s16le", "-"]);
            let pcm = run("ffmpeg", &mut cmd)?;
            Ok(Window::new(start as i64 * 1000, &speech(&pcm)))
        })
        .collect()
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

    let (mut ok, mut shifted, mut unknown, mut errors) = (0, 0, 0, 0);
    for (video, subs) in &videos {
        // Decode the audio once, then judge every sidecar of that video.
        let windows = match listen(video) {
            Ok(w) => w,
            Err(err) => {
                errors += 1;
                println!("ERREUR   {}: {err:#}", video.display());
                continue;
            }
        };
        for sub in subs {
            let cues = match std::fs::read(sub) {
                Ok(raw) => parse_srt(&raw),
                Err(err) => {
                    errors += 1;
                    println!("ERREUR   {}: {err}", sub.display());
                    continue;
                }
            };
            let fit = align(&windows, &cues);
            match fit.as_ref().map(|f| (f.verdict(), f)) {
                Some((Verdict::Ok, _)) => {
                    ok += 1;
                    println!("OK       {}", sub.display());
                }
                Some((Verdict::Shifted, f)) => {
                    shifted += 1;
                    println!(
                        "DECALE   {:+.1} s, ratio {:.4}  {}",
                        f.offset_ms as f64 / 1000.0,
                        f.ratio,
                        sub.display()
                    );
                }
                _ => {
                    unknown += 1;
                    println!("INCONNU  {}", sub.display());
                }
            }
        }
    }
    println!("done: ok={ok} decale={shifted} inconnu={unknown} erreurs={errors}");
    if errors > 0 && ok + shifted + unknown == 0 {
        bail!("nothing could be checked");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
