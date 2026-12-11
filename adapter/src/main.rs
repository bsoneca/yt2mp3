//! The spectron adapter of `yt2mp3`: the protocol loop, the session, and the held runs.
//!
//! It runs the real `yt2mp3` library and says what it did. It models nothing of the specification.

mod instance;
mod run;

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::os::fd::FromRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use instance::{command_key, command_plan, Instance, Reply};
use run::{AEvent, Ctrl, Handover, Parked, RunCtx};

const MAX: i64 = (1i64 << 53) - 1;
const IMPLEMENTATION: &str = "yt2mp3-spectron 0.1.0";
const ADAPTER_NAME: &str = "yt2mp3";
const CAPABILITIES: &[&str] = &["snapshot", "points", "fault", "pause", "batch"];

const SOURCE_FILES: &[(&str, &[u8])] = &[
    ("src/lib.rs", include_bytes!("../../src/lib.rs")),
    ("adapter/src/main.rs", include_bytes!("main.rs")),
    ("adapter/src/instance.rs", include_bytes!("instance.rs")),
    ("adapter/src/run.rs", include_bytes!("run.rs")),
];

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{:02x}", b));
    }
    out
}

fn sources() -> Map<String, Value> {
    let mut map = Map::new();
    for (name, bytes) in SOURCE_FILES {
        let mut hasher = Sha256::new();
        hasher.update(*bytes);
        map.insert((*name).to_string(), json!(hex(&hasher.finalize())));
    }
    map
}

// ---- the protocol's values

struct PErr {
    kind: &'static str,
    message: String,
}

fn bad(message: impl Into<String>) -> PErr {
    PErr { kind: "bad-request", message: message.into() }
}

fn perr(kind: &'static str, message: impl Into<String>) -> PErr {
    PErr { kind, message: message.into() }
}

fn err_reply(id: &Value, kind: &str, message: impl Into<String>) -> Value {
    json!({"id": id, "error": {"kind": kind, "message": message.into()}})
}

fn is_int(v: Option<&Value>) -> bool {
    match v {
        Some(v) => v.is_i64() && v.as_i64().is_some_and(|i| (-MAX..=MAX).contains(&i)),
        None => false,
    }
}

fn int_of(v: &Value) -> i64 {
    v.as_i64().unwrap_or(0)
}

