use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, PartialEq)]
pub struct Meta {
    pub live: bool,
    pub duration_minutes: i64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Rejection {
    NotYoutubeUrl,
    Live,
    TooLong { minutes: i64, max_minutes: i64 },
}

#[derive(Debug, Clone, PartialEq)]
pub struct PortError(pub String);

/// The outside world. Every method is one outside call.
pub trait Video: Send + Sync {
    fn metadata(&self, url: &str) -> Result<Meta, PortError>;
    fn download(&self, url: &str, dest: &Path) -> Result<(), PortError>;
}
pub trait Encoder: Send + Sync {
    fn to_mp3(&self, src: &Path, dst: &Path) -> Result<(), PortError>;
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Publish {
    Published,
    AlreadyExists,
}
pub trait Fs: Send + Sync {
    fn exists(&self, path: &Path) -> Result<bool, PortError>;
    /// Moves tmp to out atomically. overwrite=false must never replace an
    /// existing out: it returns Ok(AlreadyExists) and leaves tmp in place.
    fn publish(&self, tmp: &Path, out: &Path, overwrite: bool) -> Result<Publish, PortError>;
    /// Removes path; a missing path is Ok.
    fn remove(&self, path: &Path) -> Result<(), PortError>;
}
#[derive(Clone)]
pub struct Ports {
    pub video: Arc<dyn Video>,
    pub encoder: Arc<dyn Encoder>,
    pub fs: Arc<dyn Fs>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub url: String,
    pub out: PathBuf,
    pub overwrite: bool,
    pub max_minutes: i64,
    pub retries: i64,
}

const DEFAULT_MAX_MINUTES: i64 = 60;
const DEFAULT_RETRIES: i64 = 3;

/// args WITHOUT the program name. Defaults: --max-minutes 60, --retries 3,
/// --out "<video id>.mp3" when the url is a YouTube URL, else "audio.mp3".
/// Errors (Err(message)): no url, two urls, unknown flag, a flag missing its
/// value, a value that is not a non-negative integer.
pub fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Result<Config, String> {
    let mut url: Option<String> = None;
    let mut out: Option<PathBuf> = None;
    let mut overwrite = false;
    let mut max_minutes = DEFAULT_MAX_MINUTES;
    let mut retries = DEFAULT_RETRIES;

    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--out" => out = Some(PathBuf::from(next_value(&mut it, "--out")?)),
            "--overwrite" => overwrite = true,
            "--max-minutes" => {
                max_minutes = parse_count(&next_value(&mut it, "--max-minutes")?, "--max-minutes")?
            }
            "--retries" => retries = parse_count(&next_value(&mut it, "--retries")?, "--retries")?,
            other if other.starts_with('-') && other.len() > 1 => {
                return Err(format!("unknown flag: {}", other))
            }
            other if url.is_none() => url = Some(other.to_string()),
            other => return Err(format!("unexpected argument: {}", other)),
        }
    }

    let url = url.ok_or_else(|| "missing url".to_string())?;
    let out = out.unwrap_or_else(|| default_out(&url));
    Ok(Config {
        url,
        out,
        overwrite,
        max_minutes,
        retries,
    })
}

fn next_value<I: Iterator<Item = String>>(it: &mut I, flag: &str) -> Result<String, String> {
    it.next()
        .ok_or_else(|| format!("{} needs a value", flag))
}

fn parse_count(value: &str, flag: &str) -> Result<i64, String> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("{} expects a non-negative integer, got '{}'", flag, value));
    }
    value
        .parse::<i64>()
        .map_err(|_| format!("{} expects a non-negative integer, got '{}'", flag, value))
}

fn default_out(url: &str) -> PathBuf {
    match video_id(url) {
        Some(id) => PathBuf::from(format!("{}.mp3", id)),
        None => PathBuf::from("audio.mp3"),
    }
}

