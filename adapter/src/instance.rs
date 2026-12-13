//! One instance of the code under test: its jobs, its fake outside world, and the commands it is given.
//!
//! The jobs are the real `yt2mp3::Job`; the ports are fakes over plain data. The locks are held only to
//! copy what is needed out: no lock is held across an outside call, so `world` can be read from another
//! thread while a command is held at one.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{json, Map, Value};
use yt2mp3::{Encoder, Fs, Job, Meta, PortError, Ports, Publish, Rejection, RunError, Video};

use crate::run::{hook, plan, with_plan, Plan};

#[derive(Clone, Default)]
pub struct FsData {
    pub files: BTreeMap<PathBuf, Vec<u8>>,
    /// one entry per mp3 written: the key of the command that wrote it, and the output number
    pub published: Vec<(i64, i64)>,
}

pub struct FakeFs {
    pub data: Mutex<FsData>,
}

impl FakeFs {
    pub fn new() -> FakeFs {
        FakeFs { data: Mutex::new(FsData::default()) }
    }

    fn with(&self) -> MutexGuard<'_, FsData> {
        self.data.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub struct FakeVideo {
    meta: Arc<Mutex<HashMap<String, Meta>>>,
    fs: Arc<FakeFs>,
}

pub struct FakeEncoder {
    fs: Arc<FakeFs>,
}

/// `out-<n>.mp3` gives `n`; anything else 0.
fn output_number(path: &Path) -> i64 {
    let text = path.to_string_lossy();
    let rest = text.strip_prefix("out-").and_then(|r| r.strip_suffix(".mp3"));
    rest.and_then(|r| r.parse::<i64>().ok()).unwrap_or(0)
}

impl Video for FakeVideo {
    fn metadata(&self, url: &str) -> Result<Meta, PortError> {
        hook("Video.metadata")?;
        let meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
        meta.get(url).cloned().ok_or_else(|| PortError("no such video".to_string()))
    }

    fn download(&self, _url: &str, dest: &Path) -> Result<(), PortError> {
        hook("Video.download")?;
        let failed = with_plan(|p| {
            if p.failed_so_far < p.fails {
                p.failed_so_far += 1;
                true
            } else {
                false
            }
        });
        if failed {
            return Err(PortError("network".to_string()));
        }
        self.fs.with().files.insert(dest.to_path_buf(), b"audio".to_vec());
        Ok(())
    }
}

impl Encoder for FakeEncoder {
    fn to_mp3(&self, src: &Path, dst: &Path) -> Result<(), PortError> {
        hook("Encoder.to_mp3")?;
        if !plan().convert_ok {
            return Err(PortError("ffmpeg failed".to_string()));
        }
        let mut data = self.fs.with();
        if !data.files.contains_key(src) {
            return Err(PortError("no input".to_string()));
        }
        data.files.insert(dst.to_path_buf(), b"mp3".to_vec());
        Ok(())
    }
}

impl Fs for FakeFs {
    fn exists(&self, path: &Path) -> Result<bool, PortError> {
        hook("Fs.exists")?;
        Ok(self.with().files.contains_key(path))
    }

    fn publish(&self, tmp: &Path, out: &Path, overwrite: bool) -> Result<Publish, PortError> {
        hook("Fs.publish")?;
        let writer = crate::run::current_key();
        let mut data = self.with();
        if !data.files.contains_key(tmp) {
            return Err(PortError("no such file".to_string()));
        }
        if !overwrite && data.files.contains_key(out) {
            // the mp3 is not written twice: tmp stays, as the code expects
            return Ok(Publish::AlreadyExists);
        }
        let bytes = data.files.remove(tmp).expect("checked above");
        data.files.insert(out.to_path_buf(), bytes);
        data.published.push((writer, output_number(out)));
        Ok(Publish::Published)
    }

