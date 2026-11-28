# subcheck-rs

Checks that sidecar `.srt` files are in sync with the audio of their video, and re-times the ones
that are clearly off when `FIX=1`. Without it, nothing is written.

## How

For each video with a sidecar, `ffmpeg` decodes three 4-minute stretches of the first audio track.
"Someone is talking" is the loudness in the voice band minus its 3 s average. The subtitle timings are
then slid over it (±60 s, and the usual framerate ratios) to find where they fit best.

| Verdict | Meaning |
|---|---|
| `OK` | in sync, within about a second |
| `DECALE` | a clear fit elsewhere: shift in seconds and framerate ratio are printed |
| `INCONNU` | no clear fit: subtitles of another episode, **or** too much music, or too little dialogue |

## What gets fixed

A `DECALE` file is rewritten only if the correction can be trusted:

- **The video has its own text subtitles** (not forced, English first): in every stretch, the corrected
  cues must start within a second of theirs.
- **It has none:** only a plain shift (no framerate ratio) of 5 s or more, with a second peak at most
  half the best one and every window agreeing.

Only the timing lines are rewritten, whatever the encoding. The original stays next to the file as
`<name>.srt.orig`, and a file is corrected once: to undo, rename the `.orig` back. `INCONNU` files are
never touched: re-timing the subtitles of another episode would only make them look right.

The audio detector is not reliable on its own. Checked against embedded tracks, it would have moved a
file that was already in sync (framerate ratio, 5 s off at the end) and mis-shifted another by 2 s,
hence the rules above. `INCONNU` is not proof of a bad file either: on a cartoon full of music about a
third of good subtitles land there. Everything was tuned on one small library.

## Run

```sh
# report only
docker run --rm -v /mnt/media:/media:ro ghcr.io/doumavoi/subcheck-rs:main
# fix
docker run --rm -e FIX=1 -v /mnt/media:/media ghcr.io/doumavoi/subcheck-rs:main
```

| Variable | Default | |
|---|---|---|
| `MEDIA_DIRS` | `/media/movies,/media/tv` | folders to scan |
| `LANGUAGES` | `fr` | sidecar languages (`Movie.fr.srt`, `Movie.fr.sdh.srt`; forced tracks are skipped) |
| `SINCE_DAYS` | `0` | only subtitles written in the last N days (0: all) |
| `MAX_FILES` | `0` | cap on videos per run (0: no cap) |
| `FIX` | `0` | `1`: rewrite the clearly shifted files (mount the media read-write) |
