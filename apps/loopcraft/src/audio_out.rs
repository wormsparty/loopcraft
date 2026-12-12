//! Audio output through cpal: the device, buffer size and sample rate chosen in the settings
//! window, reopened whenever they change.
//!
//! cpal streams are not `Send` on every platform, so the open stream lives on a small thread that
//! owns it until the host lets go (the same arrangement as `audio_in`). Opening falls back rather
//! than failing: the requested settings, then the device's own, then the system default device.
//! When nothing opens the app runs silent and says why. The renderer follows the rate that was
//! actually opened, never the one that was asked for.
//!
//! Latency (what `latency` reports, for recording): how long after the callback the first frame
//! it writes is played, from cpal's timestamps where the backend fills them (ALSA asks the
//! driver; WASAPI and CoreAudio count the buffer), else one buffer; and half a buffer more, as
//! the playhead a take starts from is read on average half a buffer after the block it ends.
//! Converters and USB transfer are in it only where the driver counts them.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SizedSample};
use loopcraft_audio::{Callback, Renderer};
use loopcraft_engine::prefs::Prefs;
use loopcraft_ui_egui::{AudioSettingsHost, Latency};

type Waker = Arc<dyn Fn() + Send + Sync>;

/// What to open: the device by name (empty: the system default), and the buffer in frames and
/// rate in Hz (0: the device's own).
#[derive(Clone, Default, PartialEq, Eq)]
struct Request {
    device: String,
    buffer: u32,
    rate: u32,
}

/// What the stream's callbacks tell the rest of the app. Atomics: the callback never waits.
#[derive(Default)]
struct Signals {
    /// Frames the device asked for in its latest callback, and how many frames after it the
    /// first of them is played (0: not said).
    block: AtomicU32,
    delay: AtomicU32,
    /// The device reported an error (unplugged, taken over): the stream is as good as closed.
    failed: AtomicBool,
}

/// The device called `name` among `devices`, if it is connected. Shared with `audio_in`.
pub fn named(mut devices: impl Iterator<Item = cpal::Device>, name: &str) -> Option<cpal::Device> {
    if name.is_empty() {
        return None;
    }
    devices.find(|d| d.description().map(|desc| desc.name().to_owned()).is_ok_and(|n| n == name))
}

fn names(devices: Option<impl Iterator<Item = cpal::Device>>) -> Vec<String> {
    devices.into_iter().flatten().filter_map(|d| d.description().map(|desc| desc.name().to_owned()).ok()).collect()
}

fn stream<T: SizedSample + FromSample<f32>>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    renderer: Arc<Mutex<Renderer>>,
    signals: Arc<Signals>,
) -> Result<cpal::Stream, String> {
    let (channels, rate) = (usize::from(config.channels).max(1), f64::from(config.sample_rate));
    // Room for any usual buffer, so the callback does not have to make it.
    let mut stereo: Vec<f32> = Vec::with_capacity(2 * 8192);
    let mut callback = Callback::default();
    let failed = signals.clone();
    device
        .build_output_stream(
            *config,
            move |out: &mut [T], info: &cpal::OutputCallbackInfo| {
                signals.block.store(u32::try_from(out.len() / channels).unwrap_or(u32::MAX), Ordering::Relaxed);
                let stamp = info.timestamp();
                if let Some(late) = stamp.playback.checked_duration_since(stamp.callback) {
                    signals.delay.store((late.as_secs_f64() * rate) as u32, Ordering::Relaxed);
                }
                stereo.resize(out.len() / channels * 2, 0.0);
                // Never waits: while the interface holds the renderer, the block is a fade to silence.
                let started = std::time::Instant::now();
                callback.fill(&renderer, &mut stereo, || started.elapsed().as_secs_f64());
                for (frame, s) in out.chunks_mut(channels).zip(stereo.as_chunks::<2>().0) {
                    for (c, o) in frame.iter_mut().enumerate() {
                        let v = match (channels, c) {
                            (1, _) => (s[0] + s[1]) * 0.5,
                            (_, 0) => s[0],
                            (_, 1) => s[1],
                            _ => 0.0,
                        };
                        *o = T::from_sample(v);
                    }
                }
            },
            move |e| {
                log::error!("audio output: {e}");
                failed.failed.store(true, Ordering::Relaxed);
            },
            None,
        )
        .map_err(|e| e.to_string())
}

