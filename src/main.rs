use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use yt2mp3::{Config, Encoder, Fs, Job, Meta, Ports, PortError, Publish, Rejection, State, Video};

const USAGE: &str = "usage: yt2mp3 <url> [--out <file>] [--overwrite] [--max-minutes N] [--retries N]";

struct YtDlp;

impl Video for YtDlp {
    fn metadata(&self, url: &str) -> Result<Meta, PortError> {
        let out = run(
            "yt-dlp",
            &["-J", "--no-playlist", "--no-warnings", url],
        )?;
        let value: serde_json::Value = serde_json::from_slice(&out)
            .map_err(|e| PortError(format!("yt-dlp: unreadable metadata: {}", e)))?;
        let live = value.get("is_live").and_then(|v| v.as_bool()) == Some(true)
            || value.get("live_status").and_then(|v| v.as_str()) == Some("is_live");
        let seconds = value
            .get("duration")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let duration_minutes = if seconds.is_finite() && seconds > 0.0 {
            (seconds / 60.0).ceil() as i64
        } else {
            0
        };
        Ok(Meta {
            live,
            duration_minutes,
        })
    }

    fn download(&self, url: &str, dest: &Path) -> Result<(), PortError> {
        run(
            "yt-dlp",
            &[
                "-f",
                "bestaudio",
                "--no-playlist",
                "-o",
                &dest.to_string_lossy(),
                url,
            ],
        )?;
        Ok(())
    }
}

struct Ffmpeg;

impl Encoder for Ffmpeg {
    fn to_mp3(&self, src: &Path, dst: &Path) -> Result<(), PortError> {
        run(
            "ffmpeg",
            &[
                "-nostdin",
                "-loglevel",
                "error",
                "-y",
                "-i",
                &src.to_string_lossy(),
                "-vn",
                "-codec:a",
                "libmp3lame",
                "-q:a",
                "2",
                "-f",
                "mp3",
                &dst.to_string_lossy(),
            ],
        )?;
        Ok(())
    }
}

struct StdFs;

impl Fs for StdFs {
    fn exists(&self, path: &Path) -> Result<bool, PortError> {
        match std::fs::symlink_metadata(path) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(PortError(format!("{}: {}", path.display(), e))),
        }
    }

    fn publish(&self, tmp: &Path, out: &Path, overwrite: bool) -> Result<Publish, PortError> {
        if overwrite {
            std::fs::rename(tmp, out)
                .map_err(|e| PortError(format!("rename {} -> {}: {}", tmp.display(), out.display(), e)))?;
            return Ok(Publish::Published);
        }
        match std::fs::hard_link(tmp, out) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(Publish::AlreadyExists),
            Err(e) => {
                return Err(PortError(format!(
                    "link {} -> {}: {}",
                    tmp.display(),
                    out.display(),
                    e
                )))
            }
        }
        let _ = std::fs::remove_file(tmp);
        Ok(Publish::Published)
    }

    fn remove(&self, path: &Path) -> Result<(), PortError> {
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(PortError(format!("remove {}: {}", path.display(), e))),
        }
    }
}

/// Runs a command, returning its stdout; a spawn failure or a non-zero exit is
/// a PortError carrying stderr's last line.
fn run(program: &str, args: &[&str]) -> Result<Vec<u8>, PortError> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| PortError(format!("{}: {}", program, e)))?;
    if !output.status.success() {
        return Err(PortError(format!(
            "{}: {}",
            program,
            last_line(&String::from_utf8_lossy(&output.stderr))
        )));
    }
    Ok(output.stdout)
}

fn last_line(text: &str) -> String {
    text.trim_end()
        .lines()
        .last()
        .unwrap_or("failed with no stderr")
        .to_string()
}

fn fail(code: i32) -> ! {
    std::io::stdout().flush().ok();
    std::process::exit(code)
}

fn main() {
    let config: Config = match yt2mp3::parse_args(std::env::args().skip(1)) {
        Ok(config) => config,
        Err(message) => {
            eprintln!("{}", USAGE);
            eprintln!("error: {}", message);
            fail(64);
        }
    };

    let job = Arc::new(Job::new(config));
    let interrupted = Arc::new(AtomicBool::new(false));
    {
        let job = Arc::clone(&job);
        let interrupted = Arc::clone(&interrupted);
        let handler = move || {
            if interrupted.swap(true, Ordering::SeqCst) {
                fail(130);
            }
            eprintln!("interrupting…");
            let _ = job.interrupt();
        };
        if ctrlc::set_handler(handler).is_err() {
            eprintln!("warning: could not install the ctrl-c handler");
        }
    }

    let ports = Ports {
        video: Arc::new(YtDlp),
        encoder: Arc::new(Ffmpeg),
        fs: Arc::new(StdFs),
    };

    match job.run(&ports) {
        Ok(State::Done) => {
            println!("done: {}", job.config().out.display());
            fail(0);
        }
        Ok(State::Skipped) => {
            println!(
                "skipped: {} exists (use --overwrite)",
                job.config().out.display()
            );
            fail(0);
        }
        Ok(State::Rejected) => {
            println!("rejected: {}", reason(job.rejection()));
            fail(2);
        }
        Ok(State::Failed) => {
            println!("failed");
            fail(1);
        }
        Ok(State::Canceled) | Ok(State::New) => {
            println!("canceled");
            fail(130);
        }
        Err(yt2mp3::RunError::NotNew(State::Canceled)) => {
            println!("canceled");
            fail(130);
        }
        Err(yt2mp3::RunError::NotNew(state)) => {
            println!("failed");
            eprintln!("job is already {}", state.name());
            fail(1);
        }
        Err(yt2mp3::RunError::Port(e)) => {
            println!("failed");
            eprintln!("error: {}", e.0);
            fail(3);
        }
    }
}

fn reason(rejection: Option<Rejection>) -> String {
    match rejection {
        Some(Rejection::NotYoutubeUrl) => "not a YouTube video URL".to_string(),
        Some(Rejection::Live) => "live streams are not supported".to_string(),
        Some(Rejection::TooLong {
            minutes,
            max_minutes,
        }) => format!(
            "the video is {} minutes long, over --max-minutes {}",
            minutes, max_minutes
        ),
        None => "rejected".to_string(),
    }
}
