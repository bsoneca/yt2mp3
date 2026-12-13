# yt2mp3

Turn a YouTube video into an MP3 file from your terminal.

```bash
yt2mp3 https://youtu.be/dQw4w9WgXcQ
# done: dQw4w9WgXcQ.mp3
```

That's it. The file lands in the folder you ran the command from, named after the video's ID.

Only download videos you have the right to keep, such as your own uploads or content licensed for reuse.

## Install

You need three things on your machine:

- [Rust](https://rustup.rs) to build it
- [yt-dlp](https://github.com/yt-dlp/yt-dlp), which does the downloading
- [ffmpeg](https://ffmpeg.org), which does the converting

On a Mac with Homebrew:

```bash
brew install yt-dlp ffmpeg
```

Then build and install yt2mp3:

```bash
cargo install --git https://github.com/bsoneca/yt2mp3 --tag v0.1.0 yt2mp3
```

## Use

```
yt2mp3 <url> [--out <file>] [--overwrite] [--max-minutes N] [--retries N]
```

| Option | What it does | Default |
| --- | --- | --- |
| `--out <file>` | Where to save the MP3 | `<video id>.mp3` |
| `--overwrite` | Replace the file if it already exists | off: an existing file is left alone |
| `--max-minutes N` | Refuse videos longer than N minutes | 60 |
| `--retries N` | How many times to retry a failed download | 3 |

Some examples:

```bash
yt2mp3 "https://www.youtube.com/watch?v=dQw4w9WgXcQ" --out song.mp3
yt2mp3 https://youtu.be/dQw4w9WgXcQ --max-minutes 120
```

It accepts `youtube.com/watch?v=…`, `m.youtube.com` and `youtu.be/…` links. Quote a link that has `?` or `&` in it, so your shell leaves it alone.

## Use it from Claude Code

The repo ships a [Claude Code skill](skills/yt2mp3/SKILL.md): paste a YouTube link and ask Claude to convert it, and it checks the link, offers to install whatever is missing, runs yt2mp3, explains anything that goes wrong, and hands you the MP3. To add it:

```bash
mkdir -p ~/.claude/skills/yt2mp3
curl -fsSL https://raw.githubusercontent.com/bsoneca/yt2mp3/v0.1.0/skills/yt2mp3/SKILL.md \
  -o ~/.claude/skills/yt2mp3/SKILL.md
```

## What to expect

yt2mp3 prints one line telling you how it went, and exits with a code that scripts can check:

| You see | Meaning | Exit code |
| --- | --- | --- |
| `done: song.mp3` | The MP3 was saved | 0 |
| `skipped: song.mp3 exists (use --overwrite)` | A file was already there; nothing changed | 0 |
| `rejected: …` | Not a YouTube video link, a live stream, or longer than `--max-minutes` | 2 |
| `failed` | Every download attempt failed, or ffmpeg could not convert it | 1 |
| `failed` plus an error | yt-dlp, ffmpeg or the disk gave an error | 3 |
| `canceled` | You pressed Ctrl-C | 130 |
| usage message | A flag was wrong | 64 |

A few promises it keeps:

- **Ctrl-C is safe.** Stop it at any point and it leaves no half-written MP3 behind. Press Ctrl-C twice to quit at once.
- **It never clobbers by accident.** Without `--overwrite`, an existing file is never replaced. That holds even when two runs aim at the same file at the same moment: one writes it, and the other is told it was skipped.
- **Live streams are refused** rather than recorded forever.

## How we know it works

Those promises are written down as rules in [`spectron/yt2mp3/yt2mp3.cue`](spectron/yt2mp3/yt2mp3.cue), and the code is checked against them with [spectron](https://github.com/bsoneca/spectron). spectron drives the real job code through a small adapter (in [`adapter/`](adapter)). It tries every sequence of commands within small bounds, injects failures into the download, file-check and save steps, and races two runs (or a run and a Ctrl-C) against each other at every point where they touch the outside world. The latest run found no difference between the code and the rules:

| Check | What it tries | Result |
| --- | --- | --- |
| Rules alone | 5,865 states of the rules themselves | all properties hold |
| One command at a time | 83,468 commands | conforms |
| With failures | 14,044 injected failures, each retried | conforms |
| Racing | 155,448 pairs of commands, interleaved at 517,836 points | conforms |

What these checks don't cover:

- **The adapter stands in for yt-dlp, ffmpeg and the disk.** So the checks prove the job's own logic, not those tools.
- **Leftover temporary files aren't tracked.** So "no partial file stays behind" rests on the unit tests, not on spectron.
- **"Within small bounds" means what it says.** The checks use two jobs and a few durations and retry counts, so they are not a proof for every possible input.

To run the checks yourself, install spectron, then from `spectron/yt2mp3`:

```bash
cargo build --workspace
A=../../target/debug/yt2mp3-spectron
spectron spec yt2mp3.json
for mode in seq fault inter; do
  spectron replay --spec yt2mp3.json --check check.json --mode $mode \
    --adapter yt2mp3 --adapter-cmd $A --hang-ms 200
done
```

The racing check takes the longest, about 40 minutes.

## Develop

```bash
cargo test     # unit tests
cargo build    # builds the CLI and the spectron adapter
```

The job logic lives in [`src/lib.rs`](src/lib.rs) and talks to yt-dlp, ffmpeg and the file system only through small traits, which is what lets the adapter swap them out. [`src/main.rs`](src/main.rs) wires in the real tools.

If you change a rule, edit the `.cue` file and regenerate the JSON beside it (the commands are in spectron's HOWTO); never edit the JSON by hand.

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
