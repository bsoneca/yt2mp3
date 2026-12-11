//! The interception of a command's outside calls, and the hand-over that holds a command before one.
//!
//! A command runs on a thread of its own. The thread carries the command's outside-call context in thread
//! locals: the run (counting, recording, failing the k-th call, holding before one) and the event's payload.
//! A port method's first statement is `hook`, which does nothing when no run is being served.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};

use serde_json::{json, Map, Value};
use yt2mp3::PortError;

use crate::instance::Instance;

/// The event's payload as the fakes read it: `fails` download attempts fail before one succeeds.
#[derive(Clone, Copy, Debug)]
pub struct Plan {
    pub fails: i64,
    pub convert_ok: bool,
    pub failed_so_far: i64,
}

impl Default for Plan {
    fn default() -> Self {
        Plan { fails: 0, convert_ok: true, failed_so_far: 0 }
    }
}

thread_local! {
    static RUN: std::cell::RefCell<Option<Arc<RunCtx>>> = const { std::cell::RefCell::new(None) };
    static CURRENT_KEY: std::cell::RefCell<i64> = const { std::cell::RefCell::new(0) };
    static PLAN: std::cell::RefCell<Option<Plan>> = const { std::cell::RefCell::new(None) };
}

pub fn set_current_key(key: i64) {
    CURRENT_KEY.with(|k| *k.borrow_mut() = key);
}

pub fn current_key() -> i64 {
    CURRENT_KEY.with(|k| *k.borrow())
}

pub fn set_plan(plan: Plan) {
    PLAN.with(|p| *p.borrow_mut() = Some(plan));
}

pub fn set_run(ctx: Option<Arc<RunCtx>>) {
    RUN.with(|r| *r.borrow_mut() = ctx);
}

pub fn plan() -> Plan {
    PLAN.with(|p| p.borrow().unwrap_or_default())
}

/// Reads and writes the thread's plan, without holding it across anything else.
pub fn with_plan<R>(f: impl FnOnce(&mut Plan) -> R) -> R {
    PLAN.with(|p| {
        let mut guard = p.borrow_mut();
        if guard.is_none() {
            *guard = Some(Plan::default());
        }
        f(guard.as_mut().unwrap())
    })
}

/// The command was given up at its held call: it ends without making it.
pub struct AbortRun;

/// What one command being run needs to know about its outside calls.
pub struct RunCtx {
    inst: Arc<Instance>,
    /// the k-th call is made to fail before it reaches the outside
    fail: Option<i64>,
    /// the k-th call holds the command before it is made
    park: Option<i64>,
    /// record the calls, in order
    record: AtomicBool,
    /// each recorded call carries the world before it
    observe_calls: AtomicBool,
    state: Mutex<RunState>,
    /// a held run: told of the call it is held before, and resumed or given up through this
    handover: Option<Handover>,
}

#[derive(Default)]
struct RunState {
    count: i64,
    calls: Vec<Value>,
    injected: Option<String>,
    /// a failure was injected: nothing after it is recorded or failed again
    stopped: bool,
}

/// The two ends of the hand-over of a held command.
pub struct Handover {
    pub event_tx: Sender<AEvent>,
    pub ctrl_rx: Mutex<Receiver<Ctrl>>,
}

#[derive(Clone, Debug)]
pub struct Parked {
    pub label: String,
    pub call: i64,
    pub world: Value,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Ctrl {
    Resume,
    Abort,
}

impl RunCtx {
    pub fn new(
        inst: Arc<Instance>,
        fail: Option<i64>,
        park: Option<i64>,
        record: bool,
        observe_calls: bool,
    ) -> RunCtx {
        RunCtx {
            inst,
            fail,
            park,
            record: AtomicBool::new(record),
            observe_calls: AtomicBool::new(observe_calls),
            state: Mutex::new(RunState::default()),
            handover: None,
        }
    }

    pub fn set_handover(&mut self, handover: Handover) {
        self.handover = Some(handover);
    }

    pub fn start_recording(&self) {
        self.record.store(true, Ordering::SeqCst);
        self.observe_calls.store(true, Ordering::SeqCst);
    }

    /// The calls recorded so far, and the label of the call that was made to fail.
    pub fn calls(&self) -> Vec<Value> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).calls.clone()
    }

    pub fn injected(&self) -> Option<String> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).injected.clone()
    }

    pub fn count(&self) -> i64 {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).count
    }

    /// Seeds `calls` with the call the command is held before: the held run's calls begin there.
    pub fn seed_parked_call(&self, parked: &Parked, observe: Value) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.calls = vec![json!({"label": parked.label, "observe": observe})];
    }

    fn enter(&self, label: &str) -> Result<(), PortError> {
        let observe = if self.observe_calls.load(Ordering::SeqCst) {
            Some(self.inst.world())
        } else {
            None
        };
        let (count, park_now) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.count += 1;
            let count = state.count;
            if self.record.load(Ordering::SeqCst) && !state.stopped {
                let mut entry = Map::new();
                entry.insert("label".to_string(), json!(label));
                if let Some(w) = observe {
                    entry.insert("observe".to_string(), w);
                }
                state.calls.push(Value::Object(entry));
            }
            (count, self.park == Some(count))
        };
        if self.fail == Some(count) {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.injected = Some(label.to_string());
            state.stopped = true;
            return Err(PortError("injected".to_string()));
        }
        if park_now {
            let parked = Parked { label: label.to_string(), call: count, world: self.inst.world() };
            if let Some(handover) = &self.handover {
                let _ = handover.event_tx.send(AEvent::Parked(parked));
            }
            let resumed = match &self.handover {
                Some(handover) => matches!(handover.ctrl_rx.lock().unwrap_or_else(|e| e.into_inner()).recv(), Ok(Ctrl::Resume)),
                None => false,
            };
            if !resumed {
                // the command is given up: it ends without making the call, and the panic cannot be
                // caught as an ordinary failure of the command
                std::panic::resume_unwind(Box::new(AbortRun));
            }
        }
        Ok(())
    }
}

/// A port method's first statement: reports the call to the run being served. With no run being served
/// (a plain run, and a command B running beside a held A) it does nothing.
pub fn hook(label: &str) -> Result<(), PortError> {
    let ctx = RUN.with(|r| r.borrow().clone());
    match ctx {
        None => Ok(()),
        Some(ctx) => ctx.enter(label),
    }
}

/// One message of a command's thread: held before a call, or the reply it ended with.
#[derive(Clone, Debug)]
pub enum AEvent {
    Parked(Parked),
    Reply(Value),
}