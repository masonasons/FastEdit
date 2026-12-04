//! Linux: input devices, system audio and applications through the
//! PulseAudio client API, which PipeWire serves (pipewire-pulse) and
//! PulseAudio itself serves elsewhere.
//!
//! Every call talks to the server through its own mainloop and context:
//! [`sources`] and [`support`] connect, ask, and disconnect; each open
//! capture runs a thread that owns its mainloop, context and streams for the
//! capture's life. That is what PulseAudio's "threaded mainloop" is (a plain
//! mainloop run on a thread of its own), done by hand so every PulseAudio
//! object and callback stays on that one thread: the binding's objects are
//! `Rc`-based and not `Send`, and nothing needs locking. The thread runs the
//! loop in turns of at most [`TURN`], checking its stop flag between them,
//! so dropping the capture never waits longer than that.
//!
//! - **Devices** (`device:<source name>`): a record stream on that source,
//!   which the server resamples and remaps to the recording's format. It
//!   doesn't move: if the input is unplugged the source fails rather than
//!   quietly recording another microphone.
//! - **System audio** (`system`): a record stream on `@DEFAULT_MONITOR@`,
//!   the default output's monitor. It **includes FastEdit's own playback**:
//!   the monitor is the output's mix. Leaving one client out would mean
//!   recording every other playback stream on its own (as apps are) and
//!   following them all; that double counts filter and loopback chains (an
//!   equaliser sink's input streams *and* its output stream into the real
//!   output are all playback streams), gives each stream its own drift
//!   correction, and misses the output's own processing, so it isn't done.
//!   When the default output changes (or goes away) it follows to the new
//!   one.
//! - **Applications** (`app:<program>`, program = `application.process.binary`,
//!   else `application.name`): one record stream per playback stream (sink
//!   input) of that program, each on the monitor of the output it plays to
//!   with `set_monitor_stream`, each into its own mixer input. Sink-input
//!   events are followed: streams the app opens later are picked up, ones
//!   that end stop contributing, and one moved to another output is
//!   followed. A program with nothing playing (or not running) is **not** an
//!   error: recording starts silent and picks the app up once it plays,
//!   which is what you want when you press Record and then start the song
//!   (and what [`crate::sources`] promises for saved apps).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use libpulse_binding as pa;
use pa::callbacks::ListResult;
use pa::context::introspect;
use pa::context::subscribe::{Facility, InterestMaskSet, Operation as Event};
use pa::context::{Context, FlagSet as ContextFlags, State as ContextState};
use pa::def::BufferAttr;
use pa::error::{Code, PAErr};
use pa::mainloop::standard::Mainloop;
use pa::proplist::{Proplist, properties};
use pa::sample::{Format, Spec};
use pa::stream::{FlagSet as StreamFlags, PeekResult, State as StreamState, Stream};
use pa::time::MicroSeconds;

use crate::linux_logic::{self as logic, InputDevice, PlayStream, Target};
use crate::{Capture, Error, Sink, SinkMaker, SourceId, SourceInfo, SourceKind, Support, failed, fallback_name};

const UNREACHABLE: &str = "FastEdit can't reach the sound server (PipeWire or PulseAudio).";
const NO_ANSWER: &str = "The sound server didn't answer.";
const LOST: &str = "The connection to the sound server was lost.";

/// The longest the loop waits for something to happen before checking its
/// stop flag again.
const TURN: Duration = Duration::from_millis(50);
/// How long connecting, listing, or a stream starting may take.
const SERVER_TIMEOUT: Duration = Duration::from_secs(3);
/// How long `open` waits for its thread to connect and start (more than
/// connecting plus starting, so the thread's own errors win).
const OPEN_TIMEOUT: Duration = Duration::from_secs(8);
/// System audio: after its stream fails (the output went away), how soon to
/// try the new default output, and how many failures in a row end it.
const RETRY_AFTER: Duration = Duration::from_millis(500);
const MAX_RETRIES: u32 = 10;

/// The default output's monitor, by the server's special name.
const DEFAULT_MONITOR: &str = "@DEFAULT_MONITOR@";