fn is_value(v: &Value) -> bool {
    v.is_boolean() || (v.is_i64() && v.as_i64().is_some_and(|i| (-MAX..=MAX).contains(&i)))
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn check_values(where_: &str, mapping: Option<&Value>) -> Result<(), PErr> {
    let map =
        mapping.and_then(|v| v.as_object()).ok_or_else(|| bad(format!("{} is not an object", where_)))?;
    for (name, v) in map {
        if !is_value(v) {
            return Err(bad(format!("{}.{} is not an integer or a boolean", where_, name)));
        }
    }
    Ok(())
}

fn check_cmd(cmd: &Value) -> Result<(), PErr> {
    let obj =
        cmd.as_object().filter(|o| o.len() == 1).ok_or_else(|| bad("a command has one key: create, send, env or advance"))?;
    let (kind, body) = obj.iter().next().expect("one key");
    let kind = kind.as_str();
    if kind == "advance" {
        return if is_int(Some(body)) { Ok(()) } else { Err(bad("advance is not an integer")) };
    }
    let body = body.as_object().ok_or_else(|| bad(format!("unknown command {:?}", kind)))?;
    if !body.get("machine").is_some_and(|v| v.is_string()) {
        return Err(bad(format!("{}.machine is not a string", kind)));
    }
    let key = body.get("key");
    if !is_int(key) || !key.is_some_and(|k| -2i64.pow(31) <= int_of(k) && int_of(k) < 2i64.pow(31)) {
        return Err(bad(format!("{}.key is not an integer of 32 bits", kind)));
    }
    if kind == "create" {
        check_values("create.input", body.get("input"))?;
        if let Some(state) = body.get("state") {
            if !state.is_string() {
                return Err(bad("create.state is not a string"));
            }
        }
        return Ok(());
    }
    if !body.get("event").is_some_and(|v| v.is_string()) {
        return Err(bad(format!("{}.event is not a string", kind)));
    }
    if kind == "send" {
        check_values("send.payload", body.get("payload"))?;
    }
    Ok(())
}

// ---- an item

enum From {
    Current,
    Handle(i64),
}

enum Points {
    None,
    Record,
    Fail(i64),
}

enum Observe {
    /// absent or true: the whole world
    Whole,
    /// false: no world
    Off,
    /// "changes": this adapter does not declare it
    Changes,
}

struct Item {
    from: From,
    cmd: Value,
    variant: String,
    now: i64,
    points: Points,
    observe: Observe,
    observe_calls: bool,
    keep: bool,
    fingerprint: bool,
}

fn check_item(item: &Value, label: &str, caps: &[String]) -> Result<Item, PErr> {
    let fail = |message: String| bad(format!("{}: {}", label, message));
    let obj = item.as_object().ok_or_else(|| fail("an item is an object".to_string()))?;
    let from = match obj.get("from") {
        Some(Value::String(s)) if s == "current" => From::Current,
        Some(v) if is_int(Some(v)) => From::Handle(int_of(v)),
        _ => return Err(fail("from is a handle or \"current\"".to_string())),
    };
    let cmd = obj
        .get("cmd")
        .ok_or_else(|| fail("a command has one key: create, send, env or advance".to_string()))?;
    check_cmd(cmd).map_err(|e| fail(e.message))?;
    let variant = match obj.get("variant").cloned().unwrap_or(Value::String(String::new())) {
        Value::String(s) => s,
        _ => return Err(fail("variant is a string".to_string())),
    };
    let now = match obj.get("now") {
        Some(v) if is_int(Some(v)) && (0..=(1i64 << 31) - 1).contains(&int_of(v)) => int_of(v),
        _ => return Err(fail("now is an integer from 0 to 2^31 - 1".to_string())),
    };
    let points = match obj.get("points").cloned().unwrap_or(Value::String("none".to_string())) {
        Value::String(s) if s == "none" => Points::None,
        Value::String(s) if s == "record" => Points::Record,
        Value::Object(p)
            if p.len() == 1 && is_int(p.get("fail")) && int_of(p.get("fail").expect("checked")) >= 1 =>
        {
            Points::Fail(int_of(p.get("fail").expect("checked")))
        }
        _ => return Err(fail("points is none, record or {fail: k} with k from 1".to_string())),
    };
    let observe = match obj.get("observe") {
        None | Some(Value::Null) | Some(Value::Bool(true)) => Observe::Whole,
        Some(Value::Bool(false)) => Observe::Off,
        Some(Value::String(s)) if s == "changes" => Observe::Changes,
        _ => return Err(fail("observe is false, \"changes\" or absent".to_string())),
    };
    if !matches!(points, Points::None) && !caps.iter().any(|c| c == "points") {
        return Err(perr("unsupported", format!("{}: this adapter does not declare points", label)));
    }
    if matches!(points, Points::Fail(_)) && !caps.iter().any(|c| c == "fault") {
        return Err(perr("unsupported", format!("{}: this adapter does not declare fault", label)));
    }
    if matches!(observe, Observe::Changes) && !caps.iter().any(|c| c == "changes") {
        return Err(perr("unsupported", format!("{}: this adapter does not declare changes", label)));
    }
    Ok(Item {
        from,
        cmd: cmd.clone(),
        variant,
        now,
        points,
        observe,
        observe_calls: truthy(obj.get("observeCalls")),
        keep: truthy(obj.get("keep")),
        fingerprint: truthy(obj.get("fingerprint")),
    })
}

// ---- a command's thread

/// Sends when the thread ends, however it ends, so that no wait is blind.
struct DoneGuard(Option<Sender<()>>);

impl Drop for DoneGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(());
        }
    }
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        return (*s).to_string();
    }
    if let Some(s) = payload.downcast_ref::<String>() {
        return s.clone();
    }
    "the code panicked".to_string()
}

fn reply_of(out: Result<Reply, Box<dyn std::any::Any + Send>>) -> Value {
    match out {
        Ok(reply) => reply.to_json(),
        Err(payload) => {
            if payload.downcast_ref::<run::AbortRun>().is_some() {
                Reply::Aborted("given up at the held call".to_string()).to_json()
            } else {
                Reply::Crashed(format!("panic: {}", panic_message(payload.as_ref()))).to_json()
            }
        }
    }
}

/// The command, and where it says what it did.
struct Command {
    inst: Arc<Instance>,
    cmd: Value,
    key: i64,
    plan: run::Plan,
}

struct Channels {
    ev: Sender<AEvent>,
    done: Sender<()>,
}

