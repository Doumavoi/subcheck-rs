# subcheck-rs

Checks that sidecar `.srt` files are in sync with the audio of their video. It reports, it never
writes or renames anything.

## How

For each video with a sidecar, `ffmpeg` decodes three 4-minute stretches of the first audio track.
"Someone is talking" is the loudness in the voice band minus its 3 s average. The subtitle timings are
then slid over it (±60 s, and the usual framerate ratios) to find where they fit best.

| Verdict | Meaning |
|---|---|
| `OK` | in sync, within about a second |
| `DECALE` | a clear fit elsewhere: shift in seconds and framerate ratio are printed |
| `INCONNU` | no clear fit: subtitles of another episode, **or** too much music, or too little dialogue |

`INCONNU` is not proof of a bad file. On a cartoon full of music about a third of good subtitles
land there. The thresholds were tuned on a small set (10 films, 12 episodes, one library), and a
`DECALE` of tens of seconds deserves a look on screen before acting.

## Run

```sh
docker run --rm -v /mnt/media:/media:ro ghcr.io/doumavoi/subcheck-rs:main
```

| Variable | Default | |
|---|---|---|
| `MEDIA_DIRS` | `/media/movies,/media/tv` | folders to scan |
| `LANGUAGES` | `fr` | sidecar languages (`Movie.fr.srt`, `Movie.fr.sdh.srt`; forced tracks are skipped) |
| `SINCE_DAYS` | `0` | only subtitles written in the last N days (0: all) |
| `MAX_FILES` | `0` | cap on videos per run (0: no cap) |