// ---------------------------------------------------------------- connection

/// A mainloop and a context connected on it, used from one thread.
struct Conn {
    // Fields drop in this order: the context before its mainloop.
    context: Context,
    mainloop: Mainloop,
    stop: Option<Arc<AtomicBool>>,
}

impl Conn {
    /// Connect (no autospawn: a GUI editor shouldn't start a sound server,
    /// least of all a PulseAudio daemon beside PipeWire) and wait until ready.
    fn connect(stop: Option<Arc<AtomicBool>>) -> Result<Conn, Error> {
        let unreachable = || failed(UNREACHABLE);
        let deadline = Instant::now() + SERVER_TIMEOUT;
        let mainloop = Mainloop::new().ok_or_else(unreachable)?;
        let mut props = Proplist::new().ok_or_else(unreachable)?;
        let _ = props.set_str(properties::APPLICATION_NAME, "FastEdit");
        let _ = props.set_str(properties::APPLICATION_ID, "fastedit");
        let context = Context::new_with_proplist(&mainloop, "FastEdit", &props).ok_or_else(unreachable)?;
        let mut conn = Conn { context, mainloop, stop };
        conn.context.connect(None, ContextFlags::NOAUTOSPAWN, None).map_err(|_| unreachable())?;
        loop {
            match conn.context.get_state() {
                ContextState::Ready => return Ok(conn),
                ContextState::Failed | ContextState::Terminated => return Err(unreachable()),
                _ => {}
            }
            if Instant::now() >= deadline || conn.stopping() {
                return Err(unreachable());
            }
            conn.turn().map_err(|_| unreachable())?;
        }
    }

    fn stopping(&self) -> bool {
        self.stop.as_ref().is_some_and(|s| s.load(Ordering::Acquire))
    }

    fn alive(&self) -> bool {
        self.context.get_state() == ContextState::Ready
    }

    /// One turn of the loop: wait up to [`TURN`] for something to happen and
    /// dispatch it (callbacks run in here).
    fn turn(&mut self) -> Result<(), Error> {
        let ml = &mut self.mainloop;
        let ok = ml.prepare(Some(MicroSeconds(TURN.as_micros() as u64))).is_ok()
            && ml.poll().is_ok()
            && ml.dispatch().is_ok();
        if ok { Ok(()) } else { Err(failed(LOST)) }
    }

    /// Turn the loop until `done` (checked between turns, never inside a
    /// callback) or the deadline.
    fn run_until(&mut self, deadline: Instant, mut done: impl FnMut() -> bool) -> Result<(), Error> {
        while !done() {
            if !self.alive() {
                return Err(failed(LOST));
            }
            if Instant::now() >= deadline || self.stopping() {
                return Err(failed(NO_ANSWER));
            }
            self.turn()?;
        }
        Ok(())
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        // Unlinks the context: the server forgets us, and the context's
        // callbacks are cleared before the binding frees their closures.
        self.context.disconnect();
    }
}

fn input_device(s: &introspect::SourceInfo) -> InputDevice {
    InputDevice {
        name: s.name.as_deref().unwrap_or("").to_string(),
        description: s.description.as_deref().map(str::to_string),
        is_monitor: s.monitor_of_sink.is_some(),
    }
}

fn play_stream(s: &introspect::SinkInputInfo) -> PlayStream {
    PlayStream {
        index: s.index,
        sink: s.sink,
        binary: s.proplist.get_str(properties::APPLICATION_PROCESS_BINARY),
        app_name: s.proplist.get_str(properties::APPLICATION_NAME),
        pid: s.proplist.get_str(properties::APPLICATION_PROCESS_ID),
    }
}

// ------------------------------------------------------------- the backend

pub(crate) fn support() -> Support {
    let r = Conn::connect(None).map(|_| ()).map_err(|e| e.to_string());
    Support { devices: r.clone(), system: r.clone(), apps: r }
}