/// The device's own format and channel count, at `rate` when it is asked for and offered.
fn config_for(device: &cpal::Device, rate: u32) -> Result<cpal::SupportedStreamConfig, String> {
    let default = device.default_output_config().map_err(|e| e.to_string())?;
    if rate == 0 || rate == default.sample_rate() {
        return Ok(default);
    }
    device
        .supported_output_configs()
        .ok()
        .into_iter()
        .flatten()
        .filter(|c| c.channels() == default.channels())
        .filter_map(|c| c.try_with_sample_rate(rate))
        .max_by_key(|c| c.sample_format() == default.sample_format())
        .ok_or_else(|| format!("{rate} Hz is not offered"))
}

/// Builds and starts a stream; the renderer is told its rate before the first callback. What the
/// rate takes (effect chains, impulse responses) is made while the renderer is not held, and what
/// that replaces is freed likewise: the interface never waits for it.
fn start(
    device: &cpal::Device,
    supported: &cpal::SupportedStreamConfig,
    buffer: u32,
    renderer: &Arc<Mutex<Renderer>>,
    signals: &Arc<Signals>,
    cancelled: &AtomicBool,
) -> Result<(cpal::Stream, cpal::StreamConfig), String> {
    if cancelled.load(Ordering::Relaxed) {
        return Err("audio output request superseded".into());
    }
    let mut config = supported.config();
    if buffer != 0 {
        config.buffer_size = cpal::BufferSize::Fixed(match supported.buffer_size() {
            // Not `clamp`: a driver reporting min above max must not be able to panic us.
            cpal::SupportedBufferSize::Range { min, max } => buffer.max(*min).min(*max),
            cpal::SupportedBufferSize::Unknown => buffer,
        });
    }
    let (r, s) = (renderer.clone(), signals.clone());
    let stream = match supported.sample_format() {
        cpal::SampleFormat::F32 => stream::<f32>(device, &config, r, s),
        cpal::SampleFormat::I16 => stream::<i16>(device, &config, r, s),
        cpal::SampleFormat::U16 => stream::<u16>(device, &config, r, s),
        cpal::SampleFormat::I32 => stream::<i32>(device, &config, r, s),
        cpal::SampleFormat::I24 => stream::<cpal::I24>(device, &config, r, s),
        cpal::SampleFormat::F64 => stream::<f64>(device, &config, r, s),
        other => Err(format!("unsupported sample format {other:?}")),
    }?;
    if cancelled.load(Ordering::Relaxed) {
        return Err("audio output request superseded".into());
    }
    let held = || renderer.lock().unwrap_or_else(PoisonError::into_inner);
    let basis = held().basis();
    let staged = basis.retune(config.sample_rate as f32);
    let replaced = held().install(staged);
    drop(replaced);
    stream.play().map_err(|e| e.to_string())?;
    Ok((stream, config))
}

/// Opens the output: as asked, then with the device's own settings, then the system default
/// device. Returns the stream, the device's name, its configuration and what had to give.
fn open(
    req: &Request,
    renderer: &Arc<Mutex<Renderer>>,
    signals: &Arc<Signals>,
    cancelled: &AtomicBool,
) -> Result<(cpal::Stream, String, cpal::StreamConfig, Vec<String>), String> {
    if cancelled.load(Ordering::Relaxed) {
        return Err("audio output request superseded".into());
    }
    let host = cpal::default_host();
    let chosen = named(host.output_devices().ok().into_iter().flatten(), &req.device);
    let mut notes = Vec::new();
    if chosen.is_none() && !req.device.is_empty() {
        notes.push(format!("'{}' is not connected", req.device));
    }
    let asked = (req.rate, req.buffer);
    for device in chosen.into_iter().chain(host.default_output_device()) {
        for (rate, buffer) in std::iter::once(asked).chain((asked != (0, 0)).then_some((0, 0))) {
            if cancelled.load(Ordering::Relaxed) {
                return Err("audio output request superseded".into());
            }
            match config_for(&device, rate).and_then(|supported| start(&device, &supported, buffer, renderer, signals, cancelled)) {
                Ok((stream, config)) => {
                    return Ok((stream, device.description().map(|desc| desc.name().to_owned()).unwrap_or_else(|_| "Unnamed device".into()), config, notes));
                }
                Err(e) => notes.push(e),
            }
        }
    }
    Err(if notes.is_empty() { "no audio output device".into() } else { notes.join("; ") })
}