    fn remove(&self, path: &Path) -> Result<(), PortError> {
        hook("Fs.remove")?;
        self.with().files.remove(path);
        Ok(())
    }
}

/// The reason code of a rejection: 1 not a YouTube URL, 2 live, 3 too long. None keeps no key.
fn reason_code(rejection: &Rejection) -> i64 {
    match rejection {
        Rejection::NotYoutubeUrl => 1,
        Rejection::Live => 2,
        Rejection::TooLong { .. } => 3,
    }
}

/// A job and what the create said about it: the code holds none of it.
#[derive(Clone)]
pub struct Entry {
    pub job: Arc<Job>,
    pub url_ok: bool,
    pub live: bool,
    pub duration: i64,
}

/// One job as plain data: no `Arc<Job>` is kept, so a later command cannot change a saved snapshot.
#[derive(Clone)]
pub struct SnapEntry {
    pub config: yt2mp3::Config,
    pub state: yt2mp3::State,
    pub rejection: Option<Rejection>,
    pub url_ok: bool,
    pub live: bool,
    pub duration: i64,
}

/// Plain data: every job by its config and state, and a copy of the fake outside world.
#[derive(Clone)]
pub struct Snapshot {
    jobs: BTreeMap<i64, SnapEntry>,
    fs: FsData,
    meta: HashMap<String, Meta>,
}

pub struct Instance {
    jobs: Mutex<BTreeMap<i64, Entry>>,
    meta: Arc<Mutex<HashMap<String, Meta>>>,
    fs: Arc<FakeFs>,
    video: Arc<FakeVideo>,
    encoder: Arc<FakeEncoder>,
}

/// What the code answered.
pub enum Reply {
    Applied,
    Refused(String),
    Crashed(String),
    Aborted(String),
}

impl Reply {
    pub fn to_json(&self) -> Value {
        match self {
            Reply::Applied => json!({"kind": "applied"}),
            Reply::Refused(why) => json!({"kind": "refused", "why": why}),
            Reply::Crashed(why) => json!({"kind": "crashed", "why": why}),
            Reply::Aborted(why) => json!({"kind": "aborted", "why": why}),
        }
    }
}

fn number(input: &Map<String, Value>, name: &str) -> Result<i64, Reply> {
    match input.get(name) {
        Some(v) if v.is_i64() => Ok(v.as_i64().expect("an i64")),
        _ => Err(Reply::Crashed(format!("create.input.{} is not an integer", name))),
    }
}

fn boolean(input: &Map<String, Value>, name: &str) -> Result<bool, Reply> {
    match input.get(name) {
        Some(v) if v.is_boolean() => Ok(v.as_bool().expect("a boolean")),
        _ => Err(Reply::Crashed(format!("create.input.{} is not a boolean", name))),
    }
}

impl Instance {
    pub fn new() -> Arc<Instance> {
        let fs = Arc::new(FakeFs::new());
        let meta: Arc<Mutex<HashMap<String, Meta>>> = Arc::new(Mutex::new(HashMap::new()));
        Arc::new(Instance {
            jobs: Mutex::new(BTreeMap::new()),
            video: Arc::new(FakeVideo { meta: meta.clone(), fs: fs.clone() }),
            encoder: Arc::new(FakeEncoder { fs: fs.clone() }),
            meta,
            fs,
        })
    }

