//! The device engine: one worker thread per backend (the Handy over the cloud API, Intiface over
//! a local websocket), fed by the player through a channel and reporting through [`Status`].
//!
//! Safety first: every backend stops its device on pause, on a new script, when the script is
//! cleared, when the viewer closes ([`Engine::stop_all`]), at app exit ([`shutdown`]), when the
//! connection is lost, and — because the UI thread could hang — when samples stop arriving (the
//! schedulers' watchdog). Nothing on the UI thread waits for a device: sends are channel pushes.

use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use phoenix_media::funscript::Funscript;

use super::buttplug::{self, Device, Incoming};
use super::handy::{self, Client, ClockEstimator, Credentials};
use super::scheduler::{Mode, Out, Sample, Scheduler};
use super::settings;
use super::ws::{Message, WsClient};

/// How long the worker waits for commands between ticks.
const TICK: Duration = Duration::from_millis(8);
/// Longest wait for the Intiface handshake reply.
const HANDSHAKE_WAIT: Duration = Duration::from_secs(4);
/// Minimum spacing of commands to one Intiface device (their usual recommended timing gap).
const DEVICE_GAP_MS: u64 = 100;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Link {
    #[default]
    Off,
    Connecting,
    Ready,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ScriptState {
    #[default]
    None,
    Sending,
    Ready,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    pub index: u32,
    pub name: String,
    pub linear: bool,
    pub drivable: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Status {
    pub handy: Link,
    /// Round-trip time to the Handy service, once connected.
    pub handy_rtd_ms: Option<u64>,
    pub handy_script: ScriptState,
    pub intiface: Link,
    pub devices: Vec<DeviceInfo>,
    pub selected: Option<u32>,
    pub scanning: bool,
}

/// A script ready to play, with the user's tuning for this video.
#[derive(Debug, Clone)]
pub struct Loaded {
    pub script: Arc<Funscript>,
    /// Flip positions (already combined with the file's own flag).
    pub invert: bool,
    pub offset_ms: i64,
}

pub enum Cmd {
    Connect,
    Disconnect,
    Load(Loaded),
    Unload,
    Sample(Sample),
    Offset(i64),
    Select(Option<u32>),
    Scan(bool),
    TestStroke,
    StopAll,
    Shutdown,
}

pub type Shared = Arc<Mutex<Status>>;

trait Driver: Send {
    fn handle(&mut self, cmd: Cmd, now_ms: u64);
    fn tick(&mut self, now_ms: u64);
}

struct Worker {
    tx: Sender<Cmd>,
    join: Mutex<Option<JoinHandle<()>>>,
}

fn spawn(name: &str, mut driver: impl Driver + 'static) -> Worker {
    let (tx, rx) = mpsc::channel::<Cmd>();
    let join = std::thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            let start = Instant::now();
            loop {
                let now = start.elapsed().as_millis() as u64;
                match rx.recv_timeout(TICK) {
                    Ok(Cmd::Shutdown) => {
                        driver.handle(Cmd::Shutdown, now);
                        return;
                    }
                    Ok(cmd) => driver.handle(cmd, now),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => {
                        driver.handle(Cmd::Shutdown, now);
                        return;
                    }
                }
                // Drain what queued up (latest sample wins inside the drivers).
                while let Ok(cmd) = rx.try_recv() {
                    let shutdown = matches!(cmd, Cmd::Shutdown);
                    driver.handle(cmd, start.elapsed().as_millis() as u64);
                    if shutdown {
                        return;
                    }
                }
                driver.tick(start.elapsed().as_millis() as u64);
            }
        })
        .ok();
    Worker {
        tx,
        join: Mutex::new(join),
    }
}

pub struct Engine {
    handy: Worker,
    intiface: Worker,
    status: Shared,
}

static ENGINE: OnceLock<Engine> = OnceLock::new();