/// What was opened, for the settings window: the device, then its configuration and the latency
/// of one buffer, then anything that was asked for and not honoured.
fn describe(name: &str, config: &cpal::StreamConfig, block: u32, notes: &[String]) -> String {
    let rate = config.sample_rate;
    let mut text = format!("{name}\n{rate} Hz, {} ch", config.channels);
    if block != 0 {
        text += &format!(", {block} frames = {:.1} ms latency", f64::from(block) * 1000.0 / f64::from(rate.max(1)));
    }
    if !notes.is_empty() {
        text += &format!("\nInstead of what was asked: {}", notes.join("; "));
    }
    text
}

/// The output thread: owns the stream from opening until the host drops `stop`'s sender.
fn run(
    req: &Request,
    renderer: &Arc<Mutex<Renderer>>,
    signals: &Arc<Signals>,
    cancelled: &AtomicBool,
    ready: &Sender<Result<(String, u32), String>>,
    stop: &Receiver<()>,
    waker: Option<&Waker>,
) {
    let (stream, name, config, notes) = match open(req, renderer, signals, cancelled) {
        Ok(opened) => opened,
        Err(e) => {
            if !cancelled.load(Ordering::Relaxed) {
                let _ = ready.send(Err(e));
                if let Some(wake) = waker {
                    wake();
                }
            }
            return;
        }
    };
    // A device says how many frames it wants per callback only by calling: wait briefly for the first.
    for _ in 0..25 {
        if cancelled.load(Ordering::Relaxed) || signals.block.load(Ordering::Relaxed) != 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    if cancelled.load(Ordering::Relaxed) {
        drop(stream);
        return;
    }
    let delivered = ready.send(Ok((describe(&name, &config, signals.block.load(Ordering::Relaxed), &notes), config.sample_rate))).is_ok();
    if let Some(wake) = waker {
        wake();
    }
    if delivered {
        let _ = stop.recv();
    }
    drop(stream);
}

/// An output currently opening on a background thread.
struct Pending {
    request: Request,
    signals: Arc<Signals>,
    cancelled: Arc<AtomicBool>,
    stop: Sender<()>,
    ready: Receiver<Result<(String, u32), String>>,
    thread: JoinHandle<()>,
}

/// The open output: what was asked for, what it reported and its rate, and its thread.
struct Open {
    request: Request,
    opened: String,
    rate: u32,
    signals: Arc<Signals>,
    stop: Sender<()>,
    thread: JoinHandle<()>,
}

pub struct AudioHost {
    renderer: Arc<Mutex<Renderer>>,
    /// The chosen input device's name, read by `audio_in` when a take starts.
    input: Arc<Mutex<String>>,
    waker: Option<Waker>,
    open: Option<Open>,
    pending: Option<Pending>,
}

impl AudioHost {
    pub fn new(renderer: Arc<Mutex<Renderer>>, input: Arc<Mutex<String>>) -> Self {
        AudioHost { renderer, input, waker: None, open: None, pending: None }
    }

    /// Wakes the UI thread when a background open completes so Settings and status update.
    pub fn with_waker(mut self, wake: impl Fn() + Send + Sync + 'static) -> Self {
        self.waker = Some(Arc::new(wake));
        self
    }

    fn cancel_pending(&mut self) {
        if let Some(pending) = self.pending.take() {
            // Do not join: a backend blocked in `snd_pcm_open` / PulseAudio connection must not
            // freeze a settings change or app exit. The thread checks `cancelled` if it unblocks.
            pending.cancelled.store(true, Ordering::Relaxed);
            drop(pending.stop);
            drop(pending.ready);
            drop(pending.thread);
        }
    }

    fn close(&mut self) {
        self.cancel_pending();
        if let Some(open) = self.open.take() {
            drop(open.stop);
            let _ = open.thread.join();
        }
    }

    fn finish_pending(&mut self, pending: Pending, outcome: Result<(String, u32), String>) -> Result<String, String> {
        match outcome {
            Ok((opened, rate)) => {
                self.open =
                    Some(Open { request: pending.request, opened: opened.clone(), rate, signals: pending.signals, stop: pending.stop, thread: pending.thread });
                Ok(opened)
            }
            Err(e) => {
                drop(pending.stop);
                let _ = pending.thread.join();
                Err(e)
            }
        }
    }
}

impl AudioSettingsHost for AudioHost {
    fn outputs(&self) -> Vec<String> {
        names(cpal::default_host().output_devices().ok())
    }

    fn inputs(&self) -> Vec<String> {
        names(cpal::default_host().input_devices().ok())
    }

    fn start_apply(&mut self, prefs: &Prefs) -> Option<Result<String, String>> {
        *self.input.lock().unwrap_or_else(PoisonError::into_inner) = prefs.input_device.clone();
        let request = Request { device: prefs.output_device.clone(), buffer: prefs.buffer_size, rate: prefs.sample_rate };
        // Only the input changed, and the output is still running: leave it playing.
        if let Some(open) = self.open.as_ref().filter(|o| o.request == request && !o.signals.failed.load(Ordering::Relaxed)) {
            let opened = open.opened.clone();
            self.cancel_pending();
            return Some(Ok(opened));
        }
        if self.pending.as_ref().is_some_and(|p| p.request == request) {
            return self.poll();
        }
        self.close();
        let (stop, stop_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let signals = Arc::new(Signals::default());
        let cancelled = Arc::new(AtomicBool::new(false));
        let (req, renderer, shared, stop_flag, waker) = (request.clone(), self.renderer.clone(), signals.clone(), cancelled.clone(), self.waker.clone());
        let thread = match std::thread::Builder::new()
            .name("lc-audio-out".into())
            .spawn(move || run(&req, &renderer, &shared, &stop_flag, &ready_tx, &stop_rx, waker.as_ref()))
        {
            Ok(thread) => thread,
            Err(e) => return Some(Err(e.to_string())),
        };
        self.pending = Some(Pending { request, signals, cancelled, stop, ready: ready_rx, thread });
        None
    }

    fn poll(&mut self) -> Option<Result<String, String>> {
        let pending = self.pending.take()?;
        match pending.ready.try_recv() {
            Ok(outcome) => Some(self.finish_pending(pending, outcome)),
            Err(TryRecvError::Empty) => {
                self.pending = Some(pending);
                None
            }
            Err(TryRecvError::Disconnected) => {
                let _ = pending.thread.join();
                Some(Err("the audio output could not be opened".into()))
            }
        }
    }

    fn apply(&mut self, prefs: &Prefs) -> Result<String, String> {
        if let Some(result) = self.start_apply(prefs) {
            return result;
        }
        let Some(pending) = self.pending.take() else {
            return Err("the audio output could not be opened".into());
        };
        let outcome = match pending.ready.recv() {
            Ok(outcome) => outcome,
            Err(_) => {
                let _ = pending.thread.join();
                return Err("the audio output could not be opened".into());
            }
        };
        self.finish_pending(pending, outcome)
    }

    fn latency(&self) -> Option<Latency> {
        let open = self.open.as_ref().filter(|open| !open.signals.failed.load(Ordering::Relaxed))?;
        let block = open.signals.block.load(Ordering::Relaxed);
        let delay = Some(open.signals.delay.load(Ordering::Relaxed)).filter(|d| *d != 0).unwrap_or(block);
        Some(Latency { frames: delay.saturating_add(block / 2), rate: open.rate })
    }
}

impl Drop for AudioHost {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_opened_configuration_reads_as_device_rate_and_latency() {
        let config = cpal::StreamConfig { channels: 2, sample_rate: 48000, buffer_size: cpal::BufferSize::Default };
        assert_eq!(describe("Speakers", &config, 480, &[]), "Speakers\n48000 Hz, 2 ch, 480 frames = 10.0 ms latency");
        // No callback yet: no latency is claimed. A fallback is said.
        assert_eq!(
            describe("Speakers", &config, 0, &["'DAC' is not connected".into()]),
            "Speakers\n48000 Hz, 2 ch\nInstead of what was asked: 'DAC' is not connected"
        );
        assert!(named(std::iter::empty(), "").is_none() && named(std::iter::empty(), "DAC").is_none());
    }

    #[test]
    fn dropping_a_blocked_pending_open_does_not_block() {
        let (stop_tx, _stop_rx) = mpsc::channel();
        let (_ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let cancelled = Arc::new(AtomicBool::new(false));
        let thread = std::thread::spawn(move || {
            let _ = release_rx.recv();
        });
        let renderer =
            Arc::new(Mutex::new(Renderer::new(Arc::new(loopcraft_project::Project::default()), Arc::new(loopcraft_audio::SampleBank::new()), 48000.0)));
        let mut host = AudioHost::new(renderer, Arc::new(Mutex::new(String::new())));
        host.pending = Some(Pending {
            request: Request::default(),
            signals: Arc::new(Signals::default()),
            cancelled: cancelled.clone(),
            stop: stop_tx,
            ready: ready_rx,
            thread,
        });
        let started = std::time::Instant::now();
        drop(host);
        assert!(cancelled.load(Ordering::Relaxed));
        assert!(started.elapsed() < Duration::from_secs(1), "drop waited on a hung audio open");
        let _ = release_tx.send(());
    }

    #[test]
    fn poll_and_start_apply_handle_pending_error_and_disconnected_workers() {
        let renderer =
            Arc::new(Mutex::new(Renderer::new(Arc::new(loopcraft_project::Project::default()), Arc::new(loopcraft_audio::SampleBank::new()), 48000.0)));
        let mut host = AudioHost::new(renderer.clone(), Arc::new(Mutex::new(String::new())));
        let prefs = Prefs { output_device: "DAC".into(), sample_rate: 48000, buffer_size: 256, ..Prefs::default() };
        let req = Request { device: "DAC".into(), buffer: 256, rate: 48000 };

        // While a matching request is pending, start_apply delegates to poll and keeps it pending.
        let (stop_tx, _stop_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        host.pending = Some(Pending {
            request: req.clone(),
            signals: Arc::new(Signals::default()),
            cancelled: Arc::new(AtomicBool::new(false)),
            stop: stop_tx,
            ready: ready_rx,
            thread: std::thread::spawn(|| {}),
        });
        assert!(host.start_apply(&prefs).is_none());
        assert!(host.pending.is_some());

        // When the worker reports an error, poll surfaces it and joins the thread.
        assert!(ready_tx.send(Err("device busy".into())).is_ok());
        assert_eq!(host.poll(), Some(Err("device busy".into())));
        assert!(host.pending.is_none() && host.open.is_none());

        // When the worker disconnects without replying, poll reports failure cleanly.
        let (stop_tx, _stop_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        drop(ready_tx);
        host.pending = Some(Pending {
            request: req,
            signals: Arc::new(Signals::default()),
            cancelled: Arc::new(AtomicBool::new(false)),
            stop: stop_tx,
            ready: ready_rx,
            thread: std::thread::spawn(|| {}),
        });
        assert_eq!(host.poll(), Some(Err("the audio output could not be opened".into())));
        assert!(host.pending.is_none());

        // A pre-cancelled open request exits immediately without opening a stream.
        let cancelled = AtomicBool::new(true);
        let signals = Arc::new(Signals::default());
        let (ready_tx, ready_rx) = mpsc::channel();
        let (_stop_tx, stop_rx) = mpsc::channel();
        run(&Request::default(), &renderer, &signals, &cancelled, &ready_tx, &stop_rx, None);
        assert!(ready_rx.try_recv().is_err());
    }
}

#[cfg(all(test, target_os = "linux"))]
mod virtual_device_tests {
    use super::*;
    use crate::audio_in::CpalIn;
    use loopcraft_audio::{MonitorRing, SampleBank};
    use loopcraft_project::Project;
    use loopcraft_ui_egui::{AudioRecorder, Monitored};

    #[test]
    fn selected_device_plays_and_captures_at_the_negotiated_rate() -> Result<(), Box<dyn std::error::Error>> {
        let config = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/null-asound.conf");
        if std::env::var_os("ALSA_CONFIG_PATH").as_deref() != Some(config.as_os_str()) {
            // ALSA reads its configuration process-wide. Run the same test alone so changing
            // the default cannot affect other tests or record from the developer's microphone.
            let current = std::thread::current();
            let result = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", current.name().ok_or("missing test name")?, "--nocapture"])
                .env("ALSA_CONFIG_PATH", config)
                .output()?;
            let stdout = String::from_utf8_lossy(&result.stdout);
            assert!(result.status.success() && stdout.contains("1 passed"), "{stdout}\n{}", String::from_utf8_lossy(&result.stderr));
            return Ok(());
        }

        let device = "LoopCraft test PCM";
        let chosen = Arc::new(Mutex::new(String::new()));
        let renderer = Arc::new(Mutex::new(Renderer::new(Arc::new(Project::default()), Arc::new(SampleBank::new()), 32000.0)));
        let woke = Arc::new(AtomicBool::new(false));
        let woke_flag = woke.clone();
        let mut output = AudioHost::new(renderer.clone(), chosen.clone()).with_waker(move || woke_flag.store(true, Ordering::Relaxed));
        let in_woke = Arc::new(AtomicBool::new(false));
        let in_woke_flag = in_woke.clone();
        let mut input = CpalIn::new(chosen).with_waker(move || in_woke_flag.store(true, Ordering::Relaxed));
        assert!(output.outputs().iter().any(|name| name == device));
        assert!(output.inputs().iter().any(|name| name == device));
        let prefs = Prefs { output_device: device.into(), input_device: device.into(), sample_rate: 44100, buffer_size: 256, ..Prefs::default() };
        assert!(output.start_apply(&prefs).is_none(), "opening runs on a background thread");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let description = loop {
            if let Some(result) = output.poll() {
                break result?;
            }
            assert!(std::time::Instant::now() < deadline, "background audio open timed out");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert!(woke.load(Ordering::Relaxed), "background open must wake the interface");
        assert!(description.starts_with(device), "unexpected output: {description}");
        assert_eq!(output.start_apply(&prefs), Some(Ok(description.clone())));
        assert_eq!(output.apply(&prefs), Ok(description.clone()));
        let latency = output.latency().ok_or("no output stream")?;
        assert_eq!(latency.rate, prefs.sample_rate);
        assert!(latency.frames > 0);
        assert_eq!(renderer.lock().unwrap_or_else(PoisonError::into_inner).sample_rate(), latency.rate as f32);

        // Synchronous `apply` also reopens when output settings change.
        let resized = Prefs { buffer_size: 512, ..prefs.clone() };
        let resized_desc = output.apply(&resized)?;
        assert!(resized_desc.starts_with(device), "unexpected output after sync apply: {resized_desc}");

        // Background input probing returns asynchronously and wakes the UI thread.
        assert!(input.start_input_probe().is_none(), "input probing runs on a background thread");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let info = loop {
            if let Some(result) = input.poll_input() {
                break result.ok_or("no input configuration")?;
            }
            assert!(std::time::Instant::now() < deadline, "background input probe timed out");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert!(in_woke.load(Ordering::Relaxed), "background input probe must wake the interface");

        let ring = Arc::new(MonitorRing::new(1024));
        input.monitor(Some(Monitored { ring: ring.clone(), channel: 0, stereo: true, rate: info.latency.rate }))?;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while ring.is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(ring.pop().is_some(), "the capture callback never supplied a frame");
        assert_eq!(input.input().ok_or("capture device closed")?.latency.rate, info.latency.rate);
        assert_eq!(input.start_input_probe().flatten().ok_or("open input probe missing")?.latency.rate, info.latency.rate);
        input.monitor(None)?;
        assert_eq!(input.start_input_probe().flatten().ok_or("cached input probe missing")?.latency.rate, info.latency.rate);
        Ok(())
    }
}