    pub fn reset(&self) {
        self.jobs.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.fs.with().files.clear();
        self.fs.with().published.clear();
        self.meta.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    fn ports(&self) -> Ports {
        Ports { video: self.video.clone(), encoder: self.encoder.clone(), fs: self.fs.clone() }
    }

    fn jobs(&self) -> MutexGuard<'_, BTreeMap<i64, Entry>> {
        self.jobs.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn job(&self, key: i64) -> Option<Arc<Job>> {
        self.jobs().get(&key).map(|e| e.job.clone())
    }

    /// The world: every job, and the mp3s the code has written. Temp files are not part of it.
    pub fn world(&self) -> Value {
        let rows: Map<String, Value> = self
            .jobs()
            .iter()
            .map(|(key, entry)| {
                let cfg = entry.job.config();
                let mut fields = Map::new();
                fields.insert("id".to_string(), json!(key));
                fields.insert("output".to_string(), json!(output_number(&cfg.out)));
                fields.insert("url_ok".to_string(), json!(entry.url_ok));
                fields.insert("live".to_string(), json!(entry.live));
                fields.insert("duration".to_string(), json!(entry.duration));
                fields.insert("max_minutes".to_string(), json!(cfg.max_minutes));
                fields.insert("retries".to_string(), json!(cfg.retries));
                fields.insert("overwrite".to_string(), json!(cfg.overwrite));
                if let Some(rejection) = entry.job.rejection() {
                    fields.insert("reason".to_string(), json!(reason_code(&rejection)));
                }
                (
                    format!("job/{}", key),
                    json!({"state": entry.job.state().name(), "fields": fields}),
                )
            })
            .collect();
        let outbox: Vec<Value> = self
            .fs
            .with()
            .published
            .iter()
            .map(|(writer, output)| {
                json!({"ref": format!("job/{}", writer), "effect": "write_mp3", "payload": {"output": output}})
            })
            .collect();
        json!({"rows": rows, "outbox": outbox})
    }

    pub fn snapshot(&self) -> Snapshot {
        let jobs = self
            .jobs()
            .iter()
            .map(|(key, entry)| {
                (
                    *key,
                    SnapEntry {
                        config: entry.job.config().clone(),
                        state: entry.job.state(),
                        rejection: entry.job.rejection(),
                        url_ok: entry.url_ok,
                        live: entry.live,
                        duration: entry.duration,
                    },
                )
            })
            .collect();
        Snapshot {
            jobs,
            fs: self.fs.with().clone(),
            meta: self.meta.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        }
    }

    /// The state is replaced in place: the ports keep the same maps, so they keep serving.
    pub fn restore(&self, snap: &Snapshot) {
        *self.jobs() = snap
            .jobs
            .iter()
            .map(|(key, e)| {
                (
                    *key,
                    Entry { job: Arc::new(Job::restore(e.config.clone(), e.state, e.rejection)), url_ok: e.url_ok, live: e.live, duration: e.duration },
                )
            })
            .collect();
        *self.fs.with() = snap.fs.clone();
        *self.meta.lock().unwrap_or_else(|e| e.into_inner()) = snap.meta.clone();
    }

    /// One command, through the code's real entry point.
    pub fn execute_command(&self, cmd: &Value) -> Reply {
        let body = match cmd.as_object() {
            Some(b) if b.len() == 1 => b,
            _ => return Reply::Crashed("a command has one key: create, send, env or advance".to_string()),
        };
        let (kind, body) = body.iter().next().expect("one key");
        let kind = kind.as_str();
        let body = match body.as_object() {
            Some(b) => b,
            None if kind == "advance" => return Reply::Applied,
            None => return Reply::Crashed(format!("unknown command {:?}", kind)),
        };
        let machine = match body.get("machine").and_then(|v| v.as_str()) {
            Some(m) => m,
            None => return Reply::Crashed(format!("{}.machine is not a string", kind)),
        };
        if machine != "job" {
            return Reply::Crashed(format!("no machine {}", machine));
        }
        match kind {
            "advance" => Reply::Applied,
            "env" => Reply::Crashed("no env events".to_string()),
            "create" => self.create(body),
            "send" => self.send(body),
            _ => Reply::Crashed(format!("unknown command {:?}", kind)),
        }
    }

    fn create(&self, body: &Map<String, Value>) -> Reply {
        if body.get("state").is_some() {
            return Reply::Crashed("create cannot ask for a state: a job starts new".to_string());
        }
        let key = match body.get("key").and_then(|v| v.as_i64()) {
            Some(k) => k,
            None => return Reply::Crashed("create.key is not an integer".to_string()),
        };
        let input = match body.get("input").and_then(|v| v.as_object()) {
            Some(i) => i,
            None => return Reply::Crashed("create.input is not an object".to_string()),
        };
        let output = match number(input, "output") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let url_ok = match boolean(input, "url_ok") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let live = match boolean(input, "live") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let duration = match number(input, "duration") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let max_minutes = match number(input, "max_minutes") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let retries = match number(input, "retries") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let overwrite = match boolean(input, "overwrite") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let url = if url_ok {
            format!("https://www.youtube.com/watch?v=job{:08}", key)
        } else {
            format!("https://example.com/watch?v=job{:08}", key)
        };
        let mut argv: Vec<String> = vec![
            url.clone(),
            "--out".to_string(),
            format!("out-{}.mp3", output),
            "--max-minutes".to_string(),
            max_minutes.to_string(),
            "--retries".to_string(),
            retries.to_string(),
        ];
        if overwrite {
            argv.push("--overwrite".to_string());
        }
        let config = match yt2mp3::parse_args(argv) {
            Ok(c) => c,
            Err(e) => return Reply::Crashed(format!("parse_args: {}", e)),
        };
        let mut jobs = self.jobs();
        if jobs.contains_key(&key) {
            return Reply::Crashed(format!("job/{} already exists", key));
        }
        jobs.insert(
            key,
            Entry { job: Arc::new(Job::new(config)), url_ok, live, duration },
        );
        self.meta.lock().unwrap_or_else(|e| e.into_inner()).insert(url, Meta { live, duration_minutes: duration });
        Reply::Applied
    }

    fn send(&self, body: &Map<String, Value>) -> Reply {
        let key = match body.get("key").and_then(|v| v.as_i64()) {
            Some(k) => k,
            None => return Reply::Crashed("send.key is not an integer".to_string()),
        };
        let job = match self.job(key) {
            Some(job) => job,
            None => return Reply::Refused(format!("no job/{}", key)),
        };
        let event = match body.get("event").and_then(|v| v.as_str()) {
            Some(e) => e,
            None => return Reply::Crashed("send.event is not a string".to_string()),
        };
        match event {
            "run" => {
                let payload = body.get("payload").and_then(|v| v.as_object());
                let fails = payload
                    .and_then(|p| p.get("fails"))
                    .filter(|v| v.is_i64())
                    .map(|v| v.as_i64().expect("an i64"));
                let convert_ok = payload
                    .and_then(|p| p.get("convert_ok"))
                    .filter(|v| v.is_boolean())
                    .map(|v| v.as_bool().expect("a boolean"));
                if fails.is_none() || convert_ok.is_none() {
                    return Reply::Crashed("send.payload.run needs fails and convert_ok".to_string());
                }
                match job.run(&self.ports()) {
                    Ok(_) => Reply::Applied,
                    Err(RunError::NotNew(state)) => Reply::Refused(format!("not new: {}", state.name())),
                    Err(RunError::Port(e)) => Reply::Crashed(format!("port: {}", e.0)),
                }
            }
            "interrupt" => match job.interrupt() {
                Ok(()) => Reply::Applied,
                Err(state) => Reply::Refused(format!("not new: {}", state.name())),
            },
            other => Reply::Crashed(format!("no event {}", other)),
        }
    }
}

/// The command's key, for the fakes that name the writer of an mp3.
pub fn command_key(cmd: &Value) -> i64 {
    cmd.as_object()
        .and_then(|b| b.iter().next())
        .and_then(|(_, body)| body.as_object())
        .and_then(|body| body.get("key"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0)
}

/// The event's payload, as the thread that runs the command carries it.
pub fn command_plan(cmd: &Value) -> Plan {
    let payload = cmd
        .as_object()
        .and_then(|b| b.iter().next())
        .and_then(|(_, body)| body.as_object())
        .and_then(|body| body.get("payload"))
        .and_then(|v| v.as_object());
    let mut plan = Plan::default();
    if let Some(payload) = payload {
        if let Some(f) = payload.get("fails").filter(|v| v.is_i64()) {
            plan.fails = f.as_i64().expect("an i64");
        }
        if let Some(c) = payload.get("convert_ok").filter(|v| v.is_boolean()) {
            plan.convert_ok = c.as_bool().expect("a boolean");
        }
    }
    plan
}