/// Runs one command on a thread of its own, so that its thread locals never reach another command.
fn spawn_command(command: Command, ctx: Option<Arc<RunCtx>>, channels: Channels, alive: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let _done = DoneGuard(Some(channels.done));
        run::set_current_key(command.key);
        run::set_plan(command.plan);
        run::set_run(ctx);
        let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| command.inst.execute_command(&command.cmd)));
        let reply = reply_of(out);
        run::set_run(None);
        alive.store(false, Ordering::SeqCst);
        let _ = channels.ev.send(AEvent::Reply(reply));
    })
}

struct Spawned {
    ev: Receiver<AEvent>,
    done: Receiver<()>,
    alive: Arc<AtomicBool>,
    handle: std::thread::JoinHandle<()>,
}

fn wait_reply(rx: &mut Receiver<AEvent>, deadline: Instant) -> Option<Value> {
    loop {
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        match rx.recv_timeout(deadline - now) {
            Ok(AEvent::Reply(reply)) => return Some(reply),
            Ok(AEvent::Parked(_)) => continue,
            Err(RecvTimeoutError::Timeout) => return None,
            Err(RecvTimeoutError::Disconnected) => return None,
        }
    }
}

fn wait_end(rx: &Receiver<()>, deadline: Instant) -> bool {
    let now = Instant::now();
    if now >= deadline {
        return false;
    }
    match rx.recv_timeout(deadline - now) {
        Ok(()) => true,
        Err(RecvTimeoutError::Timeout) => false,
        Err(RecvTimeoutError::Disconnected) => true,
    }
}

/// A command B runs beside a held A: its own thread, its own key and plan, and no run context.
struct BBeside {
    ev: Receiver<AEvent>,
    done: Receiver<()>,
    alive: Arc<AtomicBool>,
}

impl BBeside {
    fn still_running(&self) -> bool {
        self.done.try_recv().is_err() && self.alive.load(Ordering::SeqCst)
    }
}

// ---- a held run

struct Held {
    number: i64,
    /// the handle A was started from, when there is one: the run may still need it
    origin: Option<i64>,
    hang: Duration,
    ctx: Arc<RunCtx>,
    parked: Parked,
    a_ev: Receiver<AEvent>,
    a_done: Receiver<()>,
    a_ctrl: Option<Sender<Ctrl>>,
    b: Option<BBeside>,
}

struct Unwind<'a> {
    a_done: &'a Receiver<()>,
    a_ctrl: Option<&'a Sender<Ctrl>>,
    b: Option<&'a BBeside>,
    hang: Duration,
}

// ---- the session

struct Session {
    inst: Option<Arc<Instance>>,
    caps: Vec<String>,
    snaps: HashMap<i64, (instance::Snapshot, Option<Value>)>,
    next_snap: i64,
    current_world: Option<Value>,
    held: Option<Held>,
    hello_done: bool,
    program: Option<Value>,
}

impl Session {
    fn new() -> Session {
        Session {
            inst: None,
            caps: Vec::new(),
            snaps: HashMap::new(),
            next_snap: 1,
            current_world: None,
            held: None,
            hello_done: false,
            program: None,
        }
    }

    fn inst(&self) -> Result<Arc<Instance>, PErr> {
        self.inst.clone().ok_or_else(|| bad("no adapter is open"))
    }

    fn world(&self) -> Value {
        self.inst.as_ref().expect("an open adapter").world()
    }

    fn new_handle(&mut self, world: Option<Value>) -> i64 {
        let handle = self.next_snap;
        self.next_snap += 1;
        let state = self.inst.as_ref().expect("an open adapter").snapshot();
        self.snaps.insert(handle, (state, world));
        handle
    }

    fn no_held(&self, op: &str) -> Result<(), PErr> {
        if self.held.is_some() {
            return Err(bad(format!("{} while a run is held", op)));
        }
        Ok(())
    }

    fn restore(&mut self, from: &From, label: &str) -> Result<(), PErr> {
        match from {
            From::Current => Ok(()),
            From::Handle(handle) => {
                let (state, world) = match self.snaps.get(handle) {
                    Some(entry) => entry.clone(),
                    None => return Err(perr("not-found", format!("{}: no snapshot {}", label, handle))),
                };
                self.inst.as_ref().expect("an open adapter").restore(&state);
                self.current_world = world;
                Ok(())
            }
        }
    }