/// The engine, started on first use. `wake` repaints the UI when a status changes.
pub fn engine(wake: Option<rune::Waker>) -> &'static Engine {
    ENGINE.get_or_init(|| {
        let status: Shared = Arc::new(Mutex::new(Status::default()));
        Engine {
            handy: spawn(
                "funscript-handy",
                HandyDriver::new(status.clone(), wake.clone()),
            ),
            intiface: spawn(
                "funscript-intiface",
                IntifaceDriver::new(status.clone(), wake),
            ),
            status,
        }
    })
}

/// The engine if it has been started.
pub fn existing() -> Option<&'static Engine> {
    ENGINE.get()
}

impl Engine {
    pub fn status(&self) -> Status {
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn send_handy(&self, cmd: Cmd) {
        let _ = self.handy.tx.send(cmd);
    }

    pub fn send_intiface(&self, cmd: Cmd) {
        let _ = self.intiface.tx.send(cmd);
    }

    /// Sends the same state to every backend.
    pub fn load(&self, loaded: &Loaded) {
        self.send_handy(Cmd::Load(loaded.clone()));
        self.send_intiface(Cmd::Load(loaded.clone()));
    }

    pub fn unload(&self) {
        self.send_handy(Cmd::Unload);
        self.send_intiface(Cmd::Unload);
    }

    pub fn sample(&self, s: Sample) {
        self.send_handy(Cmd::Sample(s));
        self.send_intiface(Cmd::Sample(s));
    }

    pub fn offset(&self, offset_ms: i64) {
        self.send_handy(Cmd::Offset(offset_ms));
        self.send_intiface(Cmd::Offset(offset_ms));
    }

    /// Stops every device now.
    pub fn stop_all(&self) {
        self.send_handy(Cmd::StopAll);
        self.send_intiface(Cmd::StopAll);
    }
}

/// App exit: stops the devices and ends the workers (waits briefly for the stop to go out).
pub fn shutdown() {
    let Some(engine) = ENGINE.get() else {
        return;
    };
    let _ = engine.handy.tx.send(Cmd::Shutdown);
    let _ = engine.intiface.tx.send(Cmd::Shutdown);
    for worker in [&engine.handy, &engine.intiface] {
        let handle = worker.join.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(handle) = handle {
            let deadline = Instant::now() + Duration::from_millis(2_500);
            while !handle.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
    }
}

fn set_status(shared: &Shared, wake: &Option<rune::Waker>, change: impl FnOnce(&mut Status)) {
    {
        let mut s = shared.lock().unwrap_or_else(|e| e.into_inner());
        change(&mut s);
    }
    if let Some(wake) = wake {
        wake();
    }
}

// ---------------------------------------------------------------------------
// The Handy
// ---------------------------------------------------------------------------

struct Conn {
    client: Client,
    server_offset_ms: i64,
}

struct HandyDriver {
    status: Shared,
    wake: Option<rune::Waker>,
    conn: Option<Conn>,
    loaded: Option<Loaded>,
    script_ready: bool,
    sync: handy::Sync,
}

impl HandyDriver {
    fn new(status: Shared, wake: Option<rune::Waker>) -> Self {
        Self {
            status,
            wake,
            conn: None,
            loaded: None,
            script_ready: false,
            sync: handy::Sync::new(0),
        }
    }

    fn note(&self, change: impl FnOnce(&mut Status)) {
        set_status(&self.status, &self.wake, change);
    }

    fn stop_device(&mut self) {
        if let Some(op) = self.sync.stop()
            && let Some(conn) = &self.conn
        {
            let _ = conn.client.apply(op, conn.server_offset_ms);
        }
    }

    fn connect(&mut self) {
        let settings = settings::get();
        self.note(|s| {
            s.handy = Link::Connecting;
            s.handy_rtd_ms = None;
        });
        let creds = Credentials {
            application_id: settings.effective_handy_application_id(),
            connection_key: settings.handy_connection_key.clone(),
        };
        let result = Client::new(creds).and_then(|client| {
            client.connect()?;
            let est: ClockEstimator = client.sync_clock()?;
            let offset = est.offset_ms().unwrap_or(0);
            Ok((
                Conn {
                    client,
                    server_offset_ms: offset,
                },
                est.best_rtd_ms(),
            ))
        });
        match result {
            Ok((conn, rtd)) => {
                self.conn = Some(conn);
                self.sync.reset();
                self.note(|s| {
                    s.handy = Link::Ready;
                    s.handy_rtd_ms = rtd;
                });
                if self.loaded.is_some() {
                    self.upload();
                }
            }
            Err(message) => {
                self.conn = None;
                self.note(|s| s.handy = Link::Failed(message));
            }
        }
    }

    fn upload(&mut self) {
        let (Some(conn), Some(loaded)) = (&self.conn, &self.loaded) else {
            return;
        };
        self.script_ready = false;
        self.note(|s| s.handy_script = ScriptState::Sending);
        let bytes = loaded.script.to_upload_json(loaded.invert);
        match conn.client.load_script(&bytes) {
            Ok(()) => {
                self.script_ready = true;
                self.sync.reset();
                self.note(|s| s.handy_script = ScriptState::Ready);
            }
            Err(message) => self.note(|s| s.handy_script = ScriptState::Failed(message)),
        }
    }

    fn lost(&mut self, message: String) {
        self.sync.reset();
        self.script_ready = false;
        self.conn = None;
        self.note(|s| {
            s.handy = Link::Failed(message);
            s.handy_script = ScriptState::None;
        });
    }
}

impl Driver for HandyDriver {
    fn handle(&mut self, cmd: Cmd, now_ms: u64) {
        match cmd {
            Cmd::Connect => self.connect(),
            Cmd::Disconnect => {
                self.stop_device();
                self.conn = None;
                self.script_ready = false;
                self.note(|s| {
                    s.handy = Link::Off;
                    s.handy_script = ScriptState::None;
                    s.handy_rtd_ms = None;
                });
            }
            Cmd::Load(loaded) => {
                self.stop_device();
                self.sync.set_offset(loaded.offset_ms);
                self.loaded = Some(loaded);
                self.script_ready = false;
                if self.conn.is_some() {
                    self.upload();
                }
            }
            Cmd::Unload => {
                self.stop_device();
                self.loaded = None;
                self.script_ready = false;
                self.note(|s| s.handy_script = ScriptState::None);
            }
            Cmd::Sample(sample) => {
                if self.script_ready {
                    self.sync.sample(now_ms, sample);
                }
            }
            Cmd::Offset(offset) => {
                self.sync.set_offset(offset);
                if let Some(l) = &mut self.loaded {
                    l.offset_ms = offset;
                }
            }
            Cmd::StopAll => self.stop_device(),
            Cmd::Shutdown => {
                self.stop_device();
                self.conn = None;
            }
            Cmd::Select(_) | Cmd::Scan(_) | Cmd::TestStroke => {}
        }
    }

    fn tick(&mut self, now_ms: u64) {
        if !self.script_ready {
            return;
        }
        let Some(op) = self.sync.tick(now_ms) else {
            return;
        };
        let Some(conn) = &self.conn else {
            return;
        };
        if let Err(message) = conn.client.apply(op, conn.server_offset_ms) {
            self.lost(message);
        }
    }
}

// ---------------------------------------------------------------------------
// Intiface / Buttplug
// ---------------------------------------------------------------------------

struct Link2 {
    ws: WsClient,
    next_id: u32,
    max_ping_ms: u64,
    last_ping_ms: u64,
}

struct IntifaceDriver {
    status: Shared,
    wake: Option<rune::Waker>,
    link: Option<Link2>,
    devices: Vec<Device>,
    selected: Option<u32>,
    loaded: Option<Loaded>,
    scheduler: Option<Scheduler>,
    /// The device the scheduler is driving (to stop it when it changes).
    driving: Option<u32>,
    /// Delayed messages (the second half of a test stroke): `(due_ms, frame)`.
    delayed: Vec<(u64, String)>,
    latency_ms: i64,
    last_sample: Option<Sample>,
}

impl IntifaceDriver {
    fn new(status: Shared, wake: Option<rune::Waker>) -> Self {
        Self {
            status,
            wake,
            link: None,
            devices: Vec::new(),
            selected: None,
            loaded: None,
            scheduler: None,
            driving: None,
            delayed: Vec::new(),
            latency_ms: 0,
            last_sample: None,
        }
    }

    fn note(&self, change: impl FnOnce(&mut Status)) {
        set_status(&self.status, &self.wake, change);
    }

    fn publish_devices(&self) {
        let infos: Vec<DeviceInfo> = self
            .devices
            .iter()
            .map(|d| DeviceInfo {
                index: d.index,
                name: d.name.clone(),
                linear: d.is_linear(),
                drivable: d.is_drivable(),
            })
            .collect();
        let selected = self.pick().map(|d| d.index);
        self.note(|s| {
            s.devices = infos;
            s.selected = selected;
        });
    }

    /// The device to drive: the chosen one, else the first linear one, else the first scalar one.
    fn pick(&self) -> Option<&Device> {
        self.selected
            .and_then(|i| {
                self.devices
                    .iter()
                    .find(|d| d.index == i && d.is_drivable())
            })
            .or_else(|| self.devices.iter().find(|d| d.is_linear()))
            .or_else(|| self.devices.iter().find(|d| d.is_drivable()))
    }

    fn send(&mut self, frame: &str) -> bool {
        let Some(link) = &mut self.link else {
            return false;
        };
        if link.ws.send_text(frame).is_err() {
            self.lost("The connection to Intiface was lost.".to_string());
            return false;
        }
        true
    }

    fn id(&mut self) -> u32 {
        match &mut self.link {
            Some(l) => {
                l.next_id = l.next_id.wrapping_add(1).max(2);
                l.next_id
            }
            None => 2,
        }
    }

    fn lost(&mut self, message: String) {
        if let Some(link) = self.link.take() {
            link.ws.close();
        }
        self.devices.clear();
        self.scheduler = None;
        self.driving = None;
        self.delayed.clear();
        self.note(|s| {
            s.intiface = Link::Failed(message);
            s.devices.clear();
            s.selected = None;
            s.scanning = false;
        });
    }

    fn connect(&mut self) {
        let settings = settings::get();
        self.latency_ms = i64::from(settings.latency_ms);
        if let Some(s) = &mut self.scheduler {
            s.set_latency(self.latency_ms);
        }
        self.connect_to(&settings.intiface_url);
    }

    fn connect_to(&mut self, url: &str) {
        self.note(|s| s.intiface = Link::Connecting);
        let result = (|| -> Result<Link2, String> {
            let mut ws = WsClient::connect(url).map_err(|e| e.to_string())?;
            ws.send_text(&buttplug::request_server_info(1))
                .map_err(|e| e.to_string())?;
            let deadline = Instant::now() + HANDSHAKE_WAIT;
            loop {
                if Instant::now() > deadline {
                    return Err("Intiface did not answer the handshake.".to_string());
                }
                match ws
                    .recv(Duration::from_millis(200))
                    .map_err(|e| e.to_string())?
                {
                    Some(Message::Text(text)) => {
                        for msg in buttplug::parse(&text) {
                            match msg {
                                Incoming::ServerInfo { max_ping_ms, .. } => {
                                    return Ok(Link2 {
                                        ws,
                                        next_id: 1,
                                        max_ping_ms,
                                        last_ping_ms: 0,
                                    });
                                }
                                Incoming::Error { message, .. } => {
                                    return Err(format!("Intiface refused: {message}"));
                                }
                                _ => {}
                            }
                        }
                    }
                    Some(Message::Closed) => {
                        return Err("Intiface closed the connection.".to_string());
                    }
                    None => {}
                }
            }
        })();
        match result {
            Ok(link) => {
                self.link = Some(link);
                self.note(|s| s.intiface = Link::Ready);
                let (list, scan) = (self.id(), self.id());
                self.send(&buttplug::request_device_list(list));
                self.send(&buttplug::start_scanning(scan));
                self.note(|s| s.scanning = true);
            }
            Err(message) => self.note(|s| s.intiface = Link::Failed(message)),
        }
    }

    fn rebuild(&mut self) {
        self.stop_device();
        self.scheduler = None;
        let (Some(loaded), Some(device)) = (&self.loaded, self.pick()) else {
            return;
        };
        let mode = if device.is_linear() {
            Mode::Linear
        } else {
            Mode::Scalar
        };
        let mut scheduler = Scheduler::new(
            Arc::new(loaded.script.baked(loaded.invert)),
            mode,
            loaded.offset_ms,
            self.latency_ms,
            DEVICE_GAP_MS,
        );
        if let Some(sample) = self.last_sample {
            // Re-primed on the next tick with the worker clock.
            scheduler.sample(0, sample);
        }
        self.driving = Some(device.index);
        self.scheduler = Some(scheduler);
    }

    /// Stops the device being driven (and nothing else).
    fn stop_device(&mut self) {
        if let Some(index) = self.driving
            && self.link.is_some()
        {
            let id = self.id();
            self.send(&buttplug::stop_device(id, index));
        }
        if let Some(s) = &mut self.scheduler {
            s.stop();
        }
    }

    fn stop_everything(&mut self) {
        self.delayed.clear();
        if self.link.is_some() {
            let id = self.id();
            self.send(&buttplug::stop_all(id));
        }
        if let Some(s) = &mut self.scheduler {
            s.stop();
        }
    }

    fn deliver(&mut self, out: Out) {
        let Some(device) = self
            .driving
            .and_then(|i| self.devices.iter().find(|d| d.index == i))
            .cloned()
        else {
            return;
        };
        let id = self.id();
        let frame = match out {
            Out::Move { pos, duration_ms } => {
                let index = device.linear.first().map_or(0, |f| f.index);
                buttplug::linear_cmd(id, device.index, index, duration_ms, pos)
            }
            Out::Level(level) => {
                let Some(feature) = device.scalar.first() else {
                    return;
                };
                buttplug::scalar_cmd(
                    id,
                    device.index,
                    feature.index,
                    level,
                    &feature.actuator_type,
                )
            }
            Out::Stop => buttplug::stop_device(id, device.index),
        };
        self.send(&frame);
    }

    fn test_stroke(&mut self, now_ms: u64) {
        let Some(device) = self.pick().cloned() else {
            return;
        };
        let (a, b, c) = (self.id(), self.id(), self.id());
        if device.is_linear() {
            let index = device.linear.first().map_or(0, |f| f.index);
            self.send(&buttplug::linear_cmd(a, device.index, index, 400, 1.0));
            self.delayed.push((
                now_ms + 450,
                buttplug::linear_cmd(b, device.index, index, 400, 0.0),
            ));
        } else if let Some(f) = device.scalar.first() {
            self.send(&buttplug::scalar_cmd(
                a,
                device.index,
                f.index,
                0.5,
                &f.actuator_type,
            ));
            self.delayed
                .push((now_ms + 600, buttplug::stop_device(b, device.index)));
        }
        let _ = c;
    }

    fn pump_incoming(&mut self, now_ms: u64) {
        for _ in 0..16 {
            let Some(link) = &mut self.link else {
                return;
            };
            let message = match link.ws.recv(Duration::from_millis(1)) {
                Ok(Some(m)) => m,
                Ok(None) => break,
                Err(e) => {
                    self.lost(e.to_string());
                    return;
                }
            };
            match message {
                Message::Closed => {
                    self.lost("Intiface closed the connection.".to_string());
                    return;
                }
                Message::Text(text) => {
                    for msg in buttplug::parse(&text) {
                        self.on_message(msg);
                    }
                }
            }
        }
        // Keep the server's ping timer satisfied.
        let due = self
            .link
            .as_ref()
            .filter(|l| l.max_ping_ms > 0)
            .is_some_and(|l| now_ms.saturating_sub(l.last_ping_ms) >= l.max_ping_ms / 2);
        if due {
            let id = self.id();
            if self.send(&buttplug::ping(id))
                && let Some(l) = &mut self.link
            {
                l.last_ping_ms = now_ms;
            }
        }
    }

    fn on_message(&mut self, msg: Incoming) {
        match msg {
            Incoming::DeviceList(list) => {
                self.devices = list;
                self.after_devices_changed();
            }
            Incoming::DeviceAdded(device) => {
                self.devices.retain(|d| d.index != device.index);
                self.devices.push(device);
                self.after_devices_changed();
            }
            Incoming::DeviceRemoved { index } => {
                self.devices.retain(|d| d.index != index);
                if self.driving == Some(index) {
                    self.driving = None;
                    self.scheduler = None;
                }
                self.after_devices_changed();
            }
            Incoming::ScanningFinished => self.note(|s| s.scanning = false),
            Incoming::Error { message, .. } => self.note(|s| s.intiface = Link::Failed(message)),
            Incoming::Ok { .. } | Incoming::ServerInfo { .. } | Incoming::Other => {}
        }
    }

    fn after_devices_changed(&mut self) {
        self.publish_devices();
        if self.loaded.is_some() && self.scheduler.is_none() {
            self.rebuild();
        }
    }
}

impl Driver for IntifaceDriver {
    fn handle(&mut self, cmd: Cmd, now_ms: u64) {
        match cmd {
            Cmd::Connect => self.connect(),
            Cmd::Disconnect => {
                self.stop_everything();
                if let Some(link) = self.link.take() {
                    link.ws.close();
                }
                self.devices.clear();
                self.scheduler = None;
                self.driving = None;
                self.note(|s| {
                    s.intiface = Link::Off;
                    s.devices.clear();
                    s.selected = None;
                    s.scanning = false;
                });
            }
            Cmd::Load(loaded) => {
                self.loaded = Some(loaded);
                self.rebuild();
            }
            Cmd::Unload => {
                self.stop_device();
                self.loaded = None;
                self.scheduler = None;
            }
            Cmd::Sample(sample) => {
                self.last_sample = Some(sample);
                if let Some(s) = &mut self.scheduler {
                    s.sample(now_ms, sample);
                }
            }
            Cmd::Offset(offset) => {
                if let Some(l) = &mut self.loaded {
                    l.offset_ms = offset;
                }
                if let Some(s) = &mut self.scheduler {
                    s.set_offset(offset);
                }
            }
            Cmd::Select(index) => {
                self.selected = index;
                self.publish_devices();
                if self.loaded.is_some() {
                    self.rebuild();
                }
            }
            Cmd::Scan(on) => {
                let id = self.id();
                let frame = if on {
                    buttplug::start_scanning(id)
                } else {
                    buttplug::stop_scanning(id)
                };
                if self.send(&frame) {
                    self.note(|s| s.scanning = on);
                }
            }
            Cmd::TestStroke => self.test_stroke(now_ms),
            Cmd::StopAll => self.stop_everything(),
            Cmd::Shutdown => {
                self.stop_everything();
                if let Some(link) = self.link.take() {
                    link.ws.close();
                }
            }
        }
    }

    fn tick(&mut self, now_ms: u64) {
        if self.link.is_none() {
            return;
        }
        self.pump_incoming(now_ms);
        let due: Vec<String> = {
            let (ready, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.delayed)
                .into_iter()
                .partition(|(at, _)| *at <= now_ms);
            self.delayed = later;
            ready.into_iter().map(|(_, f)| f).collect()
        };
        for frame in due {
            self.send(&frame);
        }
        if let Some(out) = self.scheduler.as_mut().and_then(|s| s.tick(now_ms)) {
            self.deliver(out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::funscript::ws::tests::{accept, read_client_frame, server_frame};
    use phoenix_media::funscript::parse;
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};

    fn shared() -> Shared {
        Arc::new(Mutex::new(Status::default()))
    }

    fn script() -> Arc<Funscript> {
        Arc::new(
            parse(br#"{"actions":[{"at":0,"pos":0},{"at":1000,"pos":100},{"at":2000,"pos":0}]}"#)
                .unwrap(),
        )
    }

    fn loaded() -> Loaded {
        Loaded {
            script: script(),
            invert: false,
            offset_ms: 0,
        }
    }

    fn playing(ms: i64) -> Sample {
        Sample {
            video_ms: ms,
            rate: 1.0,
            playing: true,
        }
    }

    const DEVICES: &str = r#"[{"DeviceList":{"Id":2,"Devices":[{"DeviceName":"Stroker","DeviceIndex":3,"DeviceMessages":{"LinearCmd":[{"StepCount":100,"ActuatorType":"Linear"}]}}]}}]"#;

    /// A fake Intiface: answers the handshake, reports one linear device, and forwards every
    /// client frame (as text) to the returned channel. `drop_after` closes the socket once that
    /// many frames have been seen.
    fn fake_intiface(
        drop_after: Option<usize>,
    ) -> (String, mpsc::Receiver<String>, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = accept(&listener);
            let mut seen = 0;
            loop {
                let (op, payload) = read_client_frame(&mut stream);
                if op == 8 {
                    return;
                }
                let text = String::from_utf8(payload).unwrap();
                seen += 1;
                if text.contains("RequestServerInfo") {
                    let reply = r#"[{"ServerInfo":{"Id":1,"ServerName":"Fake","MessageVersion":3,"MaxPingTime":0}}]"#;
                    stream
                        .write_all(&server_frame(1, true, reply.as_bytes()))
                        .unwrap();
                } else if text.contains("RequestDeviceList") {
                    stream
                        .write_all(&server_frame(1, true, DEVICES.as_bytes()))
                        .unwrap();
                }
                tx.send(text).unwrap();
                if drop_after == Some(seen) {
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                    return;
                }
            }
        });
        (url, rx, handle)
    }

    fn wait_for_devices(d: &mut IntifaceDriver, now: &mut u64) {
        for _ in 0..200 {
            d.tick(*now);
            *now += 5;
            if !d.devices.is_empty() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("the device list never arrived");
    }

    fn frames(rx: &mpsc::Receiver<String>) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(f) = rx.recv_timeout(Duration::from_millis(150)) {
            out.push(f);
        }
        out
    }

    #[test]
    fn intiface_drives_a_linear_device_and_stops_on_pause_stop_all_and_shutdown() {
        let (url, rx, server) = fake_intiface(None);
        let status = shared();
        let mut d = IntifaceDriver::new(status.clone(), None);
        d.connect_to(&url);
        assert_eq!(status.lock().unwrap().intiface, Link::Ready);
        let mut now = 0;
        wait_for_devices(&mut d, &mut now);
        assert_eq!(status.lock().unwrap().devices[0].name, "Stroker");

        d.handle(Cmd::Load(loaded()), now);
        d.handle(Cmd::Sample(playing(0)), now);
        d.tick(now);
        // Playing: a stroke to the next action over its duration.
        d.handle(Cmd::Sample(playing(1_000)), now + 1_000);
        d.tick(now + 1_000);
        // Pausing stops the device.
        d.handle(
            Cmd::Sample(Sample {
                video_ms: 1_100,
                rate: 1.0,
                playing: false,
            }),
            now + 1_100,
        );
        d.tick(now + 1_100);
        // Stop-all (viewer closed) and shutdown (app exit) both send StopAllDevices.
        d.handle(Cmd::StopAll, now + 1_200);
        d.handle(Cmd::Shutdown, now + 1_300);
        let got = frames(&rx);
        server.join().unwrap();
        let joined = got.join("\n");
        assert!(
            got.iter()
                .any(|f| f.contains("LinearCmd") && f.contains("\"DeviceIndex\":3")),
            "{joined}"
        );
        let first_move = got.iter().position(|f| f.contains("LinearCmd")).unwrap();
        let stop_device = got
            .iter()
            .position(|f| f.contains("StopDeviceCmd"))
            .expect("pause stops the device");
        assert!(stop_device > first_move, "{joined}");
        assert!(
            got.iter().filter(|f| f.contains("StopAllDevices")).count() >= 2,
            "stop-all and shutdown: {joined}"
        );
    }

    #[test]
    fn a_lost_connection_fails_safe_and_is_reported() {
        let (url, rx, server) = fake_intiface(Some(2));
        let status = shared();
        let mut d = IntifaceDriver::new(status.clone(), None);
        d.handle(Cmd::Load(loaded()), 0);
        d.connect_to(&url);
        d.handle(Cmd::Sample(playing(0)), 0);
        for i in 0..200 {
            d.tick(i * 5);
            if matches!(status.lock().unwrap().intiface, Link::Failed(_)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = frames(&rx);
        server.join().unwrap();
        let s = status.lock().unwrap().clone();
        assert!(matches!(s.intiface, Link::Failed(_)), "{s:?}");
        assert!(s.devices.is_empty());
        assert!(
            d.link.is_none() && d.scheduler.is_none(),
            "nothing keeps driving a dead connection"
        );
        // Further commands are harmless.
        d.handle(Cmd::Sample(playing(500)), 2_000);
        d.tick(2_005);
        d.handle(Cmd::StopAll, 2_010);
    }

    #[test]
    fn a_connection_refusal_is_explained() {
        // Keep the port reserved but not listening. A parallel integration test
        // could claim a dropped listener's port and answer a different protocol.
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let port = socket.local_addr().unwrap().port();
        let status = shared();
        let mut d = IntifaceDriver::new(status.clone(), None);
        d.connect_to(&format!("ws://127.0.0.1:{port}"));
        let Link::Failed(why) = status.lock().unwrap().intiface.clone() else {
            panic!()
        };
        // macOS drops a SYN to a bound but non-listening port instead of refusing it, so there
        // the reserved port reads as a timeout.
        assert!(
            why.contains("Intiface")
                || why.contains("Nothing is listening")
                || (cfg!(target_os = "macos") && why.contains("did not answer")),
            "{why}"
        );
    }

    #[test]
    fn the_watchdog_stops_a_device_when_the_ui_stops_reporting() {
        let (url, rx, server) = fake_intiface(None);
        let mut d = IntifaceDriver::new(shared(), None);
        d.connect_to(&url);
        let mut now = 0;
        wait_for_devices(&mut d, &mut now);
        d.handle(Cmd::Load(loaded()), now);
        d.handle(Cmd::Sample(playing(0)), now);
        d.tick(now);
        // No more samples for longer than the watchdog allows.
        d.tick(now + super::super::scheduler::WATCHDOG_MS + 10);
        d.handle(Cmd::Shutdown, now + 5_000);
        let got = frames(&rx);
        server.join().unwrap();
        let first_move = got
            .iter()
            .position(|f| f.contains("LinearCmd"))
            .expect("it was driving");
        assert!(
            got.iter()
                .skip(first_move)
                .any(|f| f.contains("StopDeviceCmd")),
            "{got:?}"
        );
    }

    #[test]
    fn test_stroke_goes_out_and_back() {
        let (url, rx, server) = fake_intiface(None);
        let mut d = IntifaceDriver::new(shared(), None);
        d.connect_to(&url);
        let mut now = 0;
        wait_for_devices(&mut d, &mut now);
        d.handle(Cmd::TestStroke, now);
        d.tick(now + 500);
        d.handle(Cmd::Shutdown, now + 600);
        let got = frames(&rx);
        server.join().unwrap();
        let strokes: Vec<&String> = got.iter().filter(|f| f.contains("LinearCmd")).collect();
        assert_eq!(strokes.len(), 2, "{got:?}");
        assert!(strokes[0].contains("\"Position\":1.0") && strokes[1].contains("\"Position\":0.0"));
    }

    #[test]
    fn handy_driver_stops_nothing_when_it_never_played() {
        // A driver with no connection must not panic on any command.
        let mut d = HandyDriver::new(shared(), None);
        d.handle(Cmd::Load(loaded()), 0);
        d.handle(Cmd::Sample(playing(0)), 1);
        d.tick(2);
        d.handle(Cmd::StopAll, 3);
        d.handle(Cmd::Unload, 4);
        d.handle(Cmd::Shutdown, 5);
        let _ = TcpStream::connect("127.0.0.1:9").err();
    }
}