fn is_id(value: &str) -> bool {
    value.len() == 11
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// true for http(s)://(www.|m.)?youtube.com/watch?v=<ID> (other query params
/// allowed after) and http(s)://youtu.be/<ID>, where ID is exactly 11 chars of
/// [A-Za-z0-9_-]. Everything else false.
pub fn is_youtube_url(url: &str) -> bool {
    video_id(url).is_some()
}

pub fn video_id(url: &str) -> Option<String> {
    let rest = strip_scheme(url)?;
    let (authority, rest) = match rest.find(['/', '?']) {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    let host_end = match authority.find(':') {
        Some(i) => &authority[..i],
        None => authority,
    };
    let host = host_end.to_ascii_lowercase();

    let (path, query) = match rest.find('?') {
        Some(i) => (&rest[..i], Some(&rest[i + 1..])),
        None => (rest, None),
    };

    let id = if host == "youtube.com" || host == "www.youtube.com" || host == "m.youtube.com" {
        if path != "/watch" {
            return None;
        }
        query_id(query)
    } else if host == "youtu.be" {
        match path.strip_prefix('/') {
            Some(id) if is_id(id) => Some(id.to_string()),
            _ => None,
        }
    } else {
        None
    };
    id
}

fn strip_scheme(url: &str) -> Option<&str> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme == "http" || scheme == "https" {
        Some(rest)
    } else {
        None
    }
}

fn query_id(query: Option<&str>) -> Option<String> {
    for pair in query?.split('&') {
        let (key, value) = pair.split_once('=')?;
        if key == "v" && is_id(value) {
            return Some(value.to_string());
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    New,
    Rejected,
    Skipped,
    Failed,
    Done,
    Canceled,
}

impl State {
    pub fn name(&self) -> &'static str {
        match self {
            State::New => "new",
            State::Rejected => "rejected",
            State::Skipped => "skipped",
            State::Failed => "failed",
            State::Done => "done",
            State::Canceled => "canceled",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum RunError {
    NotNew(State),
    Port(PortError),
}

static SEQ: AtomicU64 = AtomicU64::new(0);

pub struct Job {
    config: Config,
    state: Mutex<(State, Option<Rejection>)>,
    commit: Mutex<()>,
}

impl Job {
    pub fn new(config: Config) -> Job {
        Job::from_parts(config, State::New)
    }

    pub fn from_parts(config: Config, state: State) -> Job {
        Job::restore(config, state, None)
    }

    /// Rebuild a job from its parts, its rejection reason included.
    pub fn restore(config: Config, state: State, rejection: Option<Rejection>) -> Job {
        Job {
            config,
            state: Mutex::new((state, rejection)),
            commit: Mutex::new(()),
        }
    }

    pub fn rejection(&self) -> Option<Rejection> {
        self.lock(&self.state).1
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn state(&self) -> State {
        self.read_state()
    }

    pub fn interrupt(&self) -> Result<(), State> {
        let _commit = self.lock(&self.commit);
        let mut state = self.lock(&self.state);
        if state.0 == State::New {
            state.0 = State::Canceled;
            Ok(())
        } else {
            Err(state.0)
        }
    }

    pub fn run(&self, ports: &Ports) -> Result<State, RunError> {
        self.check_open()?;

        if !is_youtube_url(&self.config.url) {
            return self.commit_rejected(Rejection::NotYoutubeUrl);
        }

        let meta = match ports.video.metadata(&self.config.url) {
            Ok(meta) => meta,
            Err(e) => return Err(RunError::Port(e)),
        };

        self.check_open()?;

        if meta.live {
            return self.commit_rejected(Rejection::Live);
        }
        if meta.duration_minutes > self.config.max_minutes {
            return self.commit_rejected(Rejection::TooLong {
                minutes: meta.duration_minutes,
                max_minutes: self.config.max_minutes,
            });
        }

        if !self.config.overwrite && ports.fs.exists(&self.config.out).map_err(RunError::Port)? {
            return self.commit_as(State::Skipped);
        }

        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let tmp_audio = tmp_name(&self.config.out, pid, seq, "part");
        let tmp_mp3 = tmp_name(&self.config.out, pid, seq, "mp3.part");

        let mut downloaded = false;
        for attempt in 0..=self.config.retries {
            if let Err(e) = self.check_open() {
                cleanup(ports, &tmp_audio, &tmp_mp3);
                return Err(e);
            }
            match ports.video.download(&self.config.url, &tmp_audio) {
                Ok(()) => {
                    downloaded = true;
                    break;
                }
                Err(_) if attempt == self.config.retries => {
                    cleanup(ports, &tmp_audio, &tmp_mp3);
                    return self.commit_as(State::Failed);
                }
                Err(_) => {}
            }
        }
        debug_assert!(downloaded);

        if let Err(e) = self.check_open() {
            cleanup(ports, &tmp_audio, &tmp_mp3);
            return Err(e);
        }
        if ports
            .encoder
            .to_mp3(&tmp_audio, &tmp_mp3)
            .is_err()
        {
            cleanup(ports, &tmp_audio, &tmp_mp3);
            return self.commit_as(State::Failed);
        }

        let _commit = self.lock(&self.commit);
        if self.read_state() != State::New {
            let state = self.state();
            drop(_commit);
            cleanup(ports, &tmp_audio, &tmp_mp3);
            return Err(RunError::NotNew(state));
        }
        let publish = ports.fs.publish(&tmp_mp3, &self.config.out, self.config.overwrite);
        let state = match publish {
            Err(e) => {
                drop(_commit);
                cleanup(ports, &tmp_audio, &tmp_mp3);
                return Err(RunError::Port(e));
            }
            Ok(Publish::Published) => State::Done,
            Ok(Publish::AlreadyExists) => State::Skipped,
        };
        self.lock(&self.state).0 = state;
        drop(_commit);
        cleanup(ports, &tmp_audio, &tmp_mp3);
        Ok(state)
    }

    fn commit_as(&self, state: State) -> Result<State, RunError> {
        let _commit = self.lock(&self.commit);
        let current = self.read_state();
        if current != State::New {
            return Err(RunError::NotNew(current));
        }
        self.lock(&self.state).0 = state;
        Ok(state)
    }

    fn commit_rejected(&self, why: Rejection) -> Result<State, RunError> {
        let _commit = self.lock(&self.commit);
        let current = self.read_state();
        if current != State::New {
            return Err(RunError::NotNew(current));
        }
        *self.lock(&self.state) = (State::Rejected, Some(why));
        Ok(State::Rejected)
    }

    fn check_open(&self) -> Result<(), RunError> {
        let state = self.state();
        if state != State::New {
            return Err(RunError::NotNew(state));
        }
        Ok(())
    }

    fn read_state(&self) -> State {
        self.lock(&self.state).0
    }

    fn lock<'a, T>(&'a self, m: &'a Mutex<T>) -> std::sync::MutexGuard<'a, T> {
        m.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn tmp_name(out: &Path, pid: u32, seq: u64, tail: &str) -> PathBuf {
    let mut name = out.as_os_str().to_os_string();
    name.push(format!(".{}.{}.{}", pid, seq, tail));
    PathBuf::from(name)
}

fn cleanup(ports: &Ports, tmp_audio: &Path, tmp_mp3: &Path) {
    let _ = ports.fs.remove(tmp_audio);
    let _ = ports.fs.remove(tmp_mp3);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(id: &str) -> String {
        format!("https://www.youtube.com/watch?v={}", id)
    }

    #[test]
    fn youtube_urls() {
        let id = "dQw4w9WgXcQ";
        assert!(is_youtube_url(&format!("https://youtube.com/watch?v={}", id)));
        assert!(is_youtube_url(&format!("https://www.youtube.com/watch?v={}", id)));
        assert!(is_youtube_url(&format!("http://m.youtube.com/watch?v={}", id)));
        assert!(is_youtube_url(&format!(
            "https://www.youtube.com/watch?v={}&t=42s",
            id
        )));
        assert!(is_youtube_url(&format!("https://youtu.be/{}", id)));
        assert!(!is_youtube_url(&format!(
            "https://www.youtube.com/watch?v={}x",
            id
        )));
        assert!(!is_youtube_url("https://www.youtube.com/watch?v=1234567890"));
        assert!(!is_youtube_url("https://www.youtube.com/watch?v=123456789012"));
        assert!(!is_youtube_url("https://example.com/watch?v=dQw4w9WgXcQ"));
        assert!(!is_youtube_url("https://youtube.com.evil.com/watch?v=dQw4w9WgXcQ"));
        assert!(!is_youtube_url("https://www.youtube.com/shorts/dQw4w9WgXcQ"));
        assert!(!is_youtube_url("ftp://youtube.com/watch?v=dQw4w9WgXcQ"));
        assert!(!is_youtube_url("https://youtu.be/dQw4w9WgX"));

        assert_eq!(video_id(&format!("https://youtu.be/{}", id)).as_deref(), Some(id));
        assert_eq!(
            video_id(&format!("https://youtu.be/{}", id)).unwrap().len(),
            11
        );
        assert_eq!(video_id("https://example.com/x"), None);
    }

    #[test]
    fn parse_args_defaults() {
        let cfg = parse_args(vec![url("dQw4w9WgXcQ").to_string()]).unwrap();
        assert_eq!(cfg.url, url("dQw4w9WgXcQ"));
        assert_eq!(cfg.out, PathBuf::from("dQw4w9WgXcQ.mp3"));
        assert!(!cfg.overwrite);
        assert_eq!(cfg.max_minutes, 60);
        assert_eq!(cfg.retries, 3);

        let cfg = parse_args(vec!["https://example.com/x".to_string()]).unwrap();
        assert_eq!(cfg.out, PathBuf::from("audio.mp3"));
    }

    #[test]
    fn parse_args_every_flag() {
        let cfg = parse_args(vec![
            "https://youtu.be/dQw4w9WgXcQ".to_string(),
            "--out".to_string(),
            "a/b.mp3".to_string(),
            "--overwrite".to_string(),
            "--max-minutes".to_string(),
            "0".to_string(),
            "--retries".to_string(),
            "12".to_string(),
        ])
        .unwrap();
        assert_eq!(cfg.out, PathBuf::from("a/b.mp3"));
        assert!(cfg.overwrite);
        assert_eq!(cfg.max_minutes, 0);
        assert_eq!(cfg.retries, 12);
    }

    #[test]
    fn parse_args_errors() {
        assert_eq!(parse_args(Vec::<String>::new()), Err("missing url".to_string()));
        let two = parse_args(vec!["a".to_string(), "b".to_string()]);
        assert!(two.is_err(), "two urls must fail: {:?}", two);
        assert!(parse_args(vec!["a".to_string(), "--nope".to_string()]).is_err());
        assert!(parse_args(vec!["a".to_string(), "--out".to_string()]).is_err());
        assert!(parse_args(vec!["a".to_string(), "--max-minutes".to_string()]).is_err());
        assert!(parse_args(vec!["a".to_string(), "--retries".to_string()]).is_err());
        assert!(parse_args(vec!["a".to_string(), "--max-minutes".to_string(), "-1".to_string()]).is_err());
        assert!(parse_args(vec!["a".to_string(), "--retries".to_string(), "x".to_string()]).is_err());
        assert!(parse_args(vec!["a".to_string(), "--retries".to_string(), String::new()]).is_err());
    }

    struct FakeVideo {
        meta: Meta,
        fail_left: Mutex<usize>,
        calls: Mutex<Vec<String>>,
    }

    impl Default for FakeVideo {
        fn default() -> FakeVideo {
            FakeVideo {
                meta: Meta {
                    live: false,
                    duration_minutes: 0,
                },
                fail_left: Mutex::new(0),
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl Video for FakeVideo {
        fn metadata(&self, _url: &str) -> Result<Meta, PortError> {
            self.calls.lock().unwrap().push("metadata".to_string());
            Ok(self.meta.clone())
        }
        fn download(&self, _url: &str, dest: &Path) -> Result<(), PortError> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("download:{}", dest.display()));
            let mut left = self.fail_left.lock().unwrap_or_else(|e| e.into_inner());
            if *left > 0 {
                *left -= 1;
                Err(PortError("boom".to_string()))
            } else {
                Ok(())
            }
        }
    }

    struct FakeEncoder;
    impl Encoder for FakeEncoder {
        fn to_mp3(&self, _src: &Path, _dst: &Path) -> Result<(), PortError> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct FakeFs {
        exists: bool,
        publish: Option<Publish>,
        calls: Mutex<Vec<String>>,
    }

    impl Fs for FakeFs {
        fn exists(&self, _path: &Path) -> Result<bool, PortError> {
            self.calls.lock().unwrap().push("exists".to_string());
            Ok(self.exists)
        }
        fn publish(&self, _tmp: &Path, out: &Path, overwrite: bool) -> Result<Publish, PortError> {
            self.calls.lock().unwrap().push(format!(
                "publish:{}:{}",
                out.display(),
                overwrite
            ));
            Ok(self.publish.unwrap_or(Publish::Published))
        }
        fn remove(&self, _path: &Path) -> Result<(), PortError> {
            self.calls.lock().unwrap().push("remove".to_string());
            Ok(())
        }
    }

    fn fake_ports(video: FakeVideo, fs: FakeFs) -> (Ports, Arc<FakeVideo>, Arc<FakeFs>) {
        let video = Arc::new(video);
        let fs = Arc::new(fs);
        (
            Ports {
                video: video.clone(),
                encoder: Arc::new(FakeEncoder),
                fs: fs.clone(),
            },
            video,
            fs,
        )
    }

    fn config(url: String, max_minutes: i64, retries: i64) -> Config {
        Config {
            url,
            out: PathBuf::from("out.mp3"),
            overwrite: true,
            max_minutes,
            retries,
        }
    }

    #[test]
    fn run_invalid_url_is_rejected_without_port_calls() {
        let (ports, video, fs) = fake_ports(
            FakeVideo::default(),
            FakeFs {
                exists: false,
                publish: None,
                calls: Mutex::new(Vec::new()),
            },
        );
        let job = Job::new(config("https://example.com/x".into(), 60, 3));
        assert_eq!(job.run(&ports), Ok(State::Rejected));
        assert_eq!(job.state(), State::Rejected);
        assert_eq!(job.rejection(), Some(Rejection::NotYoutubeUrl));
        assert!(video.calls.lock().unwrap().is_empty());
        assert!(fs.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn run_duration_equal_to_max_is_done() {
        let (ports, _, _) = fake_ports(
            FakeVideo {
                meta: Meta {
                    live: false,
                    duration_minutes: 10,
                },
                ..Default::default()
            },
            FakeFs::default(),
        );
        let job = Job::new(config(url("dQw4w9WgXcQ"), 10, 3));
        assert_eq!(job.run(&ports), Ok(State::Done));
        assert_eq!(job.state(), State::Done);
        assert_eq!(job.rejection(), None);
    }

    #[test]
    fn run_duration_over_max_is_rejected() {
        let (ports, _, _) = fake_ports(
            FakeVideo {
                meta: Meta {
                    live: false,
                    duration_minutes: 11,
                },
                ..Default::default()
            },
            FakeFs::default(),
        );
        let job = Job::new(config(url("dQw4w9WgXcQ"), 10, 3));
        assert_eq!(job.run(&ports), Ok(State::Rejected));
        assert_eq!(job.state(), State::Rejected);
        assert_eq!(
            job.rejection(),
            Some(Rejection::TooLong {
                minutes: 11,
                max_minutes: 10
            })
        );
    }

    #[test]
    fn run_live_is_rejected() {
        let (ports, _, _) = fake_ports(
            FakeVideo {
                meta: Meta {
                    live: true,
                    duration_minutes: 11,
                },
                ..Default::default()
            },
            FakeFs::default(),
        );
        let job = Job::new(config(url("dQw4w9WgXcQ"), 10, 3));
        assert_eq!(job.run(&ports), Ok(State::Rejected));
        assert_eq!(job.state(), State::Rejected);
        assert_eq!(job.rejection(), Some(Rejection::Live));
    }

    #[test]
    fn run_download_retries() {
        let (ports, _, _) = fake_ports(
            FakeVideo {
                meta: Meta {
                    live: false,
                    duration_minutes: 1,
                },
                fail_left: Mutex::new(3),
                calls: Mutex::new(Vec::new()),
            },
            FakeFs::default(),
        );
        let job = Job::new(config(url("dQw4w9WgXcQ"), 60, 3));
        assert_eq!(job.run(&ports), Ok(State::Done));
        assert_eq!(job.state(), State::Done);

        let (ports, video, fs) = fake_ports(
            FakeVideo {
                meta: Meta {
                    live: false,
                    duration_minutes: 1,
                },
                fail_left: Mutex::new(4),
                calls: Mutex::new(Vec::new()),
            },
            FakeFs::default(),
        );
        let job = Job::new(config(url("dQw4w9WgXcQ"), 60, 3));
        assert_eq!(job.run(&ports), Ok(State::Failed));
        let calls = video.calls.lock().unwrap();
        assert_eq!(calls.iter().filter(|c| *c == "metadata").count(), 1);
        assert_eq!(
            calls.iter().filter(|c| c.starts_with("download")).count(),
            4
        );
        assert!(!calls.iter().any(|c| c.starts_with("publish")));
        assert_eq!(
            fs.calls.lock().unwrap().iter().filter(|c| *c == "remove").count(),
            2
        );
    }

    #[test]
    fn rejection_is_none_when_canceled_first() {
        let (ports, _, _) = fake_ports(FakeVideo::default(), FakeFs::default());
        let job = Job::new(config("https://example.com/x".into(), 60, 3));
        assert_eq!(job.interrupt(), Ok(()));
        let result = job.run(&ports);
        assert!(
            matches!(result, Err(RunError::NotNew(State::Canceled))),
            "expected NotNew(Canceled), got {:?}",
            result
        );
        assert_eq!(job.rejection(), None);
    }

    #[test]
    fn interrupt_cancels_and_locks_the_state() {
        let job = Job::new(config(url("dQw4w9WgXcQ"), 60, 3));
        assert_eq!(job.interrupt(), Ok(()));
        assert_eq!(job.state(), State::Canceled);
        assert_eq!(job.interrupt(), Err(State::Canceled));

        let done = Job::from_parts(config(url("dQw4w9WgXcQ"), 60, 3), State::Done);
        assert_eq!(done.interrupt(), Err(State::Done));
    }

    #[test]
    fn restore_keeps_the_rejection() {
        let job = Job::restore(config(url("dQw4w9WgXcQ"), 60, 3), State::Rejected, Some(Rejection::Live));
        assert_eq!(job.state(), State::Rejected);
        assert_eq!(job.rejection(), Some(Rejection::Live));
    }
}