    /// The observation, the fingerprint and the kept handle of a result.
    fn observe_into(
        &mut self,
        res: &mut Map<String, Value>,
        observe: &Observe,
        keep: bool,
        fingerprint: bool,
    ) -> Result<(), PErr> {
        if matches!(observe, Observe::Changes) {
            return Err(perr("unsupported", "this adapter does not declare changes"));
        }
        let mut world: Option<Value> = None;
        if !matches!(observe, Observe::Off) || keep {
            world = if matches!(observe, Observe::Off) { None } else { Some(self.world()) };
        }
        if !matches!(observe, Observe::Off) {
            res.insert("observe".to_string(), world.clone().expect("the whole world"));
        }
        self.current_world = world.clone();
        if fingerprint {
            res.insert("fingerprint".to_string(), json!(""));
        }
        if keep {
            let snap = self.new_handle(world);
            res.insert("snap".to_string(), json!(snap));
        }
        Ok(())
    }

    fn item_ctx(&self, item: &Item) -> Option<Arc<RunCtx>> {
        let inst = self.inst.as_ref().expect("an open adapter").clone();
        match &item.points {
            Points::None => None,
            Points::Record => Some(Arc::new(RunCtx::new(inst, None, None, true, item.observe_calls))),
            Points::Fail(k) => Some(Arc::new(RunCtx::new(inst, Some(*k), None, true, item.observe_calls))),
        }
    }

