---
name: yt2mp3
description: Turn a YouTube video into an MP3 with the yt2mp3 CLI (github.com/bsoneca/yt2mp3) and hand the file to the user. Use when the user pastes a YouTube link (youtube.com/watch, youtu.be, m.youtube.com) and asks to convert it, get the audio, make an mp3, or says "convert <link>", "mp3 this", "/yt2mp3".
---

# YouTube to MP3

One command does the work: `yt2mp3 <url>`. It downloads with yt-dlp, converts with ffmpeg, and writes
`<video id>.mp3`, never leaving a half-written file behind.

## 1. Make sure the tools are there

```bash
which yt2mp3 yt-dlp ffmpeg
```

If anything is missing, ask the user before installing it: name what you will install and from where.
On a yes, install from these sources only, yt2mp3 pinned to a release tag:

```bash
cargo install --git https://github.com/bsoneca/yt2mp3 --tag v0.1.0 yt2mp3   # yt2mp3
brew install yt-dlp ffmpeg                                                   # the tools it drives
```

If a download starts failing for videos that play fine in a browser, yt-dlp is usually out of date:
`brew upgrade yt-dlp`, then try once more.

## 2. Convert

The link is text from outside: check it before it goes near a shell. Go on only if the whole link matches
one of these shapes, and otherwise tell the user it is not a YouTube video link and stop:

- `https://www.youtube.com/watch?v=<id>`, also `youtube.com` or `m.youtube.com`, optionally `http://`
- `https://youtu.be/<id>`

where `<id>` is exactly 11 characters from `A-Z a-z 0-9 _ -`. Rebuild the link yourself from the id
(`https://www.youtube.com/watch?v=<id>`) and pass only that, dropping any other query text such as `&t=`
or `?si=`. Never paste the user's text into a command as it is.

Save into `~/Downloads/yt2mp3/`:

```bash
mkdir -p ~/Downloads/yt2mp3 && cd ~/Downloads/yt2mp3 && yt2mp3 'https://www.youtube.com/watch?v=<id>'; echo "exit=$?"
```

Options, only when the user asks for them: `--out <name>.mp3`, `--overwrite`, `--max-minutes N`
(default 60), `--retries N` (default 3), each a whole number you typed yourself from what the user said. Several links: run one command per link, one after another.

## 3. Read the result

| Output | Exit | What to do |
| --- | --- | --- |
| `done: <file>` | 0 | Send the file (step 4) |
| `skipped: <file> exists` | 0 | Send the existing file; offer `--overwrite` only if the user wants a fresh copy |
| `rejected: not a YouTube video URL` | 2 | Tell the user; playlists, channels and Shorts pages are not video links |
| `rejected: live streams are not supported` | 2 | Tell the user live streams are refused |
| `rejected: the video is N minutes long, over --max-minutes M` | 2 | Tell the user its length; rerun with `--max-minutes` above N if they want it |
| `failed` | 1 | Every attempt or the conversion failed; try `brew upgrade yt-dlp` once, then report |
| `failed` + `error: …` | 3 | yt-dlp, ffmpeg or the disk errored; quote the error |
| usage line + `error: …` (stderr) | 64 | A bad option value; fix the flag and rerun |
| `canceled` | 130 | Interrupted; nothing was written |

## 4. Hand it over

Check it with `ffprobe -v error -show_entries format=duration -of default=nw=1 <file>`, then send it with
`SendUserFile` (`display: "attach"`), with a caption giving the file name, length (m:ss) and size. Give
the full path `~/Downloads/yt2mp3/<file>` in the reply.

## Never

- Strip DRM, sign in, or pass cookies to get around a video that needs an account or payment. Report it
  instead.
- Upload or share the MP3 anywhere but to the user.
- Change the yt2mp3 code to make a refused video pass; a defect in the tool is reported as an issue on
  bsoneca/yt2mp3.
