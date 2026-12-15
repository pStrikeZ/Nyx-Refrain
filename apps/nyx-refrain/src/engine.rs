//! Streaming engine for the GUI: a background thread with its own tokio runtime that owns
//! the AirPlay 2 session. The UI sends [`Cmd`]s and reads [`Shared`] state.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub trait Notifier: Send + Sync + 'static {
    fn wake(&self);
}

impl<F: Fn() + Send + Sync + 'static> Notifier for F {
    fn wake(&self) {
        (self)();
    }
}

impl<N: Notifier + ?Sized> Notifier for Arc<N> {
    fn wake(&self) {
        (**self).wake();
    }
}
use raop::ap2::session::{Ap2Config, Ap2Error, Ap2Session, MIN_SYNC_LATENCY_MS};
use tokio::sync::mpsc;

#[derive(Clone, Debug, PartialEq)]
pub struct DeviceEntry {
    pub name: String,
    pub addr: SocketAddr,
    pub features: Option<String>,
}

#[derive(Clone, Debug)]
pub struct StartParams {
    pub device: DeviceEntry,
    pub sync_latency_ms: i32,
    pub volume_pct: f32,
    pub send_now_playing: bool,
    pub remote_control: bool,
    pub capture_mode: crate::settings::CaptureMode,
    /// Mute this PC's speakers while streaming (Windows, per-process capture only).
    pub mute_local: bool,
    /// Output (endpoint ID) to make the default while streaming (Windows).
    pub stream_output: Option<String>,
}

pub enum Cmd {
    /// User started streaming (remembered for [`Settings::resume_on_launch`]).
    ///
    /// [`Settings::resume_on_launch`]: crate::settings::Settings::resume_on_launch
    Start(StartParams),
    /// User stopped streaming (forgets the session to resume).
    Stop,
    /// Quit or display off: stop without changing the manual launch preference.
    Suspend,
    /// Start the saved speaker on a new wake, independently of launch preferences.
    #[cfg(windows)]
    DisplayWake,
    SetVolume(f32),
    SetSendNowPlaying(bool),
    SetRemoteControl(bool),
    SetMuteLocal(bool),
    SetStreamOutput(Option<String>),
    Discover,
    CheckFirewall,
    #[allow(dead_code)]
    FixFirewall,
    #[allow(dead_code)]
    AttachSettings(Arc<Mutex<crate::settings::Settings>>),
}

#[derive(Clone, Debug, PartialEq)]
pub enum EngineError {
    Capture(String),
    NotSupported(String),
    Connect(String),
    /// Connecting failed and the receiver is on none of this PC's LAN subnets (e.g. it is
    /// reached through a VPN / TUN route). AirPlay needs the receiver to connect back to
    /// the sender (events, timing, retransmits), which such routes normally prevent.
    NotLocal(String),
    Interrupted(String),
}

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq)]
pub enum FirewallError {
    Cancelled,
    InstallFailed(String),
    CheckFailed(String),
    Other(String),
}

/// Windows Firewall state for this program (see `netutil::firewall`).
// Variants are platform specific (NotApplicable only off Windows, the rest only on Windows).
#[allow(dead_code)]
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Firewall {
    #[default]
    Unknown,
    Checking,
    Ok,
    /// Inbound traffic is likely dropped; `blocked` = a block rule exists.
    NeedsFix {
        blocked: bool,
    },
    Fixing,
    Failed(FirewallError),
    /// Not Windows.
    NotApplicable,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum State {
    #[default]
    Idle,
    Connecting,
    Streaming,
    Error(EngineError),
}

#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub since: Option<Instant>,
    pub packets_sent: u64,
    pub retransmits: u64,
    pub buffer_fill: usize,
    pub drift_ppm: f64,
    pub dropped: u64,
    pub discontinuities: u64,
}

#[derive(Clone, Debug, Default)]
pub struct Shared {
    pub state: State,
    pub devices: Vec<DeviceEntry>,
    pub discovering: bool,
    pub stats: Stats,
    pub firewall: Firewall,
    pub track_title: Option<String>,
    /// Streaming, but the default output couldn't be switched to the chosen one (missing,
    /// or switching failed) or it was unplugged since.
    pub output_missed: bool,
}

#[derive(Clone)]
pub struct Engine {
    tx: mpsc::UnboundedSender<Cmd>,
    pub shared: Arc<Mutex<Shared>>,
}