    fn spawn_item(&self, item: &Item, ctx: Option<Arc<RunCtx>>) -> Spawned {
        let (ev_tx, ev_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let alive = Arc::new(AtomicBool::new(true));
        let cmd = item.cmd.clone();
        let command = Command {
            inst: self.inst.as_ref().expect("an open adapter").clone(),
            cmd,
            key: command_key(&item.cmd),
            plan: command_plan(&item.cmd),
        };
        let handle = spawn_command(command, ctx, Channels { ev: ev_tx, done: done_tx }, alive.clone());
        Spawned { ev: ev_rx, done: done_rx, alive, handle }
    }

    /// One item: restore, give the command to the code, say what it did.
    fn item(&mut self, item: &Item) -> Result<Value, PErr> {
        self.restore(&item.from, "item")?;
        let _ = (&item.variant, item.now); // the code has no clock, and takes no variant
        let ctx = self.item_ctx(item);
        let Spawned { mut ev, done, alive: _, handle } = self.spawn_item(item, ctx.clone());
        let reply = wait_reply(&mut ev, Instant::now() + Duration::from_secs(60))
            .unwrap_or(json!({"kind": "crashed", "why": "the command's thread ended without a reply"}));
        let _ = handle.join();
        let _ = done.recv();
        let mut res = Map::new();
        res.insert("reply".to_string(), reply);
        if let Some(ctx) = &ctx {
            res.insert("calls".to_string(), json!(ctx.calls()));
            if let Some(label) = ctx.injected() {
                res.insert("injected".to_string(), json!(label));
            }
        }
        self.observe_into(&mut res, &item.observe, item.keep, item.fingerprint)?;
        Ok(Value::Object(res))
    }

    // ---- the ops

    fn op_hello(&mut self, req: &Value) -> Result<Value, PErr> {
        let protocol = req.get("protocol").and_then(|v| v.as_str()).unwrap_or("");
        let ok = protocol.strip_prefix("spectron-adapter/1").is_some_and(|rest| {
            rest.is_empty() || rest.strip_prefix('.').is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
        });
        if !ok {
            return Err(bad(format!("this adapter speaks spectron-adapter/1, not {:?}", protocol)));
        }
        self.program = req.get("program").cloned();
        self.hello_done = true;
        let mut entry = Map::new();
        entry.insert("capabilities".to_string(), json!(CAPABILITIES));
        entry.insert("mutants".to_string(), json!([]));
        entry.insert("sources".to_string(), json!(sources()));
        let mut adapters = Map::new();
        adapters.insert(ADAPTER_NAME.to_string(), Value::Object(entry));
        let mut reply = Map::new();
        reply.insert("protocol".to_string(), json!("spectron-adapter/1"));
        reply.insert("implementation".to_string(), json!(IMPLEMENTATION));
        reply.insert("adapters".to_string(), Value::Object(adapters));
        if let Some(program) = self.program.clone() {
            reply.insert("program".to_string(), program);
        }
        Ok(Value::Object(reply))
    }

    fn op_open(&mut self, req: &Value) -> Result<Value, PErr> {
        self.no_held("open")?;
        let name = req.get("adapter").and_then(|v| v.as_str()).unwrap_or("");
        if name != ADAPTER_NAME {
            return Err(perr(
                "not-found",
                format!("no adapter {:?}; this process serves {}", name, ADAPTER_NAME),
            ));
        }
        if let Some(mutant) = req.get("mutant") {
            return Err(perr("not-found", format!("adapter {} has no mutant {:?}", ADAPTER_NAME, mutant)));
        }
        self.caps = CAPABILITIES.iter().map(|c| c.to_string()).collect();
        self.inst = Some(Instance::new());
        self.snaps = HashMap::new();
        self.current_world = None;
        Ok(json!({"ok": true}))
    }

    fn op_reset(&mut self) -> Result<Value, PErr> {
        let inst = self.inst()?;
        self.no_held("reset")?;
        inst.reset();
        self.snaps = HashMap::new();
        let world = self.world();
        self.current_world = Some(world.clone());
        let snap = self.new_handle(Some(world.clone()));
        Ok(json!({"snap": snap, "fingerprint": "", "observe": world}))
    }

    fn op_observe(&mut self) -> Result<Value, PErr> {
        self.inst()?;
        let world = self.world();
        self.current_world = Some(world.clone());
        Ok(json!({"observe": world}))
    }

    fn op_variants(&mut self) -> Result<Value, PErr> {
        self.inst()?;
        Err(perr("unsupported", "this adapter does not declare variants"))
    }

    fn op_steps(&mut self, req: &Value) -> Result<Value, PErr> {
        self.inst()?;
        let items = req.get("items").and_then(|v| v.as_array()).ok_or_else(|| bad("items is a list"))?;
        let release = match req.get("release") {
            None => Vec::new(),
            Some(r) => {
                let list = r.as_array().ok_or_else(|| bad("release is a list of handles"))?;
                if !list.iter().all(|h| is_int(Some(h))) {
                    return Err(bad("release is a list of handles"));
                }
                list.iter().map(int_of).collect::<Vec<i64>>()
            }
        };
        if self.held.is_some() {
            return self.steps_while_held(items, &release);
        }
        let caps = self.caps.clone();
        let mut results = Vec::new();
        for (i, item) in items.iter().enumerate() {
            let spec = check_item(item, &format!("item {}", i), &caps)?;
            results.push(self.item(&spec)?);
        }
        for handle in release {
            self.snaps.remove(&handle);
        }
        Ok(json!({"results": results}))
    }

    /// B, run beside a held A: one item, from current, points none, without keep.
    fn steps_while_held(&mut self, items: &[Value], release: &[i64]) -> Result<Value, PErr> {
        if items.len() != 1 || items[0].as_object().is_none() {
            return Err(bad("while a run is held a steps is one item"));
        }
        let item = items[0].as_object().expect("an object");
        if item.get("from").and_then(|v| v.as_str()) != Some("current")
            || item.get("points").and_then(|v| v.as_str()).unwrap_or("none") != "none"
            || truthy(item.get("keep"))
        {
            return Err(bad("while a run is held the item is from \"current\", points none, without keep"));
        }
        if let Some(origin) = self.held.as_ref().expect("a held run").origin {
            if release.contains(&origin) {
                return Err(bad(format!("the handle {} is the one the held run was started from", origin)));
            }
        }
        if self.held.as_ref().expect("a held run").b.is_some() {
            return Err(bad("a command is already running beside the held run"));
        }
        let caps = self.caps.clone();
        let spec = check_item(&items[0], "item 0", &caps)?;
        let hang = self.held.as_ref().expect("a held run").hang;
        let started = Instant::now();
        let Spawned { mut ev, done, alive, handle } = self.spawn_item(&spec, None);
        match wait_reply(&mut ev, started + hang) {
            Some(reply) => {
                let _ = handle.join();
                let _ = done.recv();
                let mut res = Map::new();
                res.insert("reply".to_string(), reply);
                self.observe_into(&mut res, &spec.observe, false, spec.fingerprint)?;
                for handle in release {
                    self.snaps.remove(handle);
                }
                Ok(json!({"results": [Value::Object(res)]}))
            }
            None => {
                self.held.as_mut().expect("a held run").b = Some(BBeside { ev, done, alive });
                Ok(json!({"blocked": {"afterMs": started.elapsed().as_millis() as i64}}))
            }
        }
    }

    fn op_release(&mut self, req: &Value) -> Result<Value, PErr> {
        self.inst()?;
        let snaps = req.get("snaps").and_then(|v| v.as_array()).ok_or_else(|| bad("snaps is a list of handles"))?;
        if !snaps.iter().all(|h| is_int(Some(h))) {
            return Err(bad("snaps is a list of handles"));
        }
        let handles = snaps.iter().map(int_of).collect::<Vec<i64>>();
        if let Some(origin) = self.held.as_ref().and_then(|held| held.origin) {
            if handles.contains(&origin) {
                return Err(bad(format!("the handle {} is the one the held run was started from", origin)));
            }
        }
        for handle in handles {
            self.snaps.remove(&handle);
        }
        Ok(json!({"ok": true}))
    }

    fn held_run(&self, req: &Value) -> Result<i64, PErr> {
        self.inst()?;
        let number = req.get("run");
        if !is_int(number) {
            return Err(bad("run is an integer"));
        }
        let number = int_of(number.expect("an integer"));
        match &self.held {
            Some(held) if held.number == number => Ok(number),
            _ => Err(perr("not-found", format!("no run {} is held", number))),
        }
    }

    fn op_start(&mut self, req: &Value) -> Result<Value, PErr> {
        self.inst()?;
        if !self.caps.iter().any(|c| c == "pause") {
            return Err(perr("unsupported", "this adapter does not declare pause"));
        }
        self.no_held("start")?;
        let number = req.get("run");
        if !is_int(number) {
            return Err(bad("run is an integer"));
        }
        let number = int_of(number.expect("an integer"));
        let probe = json!({
            "from": req.get("from"),
            "cmd": req.get("cmd"),
            "variant": req.get("variant"),
            "now": req.get("now"),
        });
        let caps = self.caps.clone();
        let item = check_item(&probe, "start", &caps)?;
        let park = req.get("park");
        if !is_int(park) || int_of(park.expect("an integer")) < 1 {
            return Err(bad("park is an integer from 1"));
        }
        let park = int_of(park.expect("an integer"));
        let hang_ms = req.get("hangMs").cloned().unwrap_or(json!(2000));
        if !is_int(Some(&hang_ms)) || int_of(&hang_ms) < 1 {
            return Err(bad("hangMs is an integer from 1"));
        }
        let hang = Duration::from_millis(int_of(&hang_ms) as u64);
        let origin = match &item.from {
            From::Current => None,
            From::Handle(handle) => Some(*handle),
        };
        self.restore(&item.from, "start")?;
        let _ = (&item.variant, item.now);
        let inst = self.inst.as_ref().expect("an open adapter").clone();
        let (ev_tx, ev_rx) = mpsc::channel();
        let (ctrl_tx, ctrl_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let mut ctx = RunCtx::new(inst.clone(), None, Some(park), false, false);
        ctx.set_handover(Handover { event_tx: ev_tx.clone(), ctrl_rx: Mutex::new(ctrl_rx) });
        let ctx = Arc::new(ctx);
        let alive = Arc::new(AtomicBool::new(true));
        let command = Command {
            inst,
            cmd: item.cmd.clone(),
            key: command_key(&item.cmd),
            plan: command_plan(&item.cmd),
        };
        let _handle = spawn_command(command, Some(ctx.clone()), Channels { ev: ev_tx, done: done_tx }, alive);
        let started = Instant::now();
        let ev = ev_rx;
        match ev.recv_timeout(hang) {
            Ok(AEvent::Parked(parked)) => {
                self.current_world = Some(parked.world.clone());
                self.held = Some(Held {
                    number,
                    origin,
                    hang,
                    ctx: ctx.clone(),
                    parked: parked.clone(),
                    a_ev: ev,
                    a_done: done_rx,
                    a_ctrl: Some(ctrl_tx),
                    b: None,
                });
                return Ok(json!({
                    "run": number,
                    "parked": {"label": parked.label, "call": parked.call},
                    "observe": parked.world,
                }));
            }
            Ok(AEvent::Reply(reply)) => {
                return Ok(json!({"run": number, "finished": {"reply": reply, "calls": ctx.count()}}));
            }
            Err(_) => {}
        }
        let held = Held {
            number,
            origin,
            hang,
            ctx,
            parked: Parked { label: String::new(), call: 0, world: json!({"rows": {}, "outbox": []}) },
            a_ev: ev,
            a_done: done_rx,
            a_ctrl: Some(ctrl_tx),
            b: None,
        };
        let leaked = self.unwind(Unwind {
            a_done: &held.a_done,
            a_ctrl: held.a_ctrl.as_ref(),
            b: held.b.as_ref(),
            hang,
        });
        Ok(json!({
            "run": number,
            "hung": {"who": "A", "afterMs": started.elapsed().as_millis() as i64, "leaked": leaked},
        }))
    }

    fn op_resume(&mut self, req: &Value) -> Result<Value, PErr> {
        if let Some(observe) = req.get("observe") {
            if !observe.is_boolean() {
                return Err(bad("resume's observe is false or absent: the world after a held run is observed in full"));
            }
        }
        let number = self.held_run(req)?;
        let mut held = self.held.take().expect("a held run");
        let observe = if req.get("observe").and_then(|v| v.as_bool()) == Some(false) { Observe::Off } else { Observe::Whole };
        let observe_calls = truthy(req.get("observeCalls"));
        if observe_calls {
            // the world before the held call: the one B left, or, when B is blocked, the one A was held in
            let parked = held.parked.clone();
            let world = if held.b.is_some() { parked.world.clone() } else { self.world() };
            held.ctx.seed_parked_call(&parked, world);
            held.ctx.start_recording();
        }
        let ctx = held.ctx.clone();
        let hang = held.hang;
        if let Some(tx) = held.a_ctrl.as_ref() {
            let _ = tx.send(Ctrl::Resume);
        }
        let started = Instant::now();
        let mut a_ev = held.a_ev;
        let reply = match wait_reply(&mut a_ev, started + hang) {
            Some(reply) => reply,
            None => {
                let leaked = self.unwind(Unwind {
                    a_done: &held.a_done,
                    a_ctrl: held.a_ctrl.as_ref(),
                    b: held.b.as_ref(),
                    hang,
                });
                return Ok(json!({
                    "run": number,
                    "hung": {"who": "A", "afterMs": started.elapsed().as_millis() as i64, "leaked": leaked},
                }));
            }
        };
        let mut b_reply: Option<Value> = None;
        if let Some(mut b) = held.b.take() {
            let started_b = Instant::now();
            match wait_reply(&mut b.ev, started_b + hang) {
                Some(reply) => b_reply = Some(reply),
                None => {
                    let leaked = self.unwind(Unwind {
                        a_done: &held.a_done,
                        a_ctrl: held.a_ctrl.as_ref(),
                        b: Some(&b),
                        hang,
                    });
                    return Ok(json!({
                        "run": number,
                        "hung": {"who": "B", "afterMs": started_b.elapsed().as_millis() as i64, "leaked": leaked},
                    }));
                }
            }
        }
        let mut res = Map::new();
        res.insert("reply".to_string(), reply);
        if observe_calls {
            res.insert("calls".to_string(), json!(ctx.calls()));
        }
        self.observe_into(&mut res, &observe, truthy(req.get("keep")), truthy(req.get("fingerprint")))?;
        if let Some(reply) = b_reply {
            res.insert("b".to_string(), json!({"reply": reply}));
        }
        Ok(json!({"run": number, "finished": Value::Object(res)}))
    }

    fn op_abort(&mut self, req: &Value) -> Result<Value, PErr> {
        let number = self.held_run(req)?;
        let held = self.held.take().expect("a held run");
        let leaked = self.unwind(Unwind {
            a_done: &held.a_done,
            a_ctrl: held.a_ctrl.as_ref(),
            b: held.b.as_ref(),
            hang: held.hang,
        });
        let mut reply = Map::new();
        reply.insert("run".to_string(), json!(number));
        reply.insert("ok".to_string(), json!(true));
        if leaked {
            reply.insert("leaked".to_string(), json!(true));
        }
        Ok(Value::Object(reply))
    }

    fn op_bye(&mut self) -> Result<Value, PErr> {
        if let Some(held) = self.held.take() {
            self.unwind(Unwind {
                a_done: &held.a_done,
                a_ctrl: held.a_ctrl.as_ref(),
                b: held.b.as_ref(),
                hang: held.hang,
            });
        }
        Ok(json!({"ok": true}))
    }

    /// Gives a run up: A leaves its call without making it, then B. True when something could not be ended.
    fn unwind(&mut self, unwinding: Unwind) -> bool {
        if let Some(tx) = unwinding.a_ctrl {
            let _ = tx.send(Ctrl::Abort);
        }
        let deadline = Instant::now() + unwinding.hang.max(Duration::from_millis(1000));
        let mut leaked = !wait_end(unwinding.a_done, deadline);
        if let Some(b) = unwinding.b {
            if b.still_running() {
                leaked = true;
            }
        }
        leaked
    }

    // ---- the loop

    fn handle(&mut self, line: &str) -> (Option<Value>, bool) {
        if line.trim().is_empty() {
            return (None, false);
        }
        let req: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => {
                return (
                    Some(err_reply(&json!(null), "bad-request", format!("not a JSON line: {}", e))),
                    false,
                )
            }
        };
        if !req.is_object() || !is_int(req.get("id")) {
            return (
                Some(err_reply(&json!(null), "bad-request", "a request is an object with an integer id")),
                false,
            );
        }
        let rid = req.get("id").expect("an object").clone();
        let op = req.get("op");
        let op = match op.and_then(|v| v.as_str()) {
            Some(s) if s != "decide" => s.to_string(),
            _ => return (Some(err_reply(&rid, "unsupported", format!("the op {:?} is not served", op))), false),
        };
        if op != "hello" && !self.hello_done {
            return (Some(err_reply(&rid, "bad-request", format!("{} before hello", op))), false);
        }
        let result = match op.as_str() {
            "hello" => self.op_hello(&req),
            "open" => self.op_open(&req),
            "reset" => self.op_reset(),
            "observe" => self.op_observe(),
            "variants" => self.op_variants(),
            "steps" => self.op_steps(&req),
            "release" => self.op_release(&req),
            "start" => self.op_start(&req),
            "resume" => self.op_resume(&req),
            "abort" => self.op_abort(&req),
            "bye" => self.op_bye(),
            other => Err(perr("unsupported", format!("the op {:?} is not served", other))),
        };
        match result {
            Ok(mut reply) => {
                if let Some(map) = reply.as_object_mut() {
                    map.insert("id".to_string(), rid);
                }
                (Some(reply), op == "bye")
            }
            Err(e) => (Some(err_reply(&rid, e.kind, e.message)), false),
        }
    }
}

// ---- the channel

enum Reader {
    Stdio(std::io::Stdin),
    File(std::io::BufReader<std::fs::File>),
}

impl Reader {
    fn read_line(&mut self, out: &mut String) -> std::io::Result<usize> {
        match self {
            Reader::Stdio(s) => s.read_line(out),
            Reader::File(f) => f.read_line(out),
        }
    }
}

/// Ends the adapter when the tool ends, even while the code under test is running or hung.
fn watch_parent() {
    let hint: Option<i32> = std::env::var("SPECTRON_ADAPTER_PARENT")
        .ok()
        .and_then(|v| {
            if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) {
                v.parse().ok()
            } else {
                None
            }
        })
        .filter(|v| *v > 0);
    let start_parent = unsafe { libc::getppid() };
    let parent = hint.unwrap_or(start_parent);
    // the tool is the direct parent only when it started the adapter itself
    let direct = hint.is_some() && start_parent == hint.expect("a hint");
    std::thread::spawn(move || loop {
        let gone = if hint.is_none() {
            (unsafe { libc::getppid() }) != parent
        } else if unsafe { libc::kill(parent, 0) } != 0 {
            std::io::Error::last_os_error().raw_os_error() != Some(libc::EPERM)
        } else {
            direct && (unsafe { libc::getppid() }) != parent
        };
        if gone {
            std::process::exit(0);
        }
        std::thread::sleep(Duration::from_millis(100));
    });
}