#[derive(Default)]
struct Listing {
    server: bool,
    default_source: Option<String>,
    sources: bool,
    devices: Vec<InputDevice>,
    inputs: bool,
    streams: Vec<PlayStream>,
    error: bool,
}

pub(crate) fn sources() -> Result<Vec<SourceInfo>, Error> {
    let mut conn = Conn::connect(None)?;
    let found = Rc::new(RefCell::new(Listing::default()));
    {
        let intro = conn.context.introspect();
        let f = found.clone();
        let _ = intro.get_server_info(move |i| {
            let mut f = f.borrow_mut();
            f.default_source = i.default_source_name.as_deref().map(str::to_string);
            f.server = true;
        });
        let f = found.clone();
        let _ = intro.get_source_info_list(move |r| {
            let mut f = f.borrow_mut();
            match r {
                ListResult::Item(s) => f.devices.push(input_device(s)),
                ListResult::End => f.sources = true,
                ListResult::Error => (f.sources, f.error) = (true, true),
            }
        });
        let f = found.clone();
        let _ = intro.get_sink_input_info_list(move |r| {
            let mut f = f.borrow_mut();
            match r {
                ListResult::Item(s) => f.streams.push(play_stream(s)),
                ListResult::End => f.inputs = true,
                ListResult::Error => (f.inputs, f.error) = (true, true),
            }
        });
    }
    conn.run_until(Instant::now() + SERVER_TIMEOUT, || {
        let f = found.borrow();
        f.server && f.sources && f.inputs
    })?;
    let f = found.borrow();
    if f.error {
        return Err(failed("The sound server couldn't list what can be recorded."));
    }
    let mut v = logic::devices(&f.devices, f.default_source.as_deref());
    v.push(SourceInfo {
        id: SourceId::system(),
        name: fallback_name(&SourceId::system()),
        kind: SourceKind::System,
        default: false,
    });
    v.extend(logic::apps(&f.streams, std::process::id()));
    Ok(v)
}

/// Start capturing `id`: each of its streams writes into a sink from `maker`
/// (at `maker.rate()` Hz, `maker.channels()` channels, interleaved); the
/// capture stops when the returned object is dropped.
pub(crate) fn open(id: &SourceId, _name: &str, maker: SinkMaker) -> Result<Box<dyn Capture>, Error> {
    let target = logic::target(id)?;
    let stop = Arc::new(AtomicBool::new(false));
    let (ready_tx, ready_rx) = mpsc::channel();
    let thread = {
        let stop = stop.clone();
        std::thread::Builder::new()
            .name("fastedit-record-pulse".into())
            .spawn(move || capture_thread(target, maker, stop, ready_tx))
            .map_err(|e| failed(format!("The recording could not start: {e}.")))?
    };
    // On an error this is dropped, which stops and joins the thread.
    let capture = PulseCapture { stop, thread: Some(thread) };
    match ready_rx.recv_timeout(OPEN_TIMEOUT) {
        Ok(Ok(())) => Ok(Box::new(capture)),
        Ok(Err(e)) => Err(e),
        Err(mpsc::RecvTimeoutError::Timeout) => Err(failed(NO_ANSWER)),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(failed("The recording could not start.")),
    }
}