impl Engine {
    pub fn spawn(notifier: Arc<dyn Notifier>) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Mutex::new(Shared::default()));
        let s = shared.clone();
        std::thread::Builder::new()
            .name("nyx-engine".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                    .expect("tokio runtime");
                rt.block_on(run(rx, s, notifier));
            })
            .expect("spawn engine thread");
        let engine = Self { tx, shared };
        engine.send(Cmd::Discover);
        engine.send(Cmd::CheckFirewall);
        engine
    }

    pub fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
    }

    #[allow(dead_code)]
    pub fn attach_settings(&self, settings: Arc<Mutex<crate::settings::Settings>>) {
        let _ = self.tx.send(Cmd::AttachSettings(settings));
    }

    pub fn snapshot(&self) -> Shared {
        self.shared.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

/// 0–100 % → receiver dB (-30..0), 0 % = mute (-144).
pub use raop::volume::pct_to_db;

fn set_state(shared: &Arc<Mutex<Shared>>, notifier: &dyn Notifier, st: State) {
    if let Ok(mut g) = shared.lock() {
        g.state = st;
    }
    notifier.wake();
}

/// How long a launch keeps trying to resume the last session (network / mDNS may still be
/// coming up right after login).
const RESUME_WINDOW: Duration = Duration::from_secs(120);
/// After this long without discovering the saved device by name, try its saved address.
const RESUME_ADDR_GRACE: Duration = Duration::from_secs(20);
const RESUME_FIRST_BACKOFF: Duration = Duration::from_secs(3);
const RESUME_MAX_BACKOFF: Duration = Duration::from_secs(15);

/// How long a session interrupted by the network keeps reconnecting (the Linux virtual sink
/// stays in place meanwhile) before giving up with an error.
const RECONNECT_WINDOW: Duration = Duration::from_secs(60);

/// In-progress resume: of the session that was streaming when the app last exited, or of a
/// session the network interrupted.
struct Resume {
    since: Instant,
    window: Duration,
    next_attempt: Instant,
    backoff: Duration,
    last_error: Option<EngineError>,
    /// Reconnect: the interrupted session's parameters (instead of the saved device).
    retry: Option<StartParams>,
}

impl Resume {
    fn new(now: Instant) -> Self {
        Self {
            since: now,
            window: RESUME_WINDOW,
            next_attempt: now,
            backoff: RESUME_FIRST_BACKOFF,
            last_error: None,
            retry: None,
        }
    }

    fn reconnect(now: Instant, params: StartParams, err: EngineError) -> Self {
        Self {
            window: RECONNECT_WINDOW,
            last_error: Some(err),
            retry: Some(params),
            ..Self::new(now)
        }
    }
}

/// Start parameters for resuming: the saved device once discovery finds it by name, or (after
/// [`RESUME_ADDR_GRACE`]) its saved address.
fn resume_params(
    s: &crate::settings::Settings,
    devices: &[DeviceEntry],
    allow_addr: bool,
) -> Option<StartParams> {
    let discovered = s
        .device_name
        .as_ref()
        .and_then(|name| devices.iter().find(|d| &d.name == name).cloned());
    let device = discovered.or_else(|| {
        let addr =
            crate::tray_menu::parse_addr(s.device_addr.as_deref()?).filter(|_| allow_addr)?;
        Some(DeviceEntry {
            name: s.device_name.clone().unwrap_or_else(|| format!("{addr}")),
            addr,
            features: None,
        })
    })?;
    Some(StartParams {
        device,
        sync_latency_ms: s.profile.sync_latency_ms(s.custom_sync_latency_ms),
        volume_pct: s.volume_pct,
        send_now_playing: s.send_now_playing,
        remote_control: s.remote_control,
        capture_mode: s.capture_mode,
        mute_local: s.mute_local,
        stream_output: s.stream_output.clone(),
    })
}

/// Whether `addr` is on the subnet of one of this machine's physical (non-VPN) interfaces.
fn on_local_subnet(addr: SocketAddr) -> bool {
    let std::net::IpAddr::V4(ip) = addr.ip() else {
        return true; // not checked; keep the original error
    };
    if ip.is_loopback() {
        return true;
    }
    netutil::enumerate_and_classify_interfaces(&netutil::ClassificationConfig::default())
        .map(|ifaces| {
            ifaces
                .iter()
                .any(|c| c.is_usable_physical && c.iface.contains_ipv4(ip))
        })
        .unwrap_or(true)
}

fn explain_not_local(addr: SocketAddr, err: EngineError) -> EngineError {
    match err {
        EngineError::Connect(msg) if !on_local_subnet(addr) => EngineError::NotLocal(msg),
        other => other,
    }
}

/// Quick TCP reachability check of a receiver before starting a session.
async fn reachable(addr: SocketAddr) -> Result<(), EngineError> {
    match tokio::time::timeout(
        Duration::from_millis(1500),
        tokio::net::TcpStream::connect(addr),
    )
    .await
    {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => Err(EngineError::Connect(e.to_string())),
        Err(_) => Err(EngineError::Connect(format!(
            "{addr} unreachable (timed out)"
        ))),
    }
}

fn remember_streaming(settings: &Option<Arc<Mutex<crate::settings::Settings>>>, streaming: bool) {
    if let Some(s) = settings
        && let Ok(mut s) = s.lock()
        && s.was_streaming != streaming
    {
        s.was_streaming = streaming;
        s.save();
    }
}

#[cfg(windows)]
type LocalMute = capture::wasapi::EndpointMuteGuard;
#[cfg(not(windows))]
type LocalMute = ();

/// Mutes this PC's speakers (`want`) or unmutes them if we muted them, also when an earlier
/// run muted them and exited without unmuting ([`Settings::local_muted`]). Speakers the user
/// muted are left alone.
///
/// [`Settings::local_muted`]: crate::settings::Settings::local_muted
fn set_local_mute(
    mute: &mut Option<LocalMute>,
    want: bool,
    settings: &Option<Arc<Mutex<crate::settings::Settings>>>,
) {
    #[cfg(windows)]
    {
        let left_muted = settings
            .as_ref()
            .and_then(|s| s.lock().ok().map(|s| s.local_muted))
            .unwrap_or(false);
        if mute.is_none() && (want || left_muted) {
            match LocalMute::mute_default(left_muted) {
                Ok(g) => *mute = g,
                Err(e) => tracing_like_warn(&format!("muting the speakers failed: {e}")),
            }
        }
        if !want {
            *mute = None;
        }
        if let Some(s) = settings
            && let Ok(mut s) = s.lock()
            && s.local_muted != mute.is_some()
        {
            s.local_muted = mute.is_some();
            s.save();
        }
    }
    #[cfg(not(windows))]
    let _ = (mute, want, settings);
}

#[cfg(windows)]
type OutputSwitch = capture::wasapi::DefaultOutputGuard;
#[cfg(not(windows))]
type OutputSwitch = ();

#[derive(Default)]
struct StreamOutput {
    #[cfg_attr(not(windows), allow(dead_code))]
    guard: Option<OutputSwitch>,
    /// (ours, the output it replaced, the communications output it replaced, the default
    /// then) when stopping found another output the default (a headset turned on): if that
    /// output is later unplugged and Windows or its app falls back to ours, we switch back
    /// once. See [`OutputSwitch::hand_back`].
    handed_off: Option<(String, String, Option<String>, String)>,
}

/// Makes `want` (an endpoint ID) the default output, or switches back to the output it
/// replaced, also when an earlier run switched and exited without switching back
/// ([`Settings::switched_output`]). Returns whether switching to `want` failed (it is not
/// connected, or Windows refused); streaming then goes on with the current output.
///
/// [`Settings::switched_output`]: crate::settings::Settings::switched_output
fn set_stream_output(
    switch: &mut StreamOutput,
    want: Option<&str>,
    settings: &Option<Arc<Mutex<crate::settings::Settings>>>,
) -> bool {
    #[cfg(windows)]
    {
        let mut missed = false;
        let left = settings
            .as_ref()
            .and_then(|s| s.lock().ok().and_then(|s| s.switched_output.clone()));
        if switch.guard.is_none()
            && let Some(left) = left
        {
            switch.guard = Some(OutputSwitch::adopt(
                left.to,
                left.from,
                left.from_communications,
            ));
        }
        if want.is_some() {
            switch.handed_off = None;
        }
        if let Some(g) = switch.guard.take_if(|g| want != Some(g.target_id())) {
            if !g.is_current()
                && let Some(default) = OutputSwitch::current_default()
            {
                switch.handed_off = Some((
                    g.target_id().into(),
                    g.previous_id().into(),
                    g.previous_communications_id().map(Into::into),
                    default,
                ));
            }
            drop(g);
        }
        if switch.guard.is_none()
            && let Some(id) = want
        {
            match OutputSwitch::switch_to(id) {
                Ok(g) => switch.guard = g,
                Err(e) => {
                    tracing_like_warn(&format!("switching the default output failed: {e}"));
                    missed = true;
                }
            }
        }
        remember_switched_output(&switch.guard, settings);
        missed
    }
    #[cfg(not(windows))]
    {
        let _ = (switch, want, settings);
        false
    }
}

/// Saves the switch we hold (see [`set_stream_output`]) for a later run to undo.
#[cfg(windows)]
fn remember_switched_output(
    switch: &Option<OutputSwitch>,
    settings: &Option<Arc<Mutex<crate::settings::Settings>>>,
) {
    let switched = switch.as_ref().map(|g| crate::settings::SwitchedOutput {
        from: g.previous_id().to_string(),
        from_communications: g.previous_communications_id().map(Into::into),
        to: g.target_id().to_string(),
    });
    if let Some(s) = settings
        && let Ok(mut s) = s.lock()
        && s.switched_output != switched
    {
        s.switched_output = switched;
        s.save();
    }
}

/// While streaming: our output was unplugged (Windows picked another). Lets go of the switch
/// without switching back; returns whether it did. Another output picked meanwhile (by the
/// user, or a headset app on power-on) keeps the switch: that app may switch back to ours
/// later, and stopping then still restores the output we replaced (stopping while the other
/// output is the default keeps it).
fn output_switch_lost(
    switch: &mut StreamOutput,
    settings: &Option<Arc<Mutex<crate::settings::Settings>>>,
) -> bool {
    #[cfg(windows)]
    if let Some(g) = switch
        .guard
        .take_if(|g| !g.is_current() && !g.target_connected())
    {
        g.release();
        remember_switched_output(&switch.guard, settings);
        return true;
    }
    #[cfg(not(windows))]
    let _ = (switch, settings);
    false
}

/// Not streaming: see [`StreamOutput::handed_off`].
fn hand_back_output(switch: &mut StreamOutput) {
    #[cfg(windows)]
    if let Some((ours, theirs, their_communications, stopped_on)) = &switch.handed_off {
        match OutputSwitch::hand_back(ours, theirs, their_communications.as_deref(), stopped_on) {
            Ok(true) => switch.handed_off = None,
            Ok(false) => {}
            Err(e) => {
                tracing_like_warn(&format!("switching the default output back failed: {e}"));
                switch.handed_off = None;
            }
        }
    }
    #[cfg(not(windows))]
    let _ = switch;
}

fn set_output_missed(shared: &Arc<Mutex<Shared>>, notifier: &dyn Notifier, missed: bool) {
    if let Ok(mut g) = shared.lock()
        && g.output_missed != missed
    {
        g.output_missed = missed;
        notifier.wake();
    }
}

#[cfg(target_os = "linux")]
type SinkVol = capture::pipewire::SinkVolume;
#[cfg(not(target_os = "linux"))]
type SinkVol = ();

/// Also returns whether the source captures before the speakers (process loopback), so
/// muting them leaves the stream untouched.
#[cfg(windows)]
fn make_source(
    _initial_volume_pct: f32,
    capture_mode: crate::settings::CaptureMode,
) -> anyhow::Result<(Box<dyn capture::AudioSource + Send>, bool)> {
    use capture::wasapi::{
        ProcessLoopbackConfig, ProcessLoopbackMode, ProcessLoopbackSource, WasapiLoopbackSource,
    };
    match capture_mode {
        crate::settings::CaptureMode::Process => {
            let config = ProcessLoopbackConfig {
                mode: ProcessLoopbackMode::ExcludeProcessTree,
                ..ProcessLoopbackConfig::new(std::process::id())
            };
            match ProcessLoopbackSource::with_config(config) {
                Ok(src) => {
                    eprintln!("nyx-refrain: capturing via WASAPI process loopback");
                    Ok((Box::new(src), true))
                }
                Err(e) => {
                    tracing_like_warn(&format!(
                        "process loopback failed ({e}), falling back to endpoint loopback"
                    ));
                    let src = WasapiLoopbackSource::with_config(Default::default())
                        .map_err(|e| anyhow::anyhow!("WASAPI endpoint loopback: {e}"))?;
                    Ok((Box::new(src), false))
                }
            }
        }
        crate::settings::CaptureMode::Endpoint => {
            let src = WasapiLoopbackSource::with_config(Default::default())
                .map_err(|e| anyhow::anyhow!("WASAPI endpoint loopback: {e}"))?;
            eprintln!("nyx-refrain: capturing via WASAPI endpoint loopback");
            Ok((Box::new(src), false))
        }
    }
}

#[cfg(target_os = "linux")]
fn make_source(
    initial_volume_pct: f32,
    _capture_mode: crate::settings::CaptureMode,
) -> anyhow::Result<(
    Box<dyn capture::AudioSource + Send>,
    Option<capture::pipewire::SinkVolumeControl>,
)> {
    let mute = initial_volume_pct <= 0.0;
    let initial_volume = Some(capture::pipewire::SinkVolume::new(initial_volume_pct, mute));
    let src = capture::pipewire::PipeWireSinkSource::new(capture::pipewire::PipeWireSinkConfig {
        node_name: "nyx_refrain_airplay".into(),
        node_description: "Nyx Refrain (AirPlay)".into(),
        set_default: true,
        initial_volume,
    })
    .map_err(|e| anyhow::anyhow!("PipeWire sink: {e}"))?;
    let vc = src.volume_control();
    Ok((Box::new(src), Some(vc)))
}

#[cfg(not(any(windows, target_os = "linux")))]
fn make_source(
    _initial_volume_pct: f32,
    _capture_mode: crate::settings::CaptureMode,
) -> anyhow::Result<(Box<dyn capture::AudioSource + Send>, bool)> {
    // Development stand-in on other platforms: a quiet 440 Hz tone.
    Ok((
        Box::new(capture::sources::sine::SineSource::new(
            440.0, -30.0, 44_100, 2,
        )),
        false,
    ))
}

/// Capture side of a session that outlives it. On Linux this is the virtual sink (the
/// default output): removing it while a dropped session reconnects would break the players'
/// streams, and most players pause when that happens.
#[cfg(target_os = "linux")]
struct Capture {
    source: SharedSource,
    vol_ctrl: Option<capture::pipewire::SinkVolumeControl>,
    vol_rx: tokio::sync::watch::Receiver<Option<SinkVol>>,
}

/// Windows loopback capture is simply reopened per session.
#[cfg(not(target_os = "linux"))]
enum Capture {}

/// Hands one capture source to successive sessions; a session stopping does not stop it
/// (dropping the last handle does).
#[cfg(target_os = "linux")]
#[derive(Clone)]
struct SharedSource(Arc<Mutex<Box<dyn capture::AudioSource + Send>>>);

#[cfg(target_os = "linux")]
impl SharedSource {
    fn lock(&self) -> std::sync::MutexGuard<'_, Box<dyn capture::AudioSource + Send>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(target_os = "linux")]
impl capture::AudioSource for SharedSource {
    fn sample_rate(&self) -> u32 {
        self.lock().sample_rate()
    }

    fn channels(&self) -> u16 {
        self.lock().channels()
    }

    fn read_chunk(
        &mut self,
        max_frames: usize,
    ) -> Result<Option<capture::AudioChunk>, Box<dyn std::error::Error + Send + Sync>> {
        self.lock().read_chunk(max_frames)
    }

    fn start(&mut self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.lock().start()
    }

    fn is_live(&self) -> bool {
        self.lock().is_live()
    }

    fn data_signal(&self) -> Option<Arc<capture::DataSignal>> {
        self.lock().data_signal()
    }
}

#[cfg(target_os = "linux")]
fn new_capture(p: &StartParams) -> Result<Capture, EngineError> {
    let (source, vol_ctrl) = make_source(p.volume_pct, p.capture_mode)
        .map_err(|e| EngineError::Capture(e.to_string()))?;
    let (vol_tx, vol_rx) = tokio::sync::watch::channel(None);
    if let Some(vc) = &vol_ctrl {
        vc.on_change(move |v| {
            let _ = vol_tx.send(Some(v));
        });
    }
    Ok(Capture {
        source: SharedSource(Arc::new(Mutex::new(source))),
        vol_ctrl,
        vol_rx,
    })
}

struct Running {
    session: Ap2Session,
    metrics: pipeline::SharedPipelineMetrics,
    params: StartParams,
    #[allow(dead_code)]
    send_now_playing: bool,
    _now_playing_watcher: Option<nowplaying::NowPlayingWatcher>,
    /// Forward receiver playback commands to the now-playing session (needs the watcher).
    remote_control: bool,
    /// Muting this PC's speakers leaves the capture untouched (see [`make_source`]).
    local_mute_ok: bool,
    #[cfg(target_os = "linux")]
    capture: Capture,
}

impl Running {
    /// Tears down the session and hands back the capture for a later session (dropping it
    /// removes the Linux virtual sink).
    async fn stop(mut self) -> Option<Capture> {
        self._now_playing_watcher = None;
        self.session.stop().await;
        #[cfg(target_os = "linux")]
        return Some(self.capture);
        #[cfg(not(target_os = "linux"))]
        None
    }
}

async fn run(
    mut rx: mpsc::UnboundedReceiver<Cmd>,
    shared: Arc<Mutex<Shared>>,
    notifier: Arc<dyn Notifier>,
) {
    let mut running: Option<Running> = None;
    // Capture kept while an interrupted session reconnects (see [`Capture`]).
    let mut kept: Option<Capture> = None;
    let mut now_playing_rx: Option<tokio::sync::watch::Receiver<nowplaying::NowPlaying>> = None;
    let mut remote_rx: Option<mpsc::Receiver<raop::ap2::remote::Command>> = None;
    let mut last_sent_track: Option<nowplaying::NowPlaying> = None;
    let mut settings_ref: Option<Arc<Mutex<crate::settings::Settings>>> = None;
    let mut local_mute: Option<LocalMute> = None;
    let mut output_switch = StreamOutput::default();
    let mut hand_back_tick = tokio::time::interval(Duration::from_secs(1));
    #[cfg(target_os = "linux")]
    let mut last_receiver_vol: Option<f32> = None;
    let mut feedback = tokio::time::interval(Duration::from_secs(2));
    let mut refresh = tokio::time::interval(Duration::from_millis(500));
    let (disc_tx, mut disc_rx) = mpsc::unbounded_channel::<Vec<DeviceEntry>>();
    let (fw_tx, mut fw_rx) = mpsc::unbounded_channel::<Firewall>();
    // Commands issued by the engine itself (resume attempts); never closes.
    let (internal_tx, mut internal_rx) = mpsc::unbounded_channel::<Cmd>();
    let mut resume: Option<Resume> = None;
    let mut resume_tick = tokio::time::interval(Duration::from_secs(1));

    loop {
        tokio::select! {
            cmd = async {
                tokio::select! {
                    biased;
                    Some(c) = internal_rx.recv() => Some((c, true)),
                    c = rx.recv() => c.map(|c| (c, false)),
                }
            } => {
                let Some((cmd, internal)) = cmd else { break };
                let user_stop = matches!(cmd, Cmd::Stop);
                match cmd {
                    Cmd::AttachSettings(s) => {
                        let wants_resume = s.lock().is_ok_and(|s| {
                            s.resume_on_launch && s.was_streaming && s.has_saved_device()
                        });
                        settings_ref = Some(s);
                        if wants_resume && running.is_none() && resume.is_none() {
                            resume = Some(Resume::new(Instant::now()));
                            set_state(&shared, &*notifier, State::Connecting);
                        } else if running.is_none() {
                            // Not resuming: undo what an earlier run left in place.
                            set_local_mute(&mut local_mute, false, &settings_ref);
                            set_stream_output(&mut output_switch, None, &settings_ref);
                        }
                    }
                    #[cfg(windows)]
                    Cmd::DisplayWake => {
                        let saved = settings_ref.as_ref()
                            .is_some_and(|s| s.lock().is_ok_and(|s| s.has_saved_device()));
                        if saved && running.is_none() && resume.is_none() {
                            resume = Some(Resume::new(Instant::now()));
                            set_state(&shared, &*notifier, State::Connecting);
                        }
                    }
                    Cmd::Start(p) => {
                        if internal && resume.is_none() {
                            continue; // resume was cancelled since this attempt was queued
                        }
                        if !internal {
                            resume = None;
                            remember_streaming(&settings_ref, true);
                        }
                        if let Some(r) = running.take() {
                            kept = r.stop().await;
                        }
                        #[cfg(target_os = "linux")]
                        {
                            last_receiver_vol = None;
                        }
                        now_playing_rx = None;
                        remote_rx = None;
                        last_sent_track = None;
                        if let Ok(mut g) = shared.lock() {
                            g.track_title = None;
                        }
                        set_state(&shared, &*notifier, State::Connecting);
                        // Probe first: starting creates the Linux virtual sink (the new default
                        // output) before connecting, so an unreachable device would silence the
                        // desktop for a whole connect timeout.
                        let started = match reachable(p.device.addr).await {
                            Ok(()) => {
                                // Before capturing, so device loopback opens the new default.
                                let missed = set_stream_output(
                                    &mut output_switch,
                                    p.stream_output.as_deref(),
                                    &settings_ref,
                                );
                                set_output_missed(&shared, &*notifier, missed);
                                start(&p, &mut kept).await
                            }
                            Err(e) => Err(e),
                        }
                        .map_err(|e| explain_not_local(p.device.addr, e));
                        match started {
                            Ok((mut r, np_rx, r_rx)) => {
                                if let Ok(mut g) = shared.lock() {
                                    g.stats = Stats {
                                        since: Some(Instant::now()),
                                        ..Default::default()
                                    };
                                }
                                let np_candidate = np_rx.as_ref().map(|rx| rx.borrow().clone());
                                let decision = nowplaying::decide_metadata_send(
                                    last_sent_track.as_ref(),
                                    np_candidate.as_ref(),
                                    p.send_now_playing,
                                );
                                send_engine_metadata(
                                    &mut r.session,
                                    &decision,
                                    &mut last_sent_track,
                                )
                                .await;
                                if let Ok(mut g) = shared.lock() {
                                    g.track_title = if decision.is_placeholder
                                        || decision.track.title.is_empty()
                                    {
                                        None
                                    } else {
                                        Some(decision.track.title.clone())
                                    };
                                }
                                now_playing_rx = np_rx;
                                remote_rx = r_rx;
                                set_local_mute(
                                    &mut local_mute,
                                    p.mute_local && r.local_mute_ok,
                                    &settings_ref,
                                );
                                running = Some(r);
                                resume = None;
                                set_state(&shared, &*notifier, State::Streaming);
                            }
                            Err(e) => match resume.as_mut() {
                                // Resume attempt failed: stay "connecting" and retry.
                                Some(r) if internal => {
                                    r.last_error = Some(e);
                                    set_state(&shared, &*notifier, State::Connecting);
                                }
                                _ => {
                                    kept = None;
                                    set_local_mute(&mut local_mute, false, &settings_ref);
                                    set_stream_output(&mut output_switch, None, &settings_ref);
                                    set_output_missed(&shared, &*notifier, false);
                                    set_state(&shared, &*notifier, State::Error(e));
                                }
                            },
                        }
                    }
                    Cmd::Stop | Cmd::Suspend => {
                        if user_stop {
                            remember_streaming(&settings_ref, false);
                        }
                        resume = None;
                        // First: quitting waits only briefly for the engine.
                        set_local_mute(&mut local_mute, false, &settings_ref);
                        set_stream_output(&mut output_switch, None, &settings_ref);
                        set_output_missed(&shared, &*notifier, false);
                        if let Some(r) = running.take() {
                            r.stop().await;
                        }
                        kept = None;
                        now_playing_rx = None;
                        remote_rx = None;
                        last_sent_track = None;
                        if let Ok(mut g) = shared.lock() {
                            g.track_title = None;
                        }
                        set_state(&shared, &*notifier, State::Idle);
                    }
                    Cmd::SetSendNowPlaying(enabled) => {
                        if let Some(r) = running.as_mut() {
                            r.send_now_playing = enabled;
                            if enabled {
                                if now_playing_rx.is_none() {
                                    let watcher = nowplaying::NowPlayingWatcher::start();
                                    let rx = watcher.subscribe();
                                    let np = rx.borrow().clone();
                                    let decision = nowplaying::decide_metadata_send(
                                        last_sent_track.as_ref(),
                                        Some(&np),
                                        true,
                                    );
                                    send_engine_metadata(
                                        &mut r.session,
                                        &decision,
                                        &mut last_sent_track,
                                    )
                                    .await;
                                    if let Ok(mut g) = shared.lock() {
                                        g.track_title = if decision.is_placeholder
                                            || decision.track.title.is_empty()
                                        {
                                            None
                                        } else {
                                            Some(decision.track.title.clone())
                                        };
                                    }
                                    now_playing_rx = Some(rx);
                                    r._now_playing_watcher = Some(watcher);
                                    notifier.wake();
                                }
                            } else {
                                now_playing_rx = None;
                                r._now_playing_watcher = None;
                                let decision = nowplaying::decide_metadata_send(
                                    last_sent_track.as_ref(),
                                    None,
                                    false,
                                );
                                send_engine_metadata(
                                    &mut r.session,
                                    &decision,
                                    &mut last_sent_track,
                                )
                                .await;
                                if let Ok(mut g) = shared.lock() {
                                    g.track_title = None;
                                }
                                notifier.wake();
                            }
                        }
                    }
                    Cmd::SetRemoteControl(enabled) => {
                        if let Some(r) = running.as_mut() {
                            r.remote_control = enabled;
                        }
                    }
                    Cmd::SetStreamOutput(id) => {
                        if let Some(r) = running.as_mut() {
                            r.params.stream_output = id.clone();
                            let missed =
                                set_stream_output(&mut output_switch, id.as_deref(), &settings_ref);
                            set_output_missed(&shared, &*notifier, missed);
                        } else if id.is_none() {
                            set_stream_output(&mut output_switch, None, &settings_ref);
                            output_switch.handed_off = None;
                        }
                    }
                    Cmd::SetMuteLocal(enabled) => {
                        if let Some(r) = running.as_mut() {
                            r.params.mute_local = enabled;
                            set_local_mute(&mut local_mute, enabled && r.local_mute_ok, &settings_ref);
                        } else if !enabled {
                            set_local_mute(&mut local_mute, false, &settings_ref);
                        }
                    }
                    Cmd::SetVolume(pct) => {
                        if let Some(r) = running.as_mut() {
                            let result = r.session.set_volume(pct_to_db(pct)).await;
                            if let Err(e) = result {
                                tracing_like_warn(&format!("set volume failed: {e}"));
                            }
                            #[cfg(target_os = "linux")]
                            if let Some(vc) = &r.capture.vol_ctrl {
                                vc.set(pct, pct <= 0.0);
                            }
                        }
                    }
                    Cmd::CheckFirewall | Cmd::FixFirewall => {
                        let fix = matches!(cmd, Cmd::FixFirewall);
                        if let Ok(mut g) = shared.lock() {
                            g.firewall = if fix { Firewall::Fixing } else { Firewall::Checking };
                        }
                        notifier.wake();
                        let tx = fw_tx.clone();
                        tokio::task::spawn_blocking(move || {
                            let _ = tx.send(firewall_task(fix));
                        });
                    }
                    Cmd::Discover => {
                        if let Ok(mut g) = shared.lock() {
                            g.discovering = true;
                        }
                        notifier.wake();
                        let tx = disc_tx.clone();
                        tokio::spawn(async move {
                            let opts = discovery::browser::DiscoveryOptions::default();
                            let found = discovery::browser::discover_devices(&opts).await.unwrap_or_default();
                            let mut list: Vec<DeviceEntry> = found
                                .into_iter()
                                .map(|d| {
                                    let features = d
                                        .txt_records
                                        .get("features")
                                        .or_else(|| d.txt_records.get("ft"))
                                        .cloned();
                                    DeviceEntry {
                                        name: d.name,
                                        addr: SocketAddr::new(d.ip.into(), d.port),
                                        features,
                                    }
                                })
                                .collect();
                            list.sort_by(|a, b| a.name.cmp(&b.name));
                            list.dedup_by(|a, b| a.name == b.name && a.addr == b.addr);
                            let _ = tx.send(list);
                        });
                    }
                }
            }
            _ = resume_tick.tick(), if resume.is_some() && running.is_none() => {
                let now = Instant::now();
                if let Some(r) = resume.as_mut() {
                    let elapsed = now.duration_since(r.since);
                    if elapsed >= r.window {
                        let e = r.last_error.take().unwrap_or_else(|| {
                            EngineError::Connect("saved device not found on the network".into())
                        });
                        resume = None;
                        kept = None;
                        set_local_mute(&mut local_mute, false, &settings_ref);
                        set_stream_output(&mut output_switch, None, &settings_ref);
                        set_state(&shared, &*notifier, State::Error(e));
                    } else if now >= r.next_attempt {
                        let settings = settings_ref
                            .as_ref()
                            .and_then(|s| s.lock().ok().map(|s| s.clone()));
                        let (devices, discovering) = shared
                            .lock()
                            .map(|g| (g.devices.clone(), g.discovering))
                            .unwrap_or_default();
                        let params = match &r.retry {
                            // Reconnect to the same receiver, with the current settings.
                            Some(p) => Some(StartParams {
                                volume_pct: settings.as_ref().map_or(p.volume_pct, |s| s.volume_pct),
                                mute_local: settings.as_ref().map_or(p.mute_local, |s| s.mute_local),
                                stream_output: settings
                                    .as_ref()
                                    .map_or(p.stream_output.clone(), |s| s.stream_output.clone()),
                                ..p.clone()
                            }),
                            None => settings.and_then(|s| {
                                resume_params(&s, &devices, elapsed >= RESUME_ADDR_GRACE)
                            }),
                        };
                        match params {
                            Some(p) => {
                                r.next_attempt = now + r.backoff;
                                r.backoff = (r.backoff * 2).min(RESUME_MAX_BACKOFF);
                                let _ = internal_tx.send(Cmd::Start(p));
                            }
                            None if !discovering => {
                                let _ = internal_tx.send(Cmd::Discover);
                            }
                            None => {}
                        }
                    }
                }
            }
            Some(fw) = fw_rx.recv() => {
                if let Ok(mut g) = shared.lock() {
                    g.firewall = fw;
                }
                notifier.wake();
            }
            Some(list) = disc_rx.recv() => {
                if let Ok(mut g) = shared.lock() {
                    g.devices = list;
                    g.discovering = false;
                }
                notifier.wake();
            }
            _v = async {
                #[cfg(target_os = "linux")]
                {
                    match running.as_mut().map(|r| &mut r.capture.vol_rx) {
                        Some(rx) => {
                            if rx.changed().await.is_ok() {
                                *rx.borrow_and_update()
                            } else {
                                std::future::pending::<Option<SinkVol>>().await
                            }
                        }
                        None => std::future::pending::<Option<SinkVol>>().await,
                    }
                }
                #[cfg(not(target_os = "linux"))]
                std::future::pending::<Option<SinkVol>>().await
            } => {
                #[cfg(target_os = "linux")]
                if let Some(vol) = _v
                    && let Some(r) = running.as_mut()
                {
                    let is_echo = last_receiver_vol
                        .map(|last| (vol.pct - last).abs() < 1.0)
                        .unwrap_or(false);
                    last_receiver_vol = None;
                    if !is_echo {
                        let db = if vol.mute { -144.0 } else { pct_to_db(vol.pct) };
                        if let Err(e) = r.session.set_volume(db).await {
                            tracing_like_warn(&format!("set volume failed: {e}"));
                        }
                        if let Some(s) = &settings_ref
                            && let Ok(mut s) = s.lock()
                        {
                            s.volume_pct = vol.pct;
                            s.save();
                        }
                        notifier.wake();
                    }
                }
            }
            command = async {
                match remote_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                match (command, running.as_ref()) {
                    (Some(raop::ap2::remote::Command::Volume(vol)), Some(r)) => {
                        if r.session.is_quiet() {
                            // Quiet mode: ignore receiver volume change
                        } else {
                            let pct = (vol * 100.0).clamp(0.0, 100.0);
                            if let Some(s) = &settings_ref
                                && let Ok(mut s) = s.lock()
                            {
                                s.volume_pct = pct;
                                s.save();
                            }
                            #[cfg(target_os = "linux")]
                            if let Some(vc) = &r.capture.vol_ctrl {
                                last_receiver_vol = Some(pct);
                                vc.set(pct, pct <= 0.0);
                            }
                            notifier.wake();
                        }
                    }
                    (Some(command), Some(r)) => {
                        if r.remote_control
                            && let Some(watcher) = &r._now_playing_watcher
                            && let Some(cmd) = nowplaying_command(command)
                        {
                            watcher.control(cmd);
                        }
                    }
                    (None, _) => remote_rx = None,
                    _ => {}
                }
            }
            _np = async {
                match now_playing_rx.as_mut() {
                    Some(rx) => {
                        if rx.changed().await.is_ok() {
                            Some(rx.borrow_and_update().clone())
                        } else {
                            std::future::pending::<Option<nowplaying::NowPlaying>>().await
                        }
                    }
                    None => std::future::pending::<Option<nowplaying::NowPlaying>>().await,
                }
            } => {
                if let Some(np) = _np
                    && let Some(r) = running.as_mut()
                {
                    let decision = nowplaying::decide_metadata_send(
                        last_sent_track.as_ref(),
                        Some(&np),
                        r.send_now_playing,
                    );
                    send_engine_metadata(
                        &mut r.session,
                        &decision,
                        &mut last_sent_track,
                    )
                    .await;
                    if let Ok(mut g) = shared.lock() {
                        g.track_title = if decision.is_placeholder || decision.track.title.is_empty() {
                            None
                        } else {
                            Some(decision.track.title.clone())
                        };
                    }
                    notifier.wake();
                }
            }
            _ = hand_back_tick.tick(), if running.is_none()
                && resume.is_none()
                && output_switch.handed_off.is_some() =>
            {
                hand_back_output(&mut output_switch);
            }
            _ = feedback.tick(), if running.is_some() => {
                if output_switch_lost(&mut output_switch, &settings_ref) {
                    set_output_missed(&shared, &*notifier, true);
                }
                let failed = match running.as_mut() {
                    Some(r) => r.session.feedback().await.err(),
                    None => None,
                };
                if let Some(e) = failed {
                    now_playing_rx = None;
                    remote_rx = None;
                    last_sent_track = None;
                    if let Ok(mut g) = shared.lock() {
                        g.track_title = None;
                    }
                    let err = EngineError::Interrupted(e.to_string());
                    if let Some(r) = running.take() {
                        let params = r.params.clone();
                        kept = r.stop().await;
                        tracing_like_warn(&format!("session interrupted ({e}); reconnecting"));
                        resume = Some(Resume::reconnect(Instant::now(), params, err));
                        set_state(&shared, &*notifier, State::Connecting);
                    } else {
                        set_state(&shared, &*notifier, State::Error(err));
                    }
                }
            }
            _ = refresh.tick(), if running.is_some() => {
                if let Some(r) = running.as_ref() {
                    let m = r.metrics.snapshot();
                    let st = r.session.stats();
                    if let Ok(mut g) = shared.lock() {
                        g.stats.packets_sent = st.packets_sent.load(std::sync::atomic::Ordering::Relaxed);
                        g.stats.retransmits = st.retransmit_requests.load(std::sync::atomic::Ordering::Relaxed);
                        g.stats.buffer_fill = m.buffer_fill_packets;
                        g.stats.drift_ppm = m.estimated_drift_ppm;
                        g.stats.dropped = m.packets_dropped;
                        g.stats.discontinuities = m.capture_discontinuities;
                    }
                    notifier.wake();
                }
            }
        }
    }
    set_local_mute(&mut local_mute, false, &settings_ref);
    if let Some(r) = running.take() {
        r.stop().await;
    }
}

async fn send_engine_metadata(
    session: &mut Ap2Session,
    decision: &nowplaying::MetadataDecision,
    last_sent: &mut Option<nowplaying::NowPlaying>,
) {
    if !decision.has_action() {
        return;
    }

    // Artwork before text (see nyxr's send_cli_metadata: artwork sent right after a text
    // change is not picked up by some AirPlay 2 receivers). No progress is sent.
    if decision.send_artwork
        && let Some(art) = &decision.track.artwork
    {
        if decision.placeholder_artwork {
            let _ = session
                .send_artwork(&nowplaying::fresh_placeholder_artwork())
                .await;
        } else {
            let _ = session.send_artwork(&art.bytes).await;
        }
    }

    if decision.send_track_info {
        let info = raop::ap2::metadata::TrackInfo::new(
            &decision.track.title,
            &decision.track.artist,
            &decision.track.album,
        );
        let _ = session.send_track_info(&info).await;
    }

    *last_sent = Some(decision.track.clone());
}

async fn start(
    p: &StartParams,
    kept: &mut Option<Capture>,
) -> Result<
    (
        Running,
        Option<tokio::sync::watch::Receiver<nowplaying::NowPlaying>>,
        Option<mpsc::Receiver<raop::ap2::remote::Command>>,
    ),
    EngineError,
> {
    let latency = p.sync_latency_ms.max(MIN_SYNC_LATENCY_MS);
    let cfg = Ap2Config {
        target: p.device.addr,
        latency_frames: latency * 441 / 10,
        volume_db: Some(pct_to_db(p.volume_pct)),
        quiet_mode: false,
        ..Default::default()
    };
    #[cfg(target_os = "linux")]
    let capture = match kept.take() {
        Some(c) => c,
        None => new_capture(p)?,
    };
    #[cfg(target_os = "linux")]
    let source: Box<dyn capture::AudioSource + Send> = Box::new(capture.source.clone());
    #[cfg(not(target_os = "linux"))]
    let (source, local_mute_ok) = {
        let _ = kept;
        make_source(p.volume_pct, p.capture_mode)
            .map_err(|e| EngineError::Capture(e.to_string()))?
    };
    // The virtual sink is the default output already, so the speakers play nothing.
    #[cfg(target_os = "linux")]
    let local_mute_ok = false;
    let ring = pipeline::DEFAULT_RING_BUFFER_PACKETS;
    let metrics: pipeline::SharedPipelineMetrics =
        Arc::new(pipeline::PipelineMetricsTracker::new(ring));
    match Ap2Session::start_with_source(cfg, source, metrics.clone(), ring).await {
        Ok(mut session) => {
            let (watcher, rx) = if p.send_now_playing {
                let features = p
                    .device
                    .features
                    .as_deref()
                    .and_then(raop::ap2::metadata::Ap2Features::parse);
                session.apply_features(features);
                let w = nowplaying::NowPlayingWatcher::start();
                let rx = w.subscribe();
                (Some(w), Some(rx))
            } else {
                (None, None)
            };
            let mut running = Running {
                session,
                metrics,
                params: p.clone(),
                send_now_playing: p.send_now_playing,
                _now_playing_watcher: watcher,
                remote_control: p.remote_control,
                local_mute_ok,
                #[cfg(target_os = "linux")]
                capture,
            };
            let remote_rx = running.session.take_remote_commands();
            Ok((running, rx, remote_rx))
        }
        Err(e) => {
            #[cfg(target_os = "linux")]
            {
                *kept = Some(capture);
            }
            Err(match e {
                Ap2Error::NotSupported(m) => EngineError::NotSupported(m),
                e => EngineError::Connect(e.to_string()),
            })
        }
    }
}

/// Checks (and with `fix`, repairs via UAC) the firewall for this program. Blocking.
#[cfg(windows)]
fn firewall_task(fix: bool) -> Firewall {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => return Firewall::Failed(FirewallError::Other(e.to_string())),
    };
    if fix {
        match netutil::firewall::install_elevated(&netutil::firewall::sibling_programs()) {
            Ok(true) => {}
            Ok(false) => return Firewall::Failed(FirewallError::Cancelled),
            Err(e) => return Firewall::Failed(FirewallError::InstallFailed(e.to_string())),
        }
    }
    match netutil::firewall::check(&exe) {
        Ok(st) if st.needs_fix() => Firewall::NeedsFix {
            blocked: st.blocked,
        },
        Ok(_) => Firewall::Ok,
        Err(e) => Firewall::Failed(FirewallError::CheckFailed(e.to_string())),
    }
}

#[cfg(not(windows))]
fn firewall_task(_fix: bool) -> Firewall {
    Firewall::NotApplicable
}

/// A SETUP that fails with 500 after a long wait is the classic symptom of Windows Firewall
/// dropping the receiver's timing requests.
#[allow(dead_code)]
pub fn looks_like_firewall_error(err: &EngineError) -> bool {
    match err {
        EngineError::Connect(msg) | EngineError::Interrupted(msg) => {
            msg.contains("SETUP") && msg.contains("500")
        }
        _ => false,
    }
}

fn nowplaying_command(command: raop::ap2::remote::Command) -> Option<nowplaying::MediaCommand> {
    use nowplaying::MediaCommand;
    use raop::ap2::remote::Command;
    Some(match command {
        Command::Play => MediaCommand::Play,
        // The HomePod never learns that the player paused (SETRATEANCHORTIME is rejected
        // for realtime streams), so Home Assistant keeps showing "pause" and sends `paus`
        // again to resume: treat it as a toggle on the player's actual state.
        Command::Pause => MediaCommand::PlayPause,
        Command::PlayPause => MediaCommand::PlayPause,
        Command::Next => MediaCommand::Next,
        Command::Previous => MediaCommand::Previous,
        Command::Volume(_) => return None,
    })
}

fn tracing_like_warn(msg: &str) {
    eprintln!("nyx-refrain: {msg}");
}

#[cfg(test)]
mod tests {
    use super::{EngineError, explain_not_local, pct_to_db};

    #[test]
    fn connect_errors_off_the_lan_get_the_vpn_hint() {
        // TEST-NET-1 is on no real interface; loopback always counts as local.
        let off_lan = "192.0.2.1:7000".parse().unwrap();
        let local = "127.0.0.1:7000".parse().unwrap();
        let err = || EngineError::Connect("timed out".into());
        assert_eq!(
            explain_not_local(off_lan, err()),
            EngineError::NotLocal("timed out".into())
        );
        assert_eq!(explain_not_local(local, err()), err());
        // Other errors are left alone.
        let capture = EngineError::Capture("x".into());
        assert_eq!(explain_not_local(off_lan, capture.clone()), capture);
    }

    #[test]
    fn volume_mapping() {
        assert_eq!(pct_to_db(0.0), -144.0);
        assert_eq!(pct_to_db(100.0), 0.0);
        assert_eq!(pct_to_db(150.0), 0.0);
        assert!((pct_to_db(50.0) + 15.0).abs() < 1e-6);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn display_wake_and_suspend_preserve_launch_choice() {
        use super::{Cmd, Shared, State, run};
        use std::sync::{Arc, Mutex};

        for was_streaming in [true, false] {
            let settings = Arc::new(Mutex::new(crate::settings::Settings {
                device_name: Some("Bedroom".into()),
                resume_on_launch: false,
                was_streaming,
                ..Default::default()
            }));
            // Keep the immediate resume tick from starting network discovery.
            let shared = Arc::new(Mutex::new(Shared {
                discovering: true,
                ..Default::default()
            }));
            let states = Arc::new(Mutex::new(Vec::new()));
            let record = {
                let shared = shared.clone();
                let states = states.clone();
                move || {
                    states
                        .lock()
                        .unwrap()
                        .push(shared.lock().unwrap().state.clone())
                }
            };
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            tx.send(Cmd::AttachSettings(settings.clone())).unwrap();
            tx.send(Cmd::DisplayWake).unwrap();
            tx.send(Cmd::DisplayWake).unwrap();
            tx.send(Cmd::Suspend).unwrap();
            drop(tx);
            run(rx, shared, Arc::new(record)).await;
            assert_eq!(*states.lock().unwrap(), [State::Connecting, State::Idle]);
            assert_eq!(settings.lock().unwrap().was_streaming, was_streaming);
        }
    }

    #[test]
    fn resume_prefers_discovered_device_then_saved_address() {
        use super::{DeviceEntry, resume_params};
        let settings = crate::settings::Settings {
            device_name: Some("Living Room".into()),
            device_addr: Some("192.0.2.106:7000".into()),
            volume_pct: 36.0,
            ..Default::default()
        };
        let discovered = DeviceEntry {
            name: "Living Room".into(),
            addr: "192.0.2.107:7000".parse().unwrap(),
            features: Some("0x4A7FCA00,0x3C354BD0".into()),
        };

        // Found by name: use discovery's address and features, even before the grace period.
        let p = resume_params(&settings, std::slice::from_ref(&discovered), false).unwrap();
        assert_eq!(p.device, discovered);
        assert_eq!(p.volume_pct, 36.0);

        // Not discovered: wait, then fall back to the saved address.
        assert!(resume_params(&settings, &[], false).is_none());
        let p = resume_params(&settings, &[], true).unwrap();
        assert_eq!(p.device.name, "Living Room");
        assert_eq!(p.device.addr, "192.0.2.106:7000".parse().unwrap());
        assert_eq!(p.device.features, None);

        let manual = crate::settings::Settings {
            device_addr: Some("192.0.2.106".into()),
            ..Default::default()
        };
        assert_eq!(
            resume_params(&manual, &[], true).unwrap().device.addr,
            p.device.addr
        );

        // Nothing saved: nothing to resume.
        let empty = crate::settings::Settings::default();
        assert!(resume_params(&empty, &[], true).is_none());
    }
}