fn main() {
    // the parent is watched before the channel is opened: a named pipe's open waits for the tool
    watch_parent();
    let (mut reader, mut out): (Reader, Box<dyn Write>) = match (
        std::env::var("SPECTRON_ADAPTER_REQUESTS").ok().filter(|v| !v.is_empty()),
        std::env::var("SPECTRON_ADAPTER_REPLIES").ok().filter(|v| !v.is_empty()),
    ) {
        (Some(requests), Some(replies)) => (
            Reader::File(std::io::BufReader::new(std::fs::File::open(requests).expect("the requests pipe"))),
            Box::new(std::fs::File::create(replies).expect("the replies pipe")),
        ),
        _ => {
            // the protocol keeps the original stdout; anything the code prints goes to stderr
            let saved = unsafe { libc::dup(1) };
            if saved < 0 {
                std::process::exit(2);
            }
            unsafe { libc::dup2(2, 1) };
            (Reader::Stdio(std::io::stdin()), Box::new(unsafe { std::fs::File::from_raw_fd(saved) }))
        }
    };
    let mut session = Session::new();
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => std::process::exit(0),
            Ok(_) => {}
            Err(e) => {
                eprintln!("yt2mp3-spectron: cannot read a request: {}", e);
                std::process::exit(0);
            }
        }
        let (reply, bye) = session.handle(&line);
        if let Some(reply) = reply {
            let mut text = serde_json::to_string(&reply).expect("a reply is a value");
            text.push('\n');
            if out.write_all(text.as_bytes()).is_err() || out.flush().is_err() {
                std::process::exit(0);
            }
            if bye {
                std::process::exit(0);
            }
        }
    }
}