struct PulseCapture {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Capture for PulseCapture {}

impl Drop for PulseCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

type Ready = mpsc::Sender<Result<(), Error>>;

fn capture_thread(target: Target, maker: SinkMaker, stop: Arc<AtomicBool>, ready: Ready) {
    let mut conn = match Conn::connect(Some(stop)) {
        Ok(c) => c,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    match target {
        Target::Device(name) => record_single(&mut conn, &maker, &name, false, ready),
        Target::System => record_single(&mut conn, &maker, DEFAULT_MONITOR, true, ready),
        Target::App(prog) => record_app(&mut conn, &maker, prog, ready),
    }
    // Everything recording made is gone by now; `conn` disconnects as it drops.
}

// ------------------------------------------------------------------ streams

/// One record stream and the sink it feeds. The sink is shared with the
/// stream's read callback so it can be taken back (and reused for the next
/// stream) when the stream ends: each sink is a mixer input that lasts the
/// whole recording, so an app opening and closing streams all evening
/// doesn't keep adding inputs.
struct Rec {
    stream: Rc<RefCell<Stream>>,
    sink: Rc<RefCell<Option<Sink>>>,
    /// `connect_record` itself refused.
    refused: bool,
}

impl Rec {
    /// A record stream on source `dev` (a name, or a source index as text),
    /// monitoring only sink input `monitor` if given. On failure to create
    /// the stream at all, the sink comes back with the error.
    fn start(
        conn: &mut Conn,
        dev: &str,
        monitor: Option<u32>,
        sink: Sink,
        maker: &SinkMaker,
    ) -> Result<Rec, (Error, Sink)> {
        let ch = maker.channels();
        // F32le, at the recording's rate and channel count: the server
        // converts, resamples and remaps (default channel map: mono, or
        // front left/right).
        let spec = Spec { format: Format::F32le, rate: maker.rate(), channels: ch as u8 };
        let refuse = |sink| {
            let e = failed(format!("The sound server can't record at {} hertz.", maker.rate()));
            Err((e, sink))
        };
        if !spec.is_valid() {
            return refuse(sink);
        }
        let Some(mut stream) = Stream::new(&mut conn.context, "FastEdit recording", &spec, None) else {
            return refuse(sink);
        };
        let mut refused = false;
        if let Some(i) = monitor {
            refused = stream.set_monitor_stream(i).is_err();
        }
        let stream = Rc::new(RefCell::new(stream));
        let sink = Rc::new(RefCell::new(Some(sink)));
        {
            // A weak reference, or the stream would own itself through its
            // callback. Allocated here, not in the callback.
            let weak: Weak<RefCell<Stream>> = Rc::downgrade(&stream);
            let sink = sink.clone();
            let mut buf = vec![0f32; 1024];
            stream.borrow_mut().set_read_callback(Some(Box::new(move |_| {
                let Some(s) = weak.upgrade() else { return };
                // Never contended (nothing is borrowed while the loop
                // dispatches), but a callback must not panic.
                let (Ok(mut s), Ok(mut sink)) = (s.try_borrow_mut(), sink.try_borrow_mut()) else { return };
                read_all(&mut s, &mut sink, &mut buf);
            })));
        }
        if !refused {
            let attr = BufferAttr {
                maxlength: u32::MAX,
                tlength: u32::MAX,
                prebuf: u32::MAX,
                minreq: u32::MAX,
                fragsize: logic::fragment_bytes(maker.rate(), ch),
            };
            // DONT_MOVE: a stream whose source goes away fails instead of
            // being moved to another source (a microphone).
            refused = stream.borrow_mut().connect_record(Some(dev), Some(&attr), StreamFlags::DONT_MOVE).is_err();
        }
        Ok(Rec { stream, sink, refused })
    }

    fn state(&self) -> StreamState {
        if self.refused {
            return StreamState::Failed;
        }
        self.stream.try_borrow().map_or(StreamState::Creating, |s| s.get_state())
    }

    fn starting(&self) -> bool {
        matches!(self.state(), StreamState::Unconnected | StreamState::Creating)
    }

    /// Disconnect the stream; its sink comes back for reuse.
    fn finish(self) -> Option<Sink> {
        let sink = self.sink.borrow_mut().take();
        // The callback only holds a weak reference: this drops the stream,
        // which disconnects it.
        drop(self.stream);
        sink
    }
}

/// Everything the stream has for us, into the sink. Runs in the read
/// callback: no allocation (`buf` is the callback's own), and
/// `Sink::write` doesn't block.
fn read_all(s: &mut Stream, sink: &mut Option<Sink>, buf: &mut [f32]) {
    loop {
        match s.peek() {
            Ok(PeekResult::Empty) | Err(_) => return,
            // A gap (the server dropped data): silence of the same length.
            Ok(PeekResult::Hole(n)) => {
                if let Some(k) = sink.as_mut() {
                    k.write_silence(n / logic::frame_bytes(k.channels()));
                }
            }
            Ok(PeekResult::Data(d)) => {
                if let Some(k) = sink.as_mut() {
                    // `buf` holds a whole number of frames (1024 samples, 1
                    // or 2 channels), and the server hands out whole frames.
                    for part in d.chunks(buf.len() * 4) {
                        let n = logic::le_f32(part, buf);
                        k.write(&buf[..n]);
                    }
                }
            }
        }
        if s.discard().is_err() {
            return;
        }
    }
}

// --------------------------------------------------- devices, system audio

/// Watches the server's default output (for system audio).
struct DefaultWatch {
    q: Rc<RefCell<WatchQ>>,
    /// The default output as last seen; `None` until the first answer.
    current: Option<Option<String>>,
}

#[derive(Default)]
struct WatchQ {
    changed: bool,
    answer: Option<Option<String>>,
}

impl DefaultWatch {
    fn new(conn: &mut Conn) -> DefaultWatch {
        let q = Rc::new(RefCell::new(WatchQ::default()));
        let cq = q.clone();
        conn.context.set_subscribe_callback(Some(Box::new(move |fac, _, _| {
            if fac == Some(Facility::Server)
                && let Ok(mut q) = cq.try_borrow_mut()
            {
                q.changed = true;
            }
        })));
        let _ = conn.context.subscribe(InterestMaskSet::SERVER, |_| {});
        let w = DefaultWatch { q, current: None };
        w.ask(conn);
        w
    }

    fn ask(&self, conn: &Conn) {
        let q = self.q.clone();
        let _ = conn.context.introspect().get_server_info(move |i| {
            if let Ok(mut q) = q.try_borrow_mut() {
                q.answer = Some(i.default_sink_name.as_deref().map(str::to_string));
            }
        });
    }

    /// Whether the default output changed since last time.
    fn changed(&mut self, conn: &Conn) -> bool {
        let (changed, answer) = {
            let mut q = self.q.borrow_mut();
            (std::mem::take(&mut q.changed), q.answer.take())
        };
        if changed {
            self.ask(conn);
        }
        match (answer, &self.current) {
            (None, _) => false,
            (Some(a), None) => {
                self.current = Some(a);
                false
            }
            (Some(a), Some(c)) if *c == a => false,
            (Some(a), Some(_)) => {
                self.current = Some(a);
                true
            }
        }
    }
}

/// Record one source: a device (fails if it goes away) or system audio
/// (follows the default output, `follow`).
fn record_single(conn: &mut Conn, maker: &SinkMaker, dev: &str, follow: bool, ready: Ready) {
    let mut watch = follow.then(|| DefaultWatch::new(conn));
    let could_not = || {
        failed(if follow {
            "The sound server couldn't record what the system plays."
        } else {
            "The sound server couldn't record from this input."
        })
    };
    let mut rec = match Rec::start(conn, dev, None, maker.sink(), maker) {
        Ok(r) => Some(r),
        Err((e, _)) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let started = {
        let r = rec.as_ref();
        conn.run_until(Instant::now() + SERVER_TIMEOUT, || r.is_none_or(|r| !r.starting()))
    };
    let state = rec.as_ref().map_or(StreamState::Failed, Rec::state);
    let outcome = match started {
        Err(e) => Err(e),
        Ok(()) if state == StreamState::Ready => Ok(()),
        Ok(()) if !follow && conn.context.errno() == PAErr::from(Code::NoEntity) => {
            Err(failed("That input isn't connected now."))
        }
        Ok(()) => Err(could_not()),
    };
    let ok = outcome.is_ok();
    let _ = ready.send(outcome);
    if !ok {
        return;
    }

    let mut spare: Option<Sink> = None;
    let mut failures = 0;
    let mut retry_at: Option<Instant> = None;
    loop {
        if conn.stopping() {
            break;
        }
        if conn.turn().is_err() || !conn.alive() {
            maker.fail(LOST);
            break;
        }
        if let Some(w) = watch.as_mut()
            && w.changed(conn)
        {
            // A new default output: record that one instead.
            retry_at = Some(Instant::now());
        }
        match rec.as_ref().map(Rec::state) {
            Some(StreamState::Ready) => failures = 0,
            Some(StreamState::Failed | StreamState::Terminated) => {
                spare = rec.take().and_then(Rec::finish);
                if !follow {
                    maker.fail("The input stopped: it may have been unplugged.");
                    break;
                }
                failures += 1;
                if failures > MAX_RETRIES {
                    maker.fail("The sound server stopped recording what the system plays.");
                    break;
                }
                retry_at = Some(Instant::now() + RETRY_AFTER);
            }
            _ => {}
        }
        if retry_at.is_some_and(|t| Instant::now() >= t) {
            retry_at = None;
            let sink = rec.take().and_then(Rec::finish).or_else(|| spare.take()).unwrap_or_else(|| maker.sink());
            match Rec::start(conn, dev, None, sink, maker) {
                Ok(r) => rec = Some(r),
                Err((e, _)) => {
                    maker.fail(e.to_string());
                    break;
                }
            }
        }
    }
    // `rec` (its stream) drops here, before the connection (the caller's).
}

// ------------------------------------------------------------ applications

/// What the server told us since the last turn (filled by callbacks, which
/// only ever push here).
#[derive(Default)]
struct AppQ {
    events: Vec<(Facility, Event, u32)>,
    streams: Vec<PlayStream>,
    /// (sink, its monitor source)
    monitors: Vec<(u32, u32)>,
    streams_listed: bool,
    sinks_listed: bool,
}

struct AppRecording<'a> {
    prog: String,
    own_pid: u32,
    maker: &'a SinkMaker,
    q: Rc<RefCell<AppQ>>,
    /// sink input -> (the sink it was playing to, our stream on it)
    recs: HashMap<u32, (u32, Rec)>,
    /// Sinks of ended streams, for the next one.
    spare: Vec<Sink>,
    /// sink -> its monitor source
    monitors: HashMap<u32, u32>,
    /// Sinks we've asked about.
    asked: HashSet<u32>,
    /// The program's sink inputs whose sink's monitor isn't known yet.
    waiting: HashMap<u32, PlayStream>,
    /// Sink inputs known to be the program's (to recheck when they change).
    ours: HashSet<u32>,
}

impl AppRecording<'_> {
    fn ask_stream(&self, conn: &Conn, index: u32) {
        let q = self.q.clone();
        let _ = conn.context.introspect().get_sink_input_info(index, move |r| {
            // An error means it went already.
            if let (ListResult::Item(s), Ok(mut q)) = (r, q.try_borrow_mut()) {
                q.streams.push(play_stream(s));
            }
        });
    }

    fn ask_sink(&mut self, conn: &Conn, sink: u32) {
        if !self.asked.insert(sink) {
            return;
        }
        let q = self.q.clone();
        let _ = conn.context.introspect().get_sink_info_by_index(sink, move |r| {
            if let (ListResult::Item(s), Ok(mut q)) = (r, q.try_borrow_mut()) {
                q.monitors.push((s.index, s.monitor_source));
            }
        });
    }

    fn stop_rec(&mut self, index: u32) {
        if let Some((_, r)) = self.recs.remove(&index)
            && let Some(s) = r.finish()
        {
            self.spare.push(s);
        }
    }

    /// Act on what came in since the last turn.
    fn update(&mut self, conn: &mut Conn) {
        let (events, streams, monitors) = {
            let mut q = self.q.borrow_mut();
            (std::mem::take(&mut q.events), std::mem::take(&mut q.streams), std::mem::take(&mut q.monitors))
        };
        self.monitors.extend(monitors);
        for (fac, ev, index) in events {
            match (fac, ev) {
                // (PipeWire reuses indexes: forget everything about it.)
                (Facility::Sink, Event::Removed) => {
                    self.monitors.remove(&index);
                    self.asked.remove(&index);
                }
                (Facility::SinkInput, Event::New) => self.ask_stream(conn, index),
                // A change may be a move to another output.
                (Facility::SinkInput, Event::Changed) if self.ours.contains(&index) => self.ask_stream(conn, index),
                (Facility::SinkInput, Event::Removed) => {
                    self.ours.remove(&index);
                    self.waiting.remove(&index);
                    self.stop_rec(index);
                }
                _ => {}
            }
        }
        // Streams that ended: their sink input went (its removal follows),
        // or moved (the server ends monitors of a moved stream; its change
        // event brings it back on the new output).
        let ended: Vec<u32> = self.recs.iter().filter(|(_, (_, r))| !r.state().is_good()).map(|(i, _)| *i).collect();
        for i in ended {
            self.stop_rec(i);
        }
        for s in streams {
            if !logic::belongs(&s, &self.prog, self.own_pid) {
                continue;
            }
            self.ours.insert(s.index);
            if self.recs.get(&s.index).is_some_and(|(sink, _)| *sink == s.sink) {
                continue;
            }
            self.stop_rec(s.index);
            self.waiting.insert(s.index, s);
        }
        let waiting: Vec<u32> = self.waiting.keys().copied().collect();
        for index in waiting {
            let sink = self.waiting[&index].sink;
            let Some(&monitor) = self.monitors.get(&sink) else {
                self.ask_sink(conn, sink);
                continue;
            };
            self.waiting.remove(&index);
            let sink_out = self.spare.pop().unwrap_or_else(|| self.maker.sink());
            // The monitor source by index (as pavucontrol does), watching
            // only this sink input.
            match Rec::start(conn, &monitor.to_string(), Some(index), sink_out, self.maker) {
                Ok(r) => {
                    self.recs.insert(index, (sink, r));
                }
                Err((_, k)) => self.spare.push(k),
            }
        }
    }
}

fn record_app(conn: &mut Conn, maker: &SinkMaker, prog: String, ready: Ready) {
    let q = Rc::new(RefCell::new(AppQ::default()));
    {
        // Subscribe before listing, so nothing that starts in between is
        // missed (anything seen twice is harmless).
        let cq = q.clone();
        conn.context.set_subscribe_callback(Some(Box::new(move |fac, ev, index| {
            if let (Some(fac), Some(ev), Ok(mut q)) = (fac, ev, cq.try_borrow_mut()) {
                q.events.push((fac, ev, index));
            }
        })));
        let _ = conn.context.subscribe(InterestMaskSet::SINK | InterestMaskSet::SINK_INPUT, |_| {});
        let intro = conn.context.introspect();
        let cq = q.clone();
        let _ = intro.get_sink_info_list(move |r| {
            let Ok(mut q) = cq.try_borrow_mut() else { return };
            match r {
                ListResult::Item(s) => q.monitors.push((s.index, s.monitor_source)),
                ListResult::End | ListResult::Error => q.sinks_listed = true,
            }
        });
        let cq = q.clone();
        let _ = intro.get_sink_input_info_list(move |r| {
            let Ok(mut q) = cq.try_borrow_mut() else { return };
            match r {
                ListResult::Item(s) => q.streams.push(play_stream(s)),
                ListResult::End | ListResult::Error => q.streams_listed = true,
            }
        });
    }
    let listed = conn.run_until(Instant::now() + SERVER_TIMEOUT, || {
        let q = q.borrow();
        q.streams_listed && q.sinks_listed
    });
    let ok = listed.is_ok();
    let _ = ready.send(listed);
    if !ok {
        return;
    }
    let mut app = AppRecording {
        prog,
        own_pid: std::process::id(),
        maker,
        q,
        recs: HashMap::new(),
        spare: Vec::new(),
        monitors: HashMap::new(),
        asked: HashSet::new(),
        waiting: HashMap::new(),
        ours: HashSet::new(),
    };
    loop {
        app.update(conn);
        if conn.stopping() {
            break;
        }
        if conn.turn().is_err() || !conn.alive() {
            maker.fail(LOST);
            break;
        }
    }
    // `app` (its streams) drops here, before the connection (the caller's).
}
