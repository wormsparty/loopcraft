//! The settings window (Options ▸ Audio / MIDI / General / Theme settings and Keyboard shortcuts)
//! and the part of the app that follows the preferences: UI scale, autosave interval and, through
//! the hosts, the audio devices and MIDI input ports.
//!
//! The window owns no settings. Every control sends `options.set`, so a person, an agent and the
//! saved file all go through the same validation; what the engine then holds is applied here once
//! per change (see [`sync`]), whether it came from this window or from a command.

use std::collections::BTreeSet;

use egui::{Align2, Rect, Sense, Ui, pos2, vec2};
use loopcraft_engine::prefs::{self, Tab};
use loopcraft_engine::{COMMANDS, Theme};
use serde_json::{Value, json};

use crate::midi::{MidiEvent, MidiInputHost, MidiOutputHost};
use crate::theme as t;
use crate::widgets::{self, Icon, LINE, list, text_button};
use crate::{AudioSettingsHost, LoopcraftApp, control};

const SIZE: egui::Vec2 = vec2(480.0, 450.0);
const PAD: f32 = 12.0;
const ROW: f32 = 30.0;
const LABEL_W: f32 = 124.0;
/// How long the test tone sounds, in seconds.
const TONE: f64 = 0.4;

pub(crate) struct State {
    host: Option<Box<dyn AudioSettingsHost>>,
    /// The preferences revision that has been applied; `None` applies them on the next frame.
    seen: Option<u64>,
    /// The audio settings last handed to the host, and what it opened (or why it could not).
    applied: Option<Value>,
    opened: Option<Result<String, String>>,
    /// Whether the host is currently opening an audio output in the background.
    opening: bool,
    midi: Option<Box<dyn MidiInputHost>>,
    /// The MIDI input ports last handed to the host to open.
    midi_applied: Option<BTreeSet<String>>,
    midi_out: Option<Box<dyn MidiOutputHost>>,
    /// The MIDI output port last handed to the host to open.
    midi_out_applied: Option<String>,
    /// Audio output, audio input, MIDI input and MIDI output names, listed when a device tab opens and on Rescan.
    devices: Option<[Vec<String>; 4]>,
    /// The command whose shortcut cell is waiting for a key combination.
    capture: Option<&'static str>,
    /// What the Keyboard tab's list is narrowed to.
    search: String,
    /// Seconds between recovery copies.
    pub autosave_secs: f64,
    /// The test tone that is sounding: when to end it, and its channel.
    tone: Option<(f64, usize)>,
    /// The number whose display is being dragged (the default tempo, the recording offset);
    /// written to its setting on release.
    number_drag: Option<f64>,
}

impl State {
    /// Follows the preferences from the next change on; what is saved is not applied (the
    /// snapshot harness and tests look the same on every machine).
    pub fn new() -> Self {
        State {
            host: None,
            seen: Some(prefs::revision()),
            applied: None,
            opened: None,
            opening: false,
            midi: None,
            midi_applied: None,
            midi_out: None,
            midi_out_applied: None,
            devices: None,
            capture: None,
            search: String::new(),
            autosave_secs: f64::from(prefs::Prefs::default().autosave_secs),
            tone: None,
            number_drag: None,
        }
    }

    /// For hosts with a real user: the saved preferences apply from the first frame, audio included.
    pub fn attach(&mut self, host: Box<dyn AudioSettingsHost>) {
        self.host = Some(host);
        self.seen = None;
    }

    /// The MIDI input ports the saved preferences switch on open from the first frame.
    pub fn attach_midi(&mut self, host: Box<dyn MidiInputHost>) {
        self.midi = Some(host);
        self.seen = None;
    }

    /// The MIDI output port the saved preferences name opens from the first frame.
    pub fn attach_midi_output(&mut self, host: Box<dyn MidiOutputHost>) {
        self.midi_out = Some(host);
        self.seen = None;
    }

    pub fn persistent(&self) -> bool {
        self.host.is_some()
    }

    /// How late what is played is heard, as far as the open output says.
    pub fn output_latency(&self) -> Option<crate::Latency> {
        self.host.as_ref().and_then(|host| host.latency())
    }

    /// What arrived on the MIDI inputs since the last frame.
    pub fn midi_events(&mut self) -> Vec<(std::sync::Arc<str>, MidiEvent)> {
        self.midi.as_mut().map(|host| host.poll()).unwrap_or_default()
    }

    /// Sends one message to the MIDI output port, where there is one.
    pub fn midi_send(&mut self, message: &[u8]) {
        if let Some(host) = self.midi_out.as_mut() {
            host.send(message);
        }
    }

    /// Tells the MIDI output where the transport is and what its sync sends.
    pub fn midi_cue(&mut self, cue: loopcraft_midi::sync::Cue) {
        if let Some(host) = self.midi_out.as_mut() {
            host.cue(cue);
        }
    }

    /// Lists the audio and MIDI devices again and reopens them.
    fn rescan(&mut self) {
        (self.devices, self.applied, self.opening, self.midi_applied, self.midi_out_applied, self.seen) = (None, None, false, None, None, None);
    }
}

/// While a shortcut cell waits, the computer keyboard is its alone: the next combination is
/// bound, Esc backs out, Backspace or Delete leaves the command without a shortcut. Returns
/// whether a cell was waiting, so that nothing else acts on what was pressed.
pub fn capture(app: &mut LoopcraftApp, ctx: &egui::Context) -> bool {
    use egui::{Event, Key};
    if app.session.view.settings != Some(Tab::Keyboard) {
        app.settings.capture = None;
    }
    let Some(command) = app.settings.capture else { return false };
    let pressed = ctx.input_mut(|i| {
        let pressed = i.events.iter().find_map(|e| match e {
            // macOS's Control key has no spelling here (Ctrl is its Command key): wait for another.
            Event::Key { key, pressed: true, repeat: false, modifiers, .. } if modifiers.command || !modifiers.ctrl => Some((*key, *modifiers)),
            _ => None,
        });
        i.events.retain(|e| !matches!(e, Event::Key { .. } | Event::Text(_)));
        pressed
    });
    let Some((key, modifiers)) = pressed else { return true };
    app.settings.capture = None;
    let keys = match key {
        Key::Escape if !modifiers.any() => return true,
        Key::Backspace | Key::Delete if !modifiers.any() => String::new(),
        _ => control::format_shortcut(modifiers, key),
    };
    let taken = app.exec("options.shortcut", json!({"command": command, "shortcut": keys})).map(|out| out["unbound"].clone());
    let labels: Vec<&str> =
        taken.iter().filter_map(Value::as_array).flatten().filter_map(|id| COMMANDS.iter().find(|c| Some(c.id) == id.as_str())).map(|c| c.label).collect();
    if !labels.is_empty() {
        app.notice = format!("{keys} was the shortcut of {}: it has none now", labels.join(", "));
    }
    true
}

/// Applies the preferences when they have changed, and ends a test tone that has run its time.
fn sync(app: &mut LoopcraftApp, ctx: &egui::Context) {
    if let Some((_, channel)) = app.settings.tone.filter(|(until, _)| app.now >= *until) {
        app.settings.tone = None;
        app.exec("channel.noteOff", json!({"channel": channel, "key": loopcraft_project::ROOT_KEY}));
    }
    if let Some(opened) = app.settings.host.as_mut().and_then(|host| host.poll()) {
        if let Err(e) = &opened {
            // The app runs on, silent, and says why.
            app.status = format!("No audio: {e}");
        }
        app.settings.opening = false;
        app.settings.opened = Some(opened);
    }
    let revision = prefs::revision();
    if app.settings.seen == Some(revision) {
        return;
    }
    app.settings.seen = Some(revision);
    let prefs = app.session.prefs();
    ctx.set_zoom_factor(prefs.ui_scale as f32);
    if (prefs.high_contrast, prefs.reduce_motion) != (t::high_contrast(), !t::eases()) {
        t::set_sight(prefs.high_contrast, prefs.reduce_motion);
        t::install(ctx);
        ctx.request_repaint();
    }
    app.settings.autosave_secs = f64::from(prefs.autosave_secs);
    if app.settings.midi_applied.as_ref() != Some(&prefs.midi_inputs)
        && let Some(midi) = app.settings.midi.as_mut()
    {
        // A port that is switched on but not connected is no error: it is simply not heard.
        if let Err(e) = midi.open(&prefs.midi_inputs) {
            app.status = format!("MIDI input: {e}");
        }
        app.settings.midi_applied = Some(prefs.midi_inputs.clone());
    }
    if app.settings.midi_out_applied.as_ref() != Some(&prefs.midi_output_port)
        && let Some(midi) = app.settings.midi_out.as_mut()
    {
        if let Err(e) = midi.open(&prefs.midi_output_port) {
            app.status = format!("MIDI output: {e}");
        }
        app.settings.midi_out_applied = Some(prefs.midi_output_port.clone());
    }
    let audio = json!([prefs.output_device, prefs.input_device, prefs.buffer_size, prefs.sample_rate]);
    if app.settings.applied.as_ref() == Some(&audio) {
        return;
    }
    let Some(host) = app.settings.host.as_mut() else { return };
    app.settings.applied = Some(audio);
    match host.start_apply(&prefs) {
        Some(opened) => {
            if let Err(e) = &opened {
                // The app runs on, silent, and says why.
                app.status = format!("No audio: {e}");
            }
            app.settings.opening = false;
            app.settings.opened = Some(opened);
        }
        None => {
            app.settings.opening = true;
            app.settings.opened = None;
        }
    }
}

pub fn show(app: &mut LoopcraftApp, ctx: &egui::Context, workspace: Rect, frame: egui::Frame) {
    sync(app, ctx);
    let Some(tab) = app.session.view.settings else {
        // Listed again the next time the window opens: devices come and go.
        app.settings.devices = None;
        return;
    };
    if !widgets::window(app, ctx, egui::Id::new("settings"), "Settings", workspace.center() - SIZE / 2.0, workspace, frame, |app, ui| body(app, ui, tab)) {
        app.session.view.settings = None;
    }
}

/// The rows of a tab: a caption on the left, the control's rect on the right.
struct Rows {
    left: f32,
    right: f32,
    y: f32,
}

impl Rows {
    fn next(&mut self, ui: &Ui, caption: &str) -> Rect {
        let row = Rect::from_min_max(pos2(self.left, self.y), pos2(self.right, self.y + ROW - 6.0));
        self.y += ROW;
        widgets::label(ui.painter(), row, caption, 12.0, t::TEXT());
        Rect::from_min_max(pos2(row.left() + LABEL_W, row.top()), row.max)
    }
}

/// A drop-down over the setting `key`: shows the choice that matches the current value and sends
/// the picked one. Each entry registers as `<id>.<n>`.
fn choice(app: &mut LoopcraftApp, ui: &Ui, id: &str, rect: Rect, key: &str, current: &Value, options: &[(String, Value)], hint: &str) {
    if let Some(option) = pick(app, ui, id, rect, &current[key], options, hint) {
        app.exec("options.set", json!({key: option}));
    }
}

/// A drop-down that shows which of `options` is `value`; the one picked from it.
fn pick(app: &mut LoopcraftApp, ui: &Ui, id: &str, rect: Rect, value: &Value, options: &[(String, Value)], hint: &str) -> Option<Value> {
    let resp = widgets::hit(app, ui, id, rect, Sense::click(), hint);
    let p = ui.painter();
    widgets::button_face(p, rect, &resp, t::BUTTON(), false);
    // A device that is saved but not plugged in keeps its name on show.
    let shown = options.iter().find(|o| &o.1 == value).map_or_else(|| format!("{} (not connected)", value.as_str().unwrap_or("?")), |o| o.0.clone());
    widgets::label(p, Rect::from_min_max(rect.min + vec2(8.0, 0.0), rect.max - vec2(20.0, 0.0)), &shown, 12.0, t::TEXT());
    let tip = rect.right_center() - vec2(12.0, -2.5);
    p.add(egui::Shape::convex_polygon(vec![tip - vec2(4.0, 5.0), tip + vec2(4.0, -5.0), tip], t::TEXT_DIM(), egui::Stroke::NONE));
    let mut picked = None;
    egui::Popup::menu(&resp).show(|ui| {
        for (n, (name, option)) in options.iter().enumerate() {
            let item = widgets::menu_row(ui, widgets::MenuRow::new(name.as_str()).mark(widgets::Mark::Radio(option == value)), Sense::click());
            app.register(&format!("{id}.{n}"), item.rect);
            app.focus.entry(&item, name, crate::focus::Menu::Item);
            if item.clicked() {
                picked = Some(option.clone());
                ui.close();
            }
        }
    });
    picked
}

/// An on/off light over the boolean setting `key`.
pub(crate) fn toggle(app: &mut LoopcraftApp, ui: &Ui, id: &str, rect: Rect, key: &str, current: &Value, hint: &str) {
    let on = current[key] == true;
    let lamp = Rect::from_min_size(rect.min, vec2(rect.height(), rect.height()));
    if widgets::led(app, ui, id, lamp, on, hint).clicked() {
        app.exec("options.set", json!({key: !on}));
    }
}

fn numbers(values: &[u32], default: &str, unit: &str) -> Vec<(String, Value)> {
    values.iter().map(|v| (if *v == 0 { default.to_string() } else { format!("{v} {unit}") }, json!(v))).collect()
}

/// The choices of a device drop-down: `none` (what an empty name means), then the devices.
fn devices(none: &str, names: &[String]) -> Vec<(String, Value)> {
    std::iter::once((none.to_string(), json!(""))).chain(names.iter().map(|n| (n.clone(), json!(n)))).collect()
}

/// The device names (audio outputs, audio inputs, MIDI inputs, MIDI outputs), asked of the hosts
/// when a device tab opens and on Rescan.
fn listed(state: &mut State) -> &[Vec<String>; 4] {
    state.devices.get_or_insert_with(|| {
        let [outputs, inputs] = state.host.as_ref().map(|h| [h.outputs(), h.inputs()]).unwrap_or_default();
        let midi = [state.midi.as_ref().map(|m| m.ports()), state.midi_out.as_ref().map(|m| m.ports())].map(Option::unwrap_or_default);
        let [midi_inputs, midi_outputs] = midi;
        [outputs, inputs, midi_inputs, midi_outputs]
    })
}

/// The Rescan button of the device tabs.
fn rescan(app: &mut LoopcraftApp, ui: &Ui, id: &str, rect: Rect) {
    if text_button(app, ui, id, rect, "Rescan devices", false, "Lists the audio and MIDI devices again and reopens them") {
        app.settings.rescan();
        app.rec.seen = None;
    }
}

fn audio(app: &mut LoopcraftApp, ui: &Ui, rows: &mut Rows, current: &Value) {
    let listed = listed(&mut app.settings);
    let (outputs, inputs) = (devices("System default", &listed[0]), devices("System default", &listed[1]));
    choice(app, ui, "settings.audio.output", rows.next(ui, "Output device"), "output_device", current, &outputs, "The device LoopCraft plays through");
    choice(app, ui, "settings.audio.input", rows.next(ui, "Input device"), "input_device", current, &inputs, "The device audio is recorded from");
    let sizes = numbers(&[0, 64, 128, 256, 512, 1024, 2048, 4096], "Device default", "frames");
    choice(
        app,
        ui,
        "settings.audio.buffer",
        rows.next(ui, "Buffer size"),
        "buffer_size",
        current,
        &sizes,
        "Smaller is more immediate, larger is safer from crackle",
    );
    let rates = numbers(&[0, 44100, 48000, 88200, 96000], "Device default", "Hz");
    choice(
        app,
        ui,
        "settings.audio.rate",
        rows.next(ui, "Sample rate"),
        "sample_rate",
        current,
        &rates,
        "The rate asked of the device; it may offer only its own",
    );

    // What is actually open, which is not always what was asked for; under it, the input.
    let p = ui.painter().clone();
    let display = Rect::from_min_max(pos2(rows.left, rows.y), pos2(rows.right, rows.y + 69.0));
    rows.y += 77.0;
    widgets::lcd(&p, display, "", 11.0, t::TEXT(), Align2::LEFT_TOP);
    app.register("settings.audio.opened", display);
    let (text, color) = match (&app.settings.host, &app.settings.opened) {
        (None, _) => ("This version of LoopCraft plays through the system's own output.\nAudio devices cannot be chosen here.".to_string(), t::TEXT_DIM()),
        (_, Some(Ok(opened))) => (opened.clone(), t::LED()),
        (_, Some(Err(e))) => (format!("No audio\n{e}"), t::RECORD()),
        (_, None) if app.settings.opening => ("Opening audio output…".to_string(), t::TEXT_DIM()),
        (_, None) => ("The output is not open yet".to_string(), t::TEXT_DIM()),
    };
    let input = match (app.rec.input, app.recorder.is_some()) {
        (Some(input), _) if input.latency.rate == 0 => format!("Input: {} ch", input.channels),
        (Some(input), _) => format!("Input: {} ch, {} Hz, about {:.1} ms latency", input.channels, input.latency.rate, input.latency.secs() * 1000.0),
        (None, true) => "Input: none found".to_string(),
        (None, false) => String::new(),
    };
    for (n, line) in text.lines().take(3).chain([input.as_str()]).enumerate() {
        let at = Rect::from_min_size(display.min + vec2(8.0, 5.0 + 15.0 * n as f32), vec2(display.width() - 16.0, 15.0));
        widgets::label(&p, at, line, 11.0, if n == 0 { color } else { t::TEXT() });
    }
    // A version without an audio input (the web) has nothing to record or monitor.
    if app.recorder.is_some() {
        recording(app, ui, rows, current);
    }

    let (tone, rescan) = Rect::from_min_size(pos2(rows.left, rows.y), vec2(rows.right - rows.left, 24.0)).split_left_right_at_fraction(0.5);
    let sounding = app.settings.tone.is_some();
    if text_button(app, ui, "settings.audio.test", tone.shrink2(vec2(3.0, 0.0)), "Test tone", sounding, "Plays a short note on the selected channel")
        && !sounding
    {
        let channel = app.session.channel;
        if app.exec("channel.noteOn", json!({"channel": channel, "key": loopcraft_project::ROOT_KEY})).is_some() {
            app.settings.tone = Some((app.now + TONE, channel));
            ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(TONE));
        }
    }
    self::rescan(app, ui, "settings.audio.rescan", rescan.shrink2(vec2(3.0, 0.0)));
}

/// A number in a display that is dragged up or down (an arrow key moves it too) and written to
/// the setting `key` once, when the drag ends: in steps of `unit`, between `min` and `max`.
fn number(
    app: &mut LoopcraftApp,
    ui: &Ui,
    id: &str,
    rect: Rect,
    key: &str,
    current: &Value,
    (unit, min, max): (f64, f64, f64),
    show: impl Fn(f64) -> String,
    hint: &str,
) {
    if let Some(value) = dial(app, ui, id, rect, current[key].as_f64().unwrap_or_default(), (unit, min, max), show, hint) {
        app.exec("options.set", json!({key: value}));
    }
}

/// As [`number`], for a number that is `stored`: the value to write, when there is one.
fn dial(
    app: &mut LoopcraftApp,
    ui: &Ui,
    id: &str,
    rect: Rect,
    stored: f64,
    (unit, min, max): (f64, f64, f64),
    show: impl Fn(f64) -> String,
    hint: &str,
) -> Option<f64> {
    let resp = widgets::hit(app, ui, id, rect, Sense::click_and_drag(), hint);
    // The drag is this display's while the pointer holds it.
    let held = resp.dragged() || resp.drag_stopped();
    let value = app.settings.number_drag.filter(|_| held).unwrap_or(stored);
    widgets::lcd(ui.painter(), rect, &show(value), 13.0, t::TEXT(), Align2::CENTER_CENTER);
    widgets::access(app, ui, resp.id, |node| crate::focus::slider(node, ((value - min) / (max - min)) as f32, Some(show(value))));
    let nudged = app.focus.nudge(ui, &resp).and_then(crate::focus::Nudge::pixels);
    if let Some(d) = widgets::drag_amount(ui, &resp, 1.0) {
        app.settings.number_drag = Some((value + f64::from(d) * unit * 0.5).clamp(min, max));
    }
    // One write when the drag ends, not one per pixel; an arrow key is a write of its own.
    let moved = if resp.dragged() { None } else { app.settings.number_drag.take().filter(|_| held).or(nudged.map(|d| value + f64::from(d) * unit * 0.5)) };
    moved.map(|value| ((value / unit).round() * unit).clamp(min, max))
}

/// The input's level, lying down: green, amber near the top, red at it.
fn level_bar(p: &egui::Painter, rect: Rect, level: f32) {
    widgets::sunken(p, rect, 1.0, t::FADER_SLOT());
    let (inner, frac) = (rect.shrink(1.0), widgets::meter_frac(20.0 * level.max(1e-6).log10()));
    let color = if frac > 0.89 {
        t::RECORD()
    } else if frac > 0.7 {
        t::METER_HIGH()
    } else {
        t::METER_LOW()
    };
    p.rect_filled(Rect::from_min_size(inner.min, vec2(inner.width() * frac, inner.height())), 0.0, color);
}

/// The recording rows of the Audio tab: which input channels a take is made of, the recording
/// offset and the measurement that finds it, and input monitoring with the input's meter.
fn recording(app: &mut LoopcraftApp, ui: &Ui, rows: &mut Rows, current: &Value) {
    let p = ui.painter().clone();
    let switch = |app: &mut LoopcraftApp, id: &str, rect: Rect, key: &str, caption: &str, hint: &str| {
        toggle(app, ui, id, rect, key, current, hint);
        widgets::label(&p, rect.with_min_x(rect.left() + rect.height() + 4.0), caption, 11.5, t::TEXT());
    };
    let row = rows.next(ui, "Input channels");
    let (pick, rest) = row.split_left_right_at_x(row.left() + 124.0);
    let (stereo, first) = (current["input_stereo"] == true, current["input_channel"].as_u64().unwrap_or(0) as usize);
    // Every channel the device has, and the chosen one though it has not: a saved choice stays on show.
    let count = app.rec.input.map_or(2, |input| usize::from(input.channels)).saturating_sub(usize::from(stereo)).max(first + 1);
    let channels: Vec<(String, Value)> =
        (0..count).map(|n| (if stereo { format!("Channels {} + {}", n + 1, n + 2) } else { format!("Channel {}", n + 1) }, json!(n))).collect();
    choice(app, ui, "settings.audio.channel", pick, "input_channel", current, &channels, "The input channel that is recorded and monitored");
    let (pair, mono) = rest.with_min_x(rest.left() + 10.0).split_left_right_at_fraction(0.5);
    switch(app, "settings.audio.stereo", pair, "input_stereo", "Stereo pair", "Record that channel and the next one as a stereo pair");
    switch(
        app,
        "settings.audio.monoFiles",
        mono,
        "mono_files",
        "Mono files",
        "Keep a take of one channel as a mono file; off, as a stereo file with it on both sides",
    );

    let row = rows.next(ui, "Recording offset");
    let (offset, measure) = row.split_left_right_at_x(row.left() + 96.0);
    let hint = "Recording offset: takes are moved this much earlier on top of the latency the devices report. Drag up or down";
    let range = (0.1, -prefs::MAX_OFFSET_MS, prefs::MAX_OFFSET_MS);
    number(app, ui, "settings.audio.offset", offset, "record_offset_ms", current, range, |ms| format!("{ms:+.1} ms"), hint);
    // Listening for the sweep, then looking for it in what was heard (off the thread that draws).
    let (listening, finding) = (app.rec.measuring.is_some(), app.rec.analysis.is_some());
    let busy = listening || finding;
    let hint = "Plays a short sweep through the output and listens for it on the input: join them with a cable, or hold the microphone to the speaker";
    let caption = if busy { "Measuring…" } else { "Measure round trip" };
    if text_button(app, ui, "settings.audio.measure", measure.with_min_x(measure.left() + 10.0), caption, busy, hint) && !busy {
        app.measure_round_trip();
    }

    // What the measurement found, and the offer to make the offset of it.
    let line = Rect::from_min_size(pos2(rows.left, rows.y - 4.0), vec2(rows.right - rows.left, 22.0));
    rows.y += 24.0;
    let reported = crate::recording::reported(app) * 1000.0;
    match (listening, app.rec.measured.clone()) {
        (true, _) => widgets::label(&p, line, "Listening for the sweep…", 11.0, t::ACCENT()),
        _ if finding => widgets::label(&p, line, "Finding the sweep in what was heard…", 11.0, t::ACCENT()),
        (_, Some(Ok(found))) => {
            let (text, offer) = line.split_left_right_at_x(line.right() - 150.0);
            let found = found * 1000.0;
            widgets::label(&p, text, &format!("Round trip {found:.1} ms; {reported:.1} ms of it is reported"), 11.0, t::LED());
            let wanted = ((found - reported) * 10.0).round() / 10.0;
            let hint = "Sets the recording offset so that takes are moved earlier by the round trip that was measured";
            if text_button(app, ui, "settings.audio.useMeasured", offer, &format!("Set offset to {wanted:+.1} ms"), false, hint) {
                app.exec("options.set", json!({"record_offset_ms": wanted}));
                app.rec.measured = None;
            }
        }
        (_, Some(Err(why))) => widgets::label(&p, line, &why, 11.0, t::RECORD()),
        (_, None) => widgets::label(&p, line, &format!("Reported round trip: {reported:.1} ms. Measure it to find what is not reported."), 11.0, t::TEXT_DIM()),
    }

    let row = rows.next(ui, "Monitor input");
    let lamp = Rect::from_min_size(row.min, vec2(row.height(), row.height()));
    let hint = "Monitor input: the live input is heard through the mixer track beside this. Use headphones: a microphone near the speakers feeds back";
    if widgets::led(app, ui, "settings.audio.monitor", lamp, app.session.monitor_input, hint).clicked() {
        app.exec("options.monitorInput", json!({}));
    }
    let (through, meter) = row.with_min_x(lamp.right() + 6.0).split_left_right_at_x(lamp.right() + 6.0 + 124.0);
    let name = |i: usize, name: &str| {
        if i == 0 {
            "Master".to_string()
        } else if name.is_empty() {
            format!("Insert {i}")
        } else {
            name.to_string()
        }
    };
    let mut tracks: Vec<(String, Value)> = app.session.project.mixer.iter().enumerate().map(|(i, insert)| (name(i, &insert.name), json!(i))).collect();
    if let Some(gone) = current["monitor_track"].as_u64().filter(|track| *track as usize >= tracks.len()) {
        tracks.push((format!("Insert {gone} (not here: master)"), json!(gone)));
    }
    choice(
        app,
        ui,
        "settings.audio.monitorTrack",
        through,
        "monitor_track",
        current,
        &tracks,
        "The mixer track the monitored input plays through, effects and all",
    );
    let (bar, clip) = meter.with_min_x(meter.left() + 10.0).split_left_right_at_x(meter.right() - 18.0);
    level_bar(&p, bar.shrink2(vec2(0.0, 7.0)), app.rec.level);
    app.register("settings.audio.level", bar);
    let resp = widgets::hit(app, ui, "settings.audio.clip", clip, Sense::click(), "Lit once the input has clipped: turn the input down. Click to put it out");
    widgets::light(&p, clip.center(), 4.5, t::RECORD(), app.rec.clipped);
    if resp.clicked() {
        app.rec.clipped = false;
    }
    // The meter moves while the input is open.
    if app.session.monitor_input || busy || app.capture_wanted {
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(50));
    }
}

/// The MIDI input ports, each with its on/off light. A port that is switched on but not connected
/// stays listed, so that it can be switched off. Below them, the output port that notes and clock
/// are sent to (Options ▸ Enable MIDI output and Enable MIDI master sync).
fn midi(app: &mut LoopcraftApp, ui: &mut Ui, area: Rect, current: &Value) {
    let enabled: BTreeSet<&str> = current["midi_inputs"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let [_, _, connected, outputs] = listed(&mut app.settings).clone();
    let ports: Vec<(&str, bool)> = connected
        .iter()
        .map(|name| (name.as_str(), true))
        .chain(enabled.iter().filter(|name| !connected.iter().any(|c| c == *name)).map(|name| (*name, false)))
        .collect();
    let (head, rest) = area.split_top_bottom_at_y(area.top() + LINE);
    let (body, foot) = rest.split_top_bottom_at_y(rest.bottom() - 30.0);
    let about = match (&app.settings.midi, ports.is_empty()) {
        (None, _) => "This version of LoopCraft has no MIDI input.",
        (_, true) => "No MIDI input ports found. Connect a keyboard, then rescan.",
        _ => "Input ports: the ones switched on play the selected channel",
    };
    let (head, velocity) = head.split_left_right_at_x(head.right() - VELOCITY_W);
    widgets::label(ui.painter(), head, about, 12.0, t::TEXT_DIM());
    if !ports.is_empty() {
        widgets::label(ui.painter(), velocity.with_min_x(velocity.left() + 3.0), "Velocity", 12.0, t::TEXT_DIM());
    }
    list(app, ui, "settings.midi.list", body, ports.len(), |app, ui, n, line| {
        let Some(&(name, connected)) = ports.get(n) else { return };
        let on = enabled.contains(name);
        let lamp = Rect::from_min_size(line.min, vec2(LINE, LINE));
        if widgets::led(app, ui, &format!("settings.midi.{n}"), lamp, on, "Listen to this MIDI input port").clicked() {
            let wanted: Vec<&str> = enabled.iter().copied().filter(|other| *other != name).chain((!on).then_some(name)).collect();
            app.exec("options.set", json!({"midi_inputs": wanted}));
        }
        let (text, curve) = Rect::from_min_max(pos2(lamp.right() + 6.0, line.top()), line.max).split_left_right_at_x(line.right() - VELOCITY_W);
        let (caption, color) = if connected { (name.to_string(), t::TEXT()) } else { (format!("{name} (not connected)"), t::TEXT_DIM()) };
        widgets::label(ui.painter(), text, &caption, 12.0, color);
        // How hard its notes play: a curve, and how far it bends (or the one velocity of Fixed).
        let velocity = prefs::velocity_of(name);
        let (curve, amount) = curve.split_left_right_at_x(curve.left() + 92.0);
        let hint = "How hard this keyboard's notes play: Soft makes light touches louder, Hard asks for a firmer strike, Fixed plays every note alike";
        if let Some(curve) = pick(app, ui, &format!("settings.midi.{n}.curve"), curve.shrink2(vec2(3.0, 1.0)), &json!(velocity.curve), &curves(), hint) {
            app.exec("options.velocity", json!({"port": name, "curve": curve}));
        }
        if velocity.curve != prefs::VelocityCurve::Linear {
            let (id, hint) = (format!("settings.midi.{n}.amount"), "How far the curve bends, or the velocity Fixed plays at. Drag up or down");
            let show = |amount: f64| format!("{:.0}%", amount * 100.0);
            if let Some(amount) = dial(app, ui, &id, amount.shrink2(vec2(3.0, 1.0)), velocity.amount, (0.01, 0.0, 1.0), show, hint) {
                app.exec("options.velocity", json!({"port": name, "amount": amount}));
            }
        }
    });
    let (output, at) = foot.with_min_y(foot.bottom() - 24.0).split_left_right_at_fraction(0.5);
    let hint = "The MIDI output port: notes and clock go there when Options > Enable MIDI output and Enable MIDI master sync are on";
    choice(app, ui, "settings.midi.output", output.shrink2(vec2(3.0, 0.0)), "midi_output_port", current, &devices("No MIDI output", &outputs), hint);
    rescan(app, ui, "settings.midi.rescan", at.shrink2(vec2(3.0, 0.0)));
}

/// The width of a MIDI input's velocity curve and its amount.
const VELOCITY_W: f32 = 156.0;

fn curves() -> [(String, Value); 4] {
    use prefs::VelocityCurve::*;
    [("Linear", Linear), ("Soft", Soft), ("Hard", Hard), ("Fixed", Fixed)].map(|(name, curve)| (name.to_string(), json!(curve)))
}

/// Every command with its shortcut. Clicking a shortcut makes it wait for the next combination
/// pressed (see [`capture`]).
fn keyboard(app: &mut LoopcraftApp, ui: &mut Ui, area: Rect) {
    let (head, rest) = area.split_top_bottom_at_y(area.top() + 24.0);
    let (field, all) = head.split_left_right_at_x(head.right() - 96.0);
    let edit = ui.put(field, egui::TextEdit::singleline(&mut app.settings.search).hint_text("Search commands").desired_width(field.width()));
    app.register("settings.keyboard.search", edit.rect);
    if text_button(app, ui, "settings.keyboard.resetAll", all.with_min_x(all.left() + 6.0), "Reset all", false, "Every command gets its own shortcut back") {
        app.exec("options.resetShortcuts", json!({}));
    }
    let query = app.settings.search.trim().to_string();
    let has = |text: &str| text.as_bytes().windows(query.len()).any(|part| part.eq_ignore_ascii_case(query.as_bytes()));
    let found: Vec<_> = COMMANDS.iter().filter(|c| query.is_empty() || has(c.label) || has(c.menu) || has(c.id)).collect();
    list(app, ui, "settings.keyboard.list", rest.with_min_y(rest.top() + 6.0), found.len(), |app, ui, n, line| {
        let Some(c) = found.get(n) else { return };
        let p = ui.painter();
        let (text, right) = line.shrink2(vec2(0.0, 1.0)).split_left_right_at_x(line.right() - 142.0);
        let (name, path) = text.split_left_right_at_fraction(0.46);
        widgets::label(p, name.with_min_x(name.left() + 4.0).with_max_x(name.right() - 6.0), c.label, 12.0, t::TEXT());
        // Commands without a menu item are told apart by their id.
        let place = if c.menu.is_empty() { c.id.to_string() } else { c.menu.replace('/', " > ") };
        widgets::label(p, path.with_max_x(path.right() - 6.0), &place, 11.0, t::TEXT_DIM());

        let (cell, reset) = right.split_left_right_at_x(right.right() - 34.0);
        let keys = prefs::shortcut_of(c.id);
        let waiting = app.settings.capture == Some(c.id);
        let hint = "Click, then press the new keys. Esc cancels, Delete clears";
        let resp = widgets::hit(app, ui, &format!("settings.keyboard.{}", c.id), cell, Sense::click(), hint);
        let (shown, color) = match (waiting, control::parse_shortcut(&keys)) {
            (true, _) => ("Press the keys…", t::ACCENT()),
            (_, Some(_)) => (keys.as_str(), t::TEXT()),
            // Set from outside with a key this keyboard does not know.
            (_, None) => (keys.as_str(), t::RECORD()),
        };
        widgets::lcd(p, cell, shown, 11.5, color, Align2::CENTER_CENTER);
        if resp.clicked() {
            app.settings.capture = (!waiting).then_some(c.id);
        }
        let reset = Rect::from_center_size(reset.center(), vec2(22.0, 20.0));
        if keys != c.shortcut
            && widgets::icon_button(
                app,
                ui,
                &format!("settings.keyboard.{}.reset", c.id),
                reset,
                Icon::Undo,
                false,
                t::TEXT(),
                "Back to this command's own shortcut",
            )
            .clicked()
        {
            app.exec("options.shortcut", json!({"command": c.id}));
        }
    });
}

fn general(app: &mut LoopcraftApp, ui: &Ui, rows: &mut Rows, current: &Value) {
    let scales: Vec<(String, Value)> = [0.75, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0].iter().map(|s| (format!("{:.0}%", s * 100.0), json!(s))).collect();
    choice(app, ui, "settings.general.scale", rows.next(ui, "Interface scale"), "ui_scale", current, &scales, "The size of everything on screen");
    let every: Vec<(String, Value)> =
        [5u32, 15, 30, 60, 120, 300].iter().map(|s| (if *s < 60 { format!("Every {s} seconds") } else { format!("Every {} min", s / 60) }, json!(s))).collect();
    choice(
        app,
        ui,
        "settings.general.autosave",
        rows.next(ui, "Recovery copy"),
        "autosave_secs",
        current,
        &every,
        "How often unsaved work is copied for recovery",
    );

    let display = rows.next(ui, "Tempo of new projects");
    let display = Rect::from_min_size(display.min, vec2(96.0, display.height()));
    let hint = "Tempo of new projects: drag up or down";
    number(app, ui, "settings.general.tempo", display, "default_tempo", current, (1.0, 10.0, 522.0), |tempo| format!("{tempo:.0} BPM"), hint);

    toggle(
        app,
        ui,
        "settings.general.typingKeyboard",
        rows.next(ui, "Typing keyboard"),
        "typing_keyboard",
        current,
        "The computer keyboard plays the selected channel",
    );
    toggle(app, ui, "settings.general.metronome", rows.next(ui, "Metronome"), "metronome", current, "A click on every beat while playing");
    let hint = "When LoopCraft starts: open the project you last opened or saved, instead of a new one";
    toggle(app, ui, "settings.general.reopen", rows.next(ui, "Reopen last project"), "reopen_last", current, hint);
    let hint = "When LoopCraft starts without a project: show the welcome window (Help ▸ Welcome)";
    toggle(app, ui, "settings.general.welcome", rows.next(ui, "Welcome on start"), "show_welcome", current, hint);
    let hint = "High contrast: stronger lettering and outlines around every control, in the theme you use";
    toggle(app, ui, "settings.general.highContrast", rows.next(ui, "High contrast"), "high_contrast", current, hint);
    let hint = "Reduce motion: nothing fades or eases in, lists do not scroll smoothly, and the meters do not fall back slowly";
    toggle(app, ui, "settings.general.reduceMotion", rows.next(ui, "Reduce motion"), "reduce_motion", current, hint);
}

fn themes(app: &mut LoopcraftApp, ui: &Ui, area: Rect) {
    const THEMES: [(Theme, &str, &str); 3] = [(Theme::Charcoal, "charcoal", "Charcoal"), (Theme::Dark, "dark", "Dark"), (Theme::Light, "light", "Light")];
    let p = ui.painter().clone();
    let active = t::current();
    let width = area.width() / THEMES.len() as f32;
    for (n, (theme, id, name)) in THEMES.into_iter().enumerate() {
        let cell = Rect::from_min_size(pos2(area.left() + width * n as f32, area.top()), vec2(width, 132.0)).shrink(5.0);
        let resp = widgets::hit(app, ui, &format!("settings.theme.{id}"), cell, Sense::click(), &format!("Use the {name} theme"));
        // The swatch is painted in its own theme's tokens: borrow them for a moment.
        t::set(theme);
        let (window, bar, inset, accent, led, text) = (t::WINDOW(), t::TOOLBAR(), t::INSET_DARK(), t::ACCENT(), t::LED(), t::TEXT());
        t::set(active);
        widgets::raised(&p, cell, 4.0, window, resp.is_pointer_button_down_on());
        let face = cell.shrink(5.0);
        p.rect_filled(Rect::from_min_size(face.min, vec2(face.width(), 16.0)), 2.0, bar);
        let well = Rect::from_min_max(face.min + vec2(0.0, 22.0), face.max - vec2(0.0, 26.0));
        p.rect_filled(well, 2.0, inset);
        for step in 0..4 {
            let key = Rect::from_min_size(well.min + vec2(8.0 + 26.0 * step as f32, 10.0), vec2(20.0, well.height() - 20.0));
            p.rect_filled(key, 2.0, if step % 2 == 0 { accent } else { bar });
        }
        p.circle_filled(pos2(face.right() - 10.0, face.top() + 8.0), 3.5, led);
        p.text(pos2(face.center().x, face.bottom() - 11.0), Align2::CENTER_CENTER, name, t::font(13.0), text);
        if theme == active {
            p.rect_stroke(cell.expand(2.0), 5.0, egui::Stroke::new(2.0, t::ACCENT()), egui::StrokeKind::Outside);
        }
        if resp.clicked() {
            app.exec("options.set", json!({"theme": id}));
        }
    }
}

fn body(app: &mut LoopcraftApp, ui: &mut Ui, tab: Tab) {
    let (rect, _) = ui.allocate_exact_size(SIZE, Sense::hover());
    let p = ui.painter().clone();
    p.rect_filled(rect, egui::CornerRadius { nw: 0, ne: 0, sw: 4, se: 4 }, t::RACK());
    let inner = rect.shrink(PAD);

    let pitch = (inner.width() + 4.0) / Tab::ALL.len() as f32;
    for (n, other) in Tab::ALL.into_iter().enumerate() {
        let (id, caption) = (other.id(), ["Audio", "MIDI", "General", "Keyboard", "Theme"].get(n).copied().unwrap_or_default());
        let at = Rect::from_min_size(inner.min + vec2(pitch * n as f32, 0.0), vec2(pitch - 4.0, 24.0));
        if text_button(app, ui, &format!("settings.tab.{id}"), at, caption, other == tab, &format!("{caption} settings")) {
            app.exec(&format!("options.{id}"), json!({}));
        }
    }

    let panel = Rect::from_min_max(inner.min + vec2(0.0, 32.0), inner.max - vec2(0.0, 32.0));
    widgets::sunken(&p, panel, 4.0, t::INSET());
    let area = panel.shrink(10.0);
    let mut rows = Rows { left: area.left(), right: area.right(), y: area.top() };
    let current = json!(app.session.prefs());
    match tab {
        Tab::Audio => audio(app, ui, &mut rows, &current),
        Tab::Midi => midi(app, ui, area, &current),
        Tab::General => general(app, ui, &mut rows, &current),
        Tab::Keyboard => keyboard(app, ui, area),
        Tab::Theme => themes(app, ui, area),
    }

    let foot = Rect::from_min_max(pos2(inner.left(), inner.bottom() - 24.0), inner.max);
    if text_button(
        app,
        ui,
        "settings.reset",
        Rect::from_min_size(foot.min, vec2(130.0, 24.0)),
        "Reset to defaults",
        false,
        "Puts every setting back as it came",
    ) {
        app.exec("options.reset", json!({}));
    }
    if text_button(app, ui, "settings.close", Rect::from_min_max(pos2(foot.right() - 88.0, foot.top()), foot.max), "Close", false, "Close the settings") {
        app.session.view.settings = None;
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use egui::{Event, Key, Modifiers};

    use super::*;
    use crate::rig::sandbox;

    /// One frame of the keyboards in which `key` goes down.
    fn press(app: &mut LoopcraftApp, ctx: &egui::Context, key: Key, modifiers: Modifiers) {
        let events = vec![Event::ModifiersChanged(modifiers), Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers }];
        ctx.begin_pass(egui::RawInput { events, ..Default::default() });
        app.keyboards(ctx);
        // No renderer to hand the font atlas to.
        ctx.end_pass().textures_delta.clear();
    }

    #[test]
    fn a_shortcut_cell_takes_the_next_combination_without_running_anything() {
        let dir = sandbox("keys");
        let ctx = egui::Context::default();
        let mut app = LoopcraftApp::new(loopcraft_engine::Session::default());
        let ctrl = Modifiers::CTRL | Modifiers::COMMAND;
        // What a cell would write is what the commands already say: conflicts are found by spelling.
        for c in COMMANDS.iter().filter(|c| !c.shortcut.is_empty()) {
            let parsed = control::parse_shortcut(c.shortcut).unwrap_or_else(|| panic!("{}: {} is no shortcut", c.id, c.shortcut));
            assert_eq!(control::format_shortcut(parsed.modifiers, parsed.logical_key), c.shortcut, "{}", c.id);
        }

        // Ctrl+T is the typing keyboard's: pressed into the metronome's cell it moves there, and
        // neither command runs.
        app.exec("options.keyboard", json!({}));
        app.settings.capture = Some("options.metronome");
        press(&mut app, &ctx, Key::T, ctrl);
        assert_eq!((prefs::shortcut_of("options.metronome"), prefs::shortcut_of("options.typingKeyboard")), ("Ctrl+T".into(), String::new()));
        assert!(app.settings.capture.is_none() && app.session.typing_keyboard && !app.session.metronome);
        assert!(app.notice.contains("Ctrl+T was the shortcut of Typing keyboard"), "{}", app.notice);
        // From then on the dispatcher follows it, and the old combination does nothing.
        press(&mut app, &ctx, Key::T, ctrl);
        assert!(app.session.typing_keyboard && app.session.metronome);
        press(&mut app, &ctx, Key::M, ctrl);
        assert!(app.session.metronome);

        // A bare key is a shortcut too, and does not play the typing keyboard on its way in.
        app.settings.capture = Some("transport.panic");
        press(&mut app, &ctx, Key::Z, Modifiers::NONE);
        assert_eq!(prefs::shortcut_of("transport.panic"), "Z");
        assert!(app.held.is_empty() && app.session.with_renderer(|r| r.voice_count()) == 0);

        // Esc backs out; Backspace and Delete leave the command without a shortcut.
        app.settings.capture = Some("transport.panic");
        press(&mut app, &ctx, Key::Escape, Modifiers::NONE);
        assert_eq!((app.settings.capture, prefs::shortcut_of("transport.panic")), (None, "Z".into()));
        for key in [Key::Backspace, Key::Delete] {
            app.exec("options.shortcut", json!({"command": "transport.panic"}));
            app.settings.capture = Some("transport.panic");
            press(&mut app, &ctx, key, Modifiers::NONE);
            assert_eq!((app.settings.capture, prefs::shortcut_of("transport.panic")), (None, String::new()));
        }

        // Closing the window ends the wait: the keys are the app's again.
        app.settings.capture = Some("file.new");
        app.session.view.settings = None;
        press(&mut app, &ctx, Key::T, ctrl);
        assert!(app.settings.capture.is_none() && !app.session.metronome && prefs::shortcut_of("file.new") == "Ctrl+N");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two ports, "Keys" and "Pads"; a port delivers only while it is open.
    #[derive(Clone, Default)]
    struct Ports {
        open: Rc<RefCell<BTreeSet<String>>>,
        sent: Rc<RefCell<Vec<(&'static str, [u8; 3])>>>,
    }

    impl MidiInputHost for Ports {
        fn ports(&self) -> Vec<String> {
            vec!["Keys".into(), "Pads".into()]
        }

        fn open(&mut self, ports: &BTreeSet<String>) -> Result<(), String> {
            *self.open.borrow_mut() = ports.clone();
            if ports.contains("Busy") { Err("Busy: in use".into()) } else { Ok(()) }
        }

        fn poll(&mut self) -> Vec<(std::sync::Arc<str>, MidiEvent)> {
            let open = self.open.borrow();
            self.sent
                .borrow_mut()
                .drain(..)
                .filter(|(port, _)| open.contains(*port))
                .filter_map(|(port, message)| Some((port.into(), MidiEvent::parse(&message)?)))
                .collect()
        }
    }

    #[test]
    fn midi_notes_play_and_record_like_the_typing_keyboard_on_the_ports_switched_on() {
        let dir = sandbox("midi");
        let ctx = egui::Context::default();
        let ports = Ports::default();
        let mut app = LoopcraftApp::new(loopcraft_engine::Session::default()).with_midi_input(Box::new(ports.clone()));
        let play = |app: &mut LoopcraftApp, port, message| {
            ports.sent.borrow_mut().push((port, message));
            app.midi_input();
        };
        let voices = |app: &LoopcraftApp| app.session.with_renderer(|r| r.voice_count());

        // Nothing is switched on yet. A saved port that is not connected is not an error.
        sync(&mut app, &ctx);
        play(&mut app, "Keys", [0x90, 60, 100]);
        assert_eq!((voices(&app), ports.open.borrow().len()), (0, 0));
        app.exec("options.set", json!({"midi_inputs": ["Keys", "Unplugged"]}));
        sync(&mut app, &ctx);
        assert!(app.status.is_empty() && ports.open.borrow().contains("Keys"));

        // The port that is on plays the selected channel; the other is not heard.
        play(&mut app, "Pads", [0x90, 64, 100]);
        assert_eq!(voices(&app), 0);
        play(&mut app, "Keys", [0x90, 60, 100]);
        play(&mut app, "Keys", [0xB0, 1, 64]);
        assert_eq!((voices(&app), app.held.len()), (1, 1));
        play(&mut app, "Keys", [0x80, 60, 0]);
        assert!(app.held.is_empty() && app.session.project.patterns[0].notes.is_empty(), "not recording: nothing written");

        // Record armed and the pattern playing: the note lands in it, as hard as it was struck.
        app.recording = true;
        app.transport = crate::Transport { playing: true, tick: 0.0 };
        play(&mut app, "Keys", [0x91, 62, 64]);
        app.transport.tick = 48.0;
        play(&mut app, "Keys", [0x91, 62, 0]);
        let notes: Vec<_> = app.session.project.patterns[0].notes.values().flatten().cloned().collect();
        assert_eq!(notes.len(), 1);
        assert_eq!((notes[0].key, notes[0].start, notes[0].len, notes[0].vel), (62, 0, 48, 64.0 / 127.0));

        // A port that will not open is a message; switched off, a port falls silent; Rescan opens again.
        app.exec("options.set", json!({"midi_inputs": ["Busy"]}));
        sync(&mut app, &ctx);
        assert!(app.status.contains("MIDI input: Busy"), "{}", app.status);
        app.exec("options.set", json!({"midi_inputs": []}));
        sync(&mut app, &ctx);
        play(&mut app, "Keys", [0x90, 65, 100]);
        assert!(app.held.is_empty() && ports.open.borrow().is_empty());
        app.exec("options.set", json!({"midi_inputs": ["Pads"]}));
        sync(&mut app, &ctx);
        ports.open.borrow_mut().clear();
        app.settings.rescan();
        sync(&mut app, &ctx);
        assert!(ports.open.borrow().contains("Pads") && listed(&mut app.settings)[2] == ["Keys", "Pads"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_keyboard_plays_like_an_instrument_its_pedal_wheel_and_pressure_and_its_curve() {
        let dir = sandbox("midi-play");
        let ctx = egui::Context::default();
        let ports = Ports::default();
        let mut app = LoopcraftApp::new(loopcraft_engine::Session::default()).with_midi_input(Box::new(ports.clone()));
        let play = |app: &mut LoopcraftApp, port, message| {
            ports.sent.borrow_mut().push((port, message));
            app.midi_input();
        };
        let voices = |app: &LoopcraftApp| app.session.with_renderer(|r| r.voice_count());
        let notes = |app: &LoopcraftApp| app.session.project.patterns[0].notes.values().flatten().map(|n| (n.key, n.start, n.len, n.vel)).collect::<Vec<_>>();
        app.exec("options.set", json!({"midi_inputs": ["Keys", "Pads"]}));
        app.exec("options.velocity", json!({"port": "Pads", "curve": "fixed", "amount": 1.0}));
        sync(&mut app, &ctx);
        app.recording = true;
        app.transport = crate::Transport { playing: true, tick: 0.0 };

        // The pedal (on any port) holds a key let go until it lifts, and the note is recorded that long.
        play(&mut app, "Pads", [0x90, 60, 10]);
        play(&mut app, "Keys", [0xB0, 64, 127]);
        app.transport.tick = 24.0;
        play(&mut app, "Pads", [0x80, 60, 0]);
        assert_eq!((voices(&app), app.held.len(), notes(&app).len()), (1, 1, 0), "still sounding");
        // A key struck again under the pedal ends the note it held and starts over; the typing keyboard is held too.
        app.transport.tick = 48.0;
        play(&mut app, "Keys", [0x90, 60, 127]);
        app.play(62, true, None);
        app.play(62, false, None);
        play(&mut app, "Keys", [0x80, 60, 0]);
        assert_eq!(notes(&app), [(60, 0, 48, 1.0)], "fixed at full, as Pads has it, though struck softly");
        assert_eq!(app.held.len(), 2);
        app.transport.tick = 96.0;
        play(&mut app, "Keys", [0xB0, 64, 0]);
        assert!(app.held.is_empty() && app.sustained.is_empty());
        let mut written = notes(&app);
        written.sort_by_key(|n| n.0);
        assert_eq!(written, [(60, 0, 48, 1.0), (60, 48, 48, 1.0), (62, 48, 48, 0.78)], "Keys plays as struck; the typing keyboard leaves it to the engine");
        app.recording = false;

        // The wheel bends the selected channel and lets it go when another is selected; pressure goes to it too.
        let last = |app: &LoopcraftApp| app.session.log().back().map(|line| (line.command.clone(), line.params.clone())).unwrap_or_default();
        play(&mut app, "Keys", [0xE0, 0x7F, 0x7F]);
        assert_eq!((app.bent, last(&app).0.as_str()), (Some(0), "channel.bend"));
        play(&mut app, "Keys", [0xA0, 60, 127]);
        assert_eq!(last(&app), ("channel.pressure".to_string(), json!({"channel": 0, "key": 60, "amount": 1.0, "drag": "pressure"}).to_string()));
        app.session.channel = 1;
        app.midi_input();
        assert_eq!((app.bent, last(&app)), (None, ("channel.bend".to_string(), json!({"channel": 0, "amount": 0}).to_string())));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A host that notes which output it was asked for; the one called "gone" cannot be opened.
    struct Host(Rc<RefCell<Vec<String>>>);

    impl AudioSettingsHost for Host {
        fn outputs(&self) -> Vec<String> {
            vec!["Speakers".into()]
        }

        fn inputs(&self) -> Vec<String> {
            Vec::new()
        }

        fn apply(&mut self, prefs: &prefs::Prefs) -> Result<String, String> {
            self.0.borrow_mut().push(prefs.output_device.clone());
            if prefs.output_device == "gone" {
                Err("no such device".into())
            } else {
                Ok("Speakers
48000 Hz, 2 ch"
                    .into())
            }
        }
    }

    #[test]
    fn preferences_reach_the_host_once_per_change_and_a_failed_device_is_a_message() {
        let dir = sandbox("prefs");
        let ctx = egui::Context::default();
        let calls = Rc::new(RefCell::new(Vec::new()));
        let mut app = LoopcraftApp::new(loopcraft_engine::Session::default());

        // Without a host nothing saved is applied, but a change still is.
        sync(&mut app, &ctx);
        // (Not the interface scale: every app of the process follows the preferences, and the
        // other tests click where they measured.)
        app.exec("options.set", json!({"autosave_secs": 60, "theme": "dark"}));
        sync(&mut app, &ctx);
        assert_eq!((app.settings.autosave_secs, &app.settings.opened), (60.0, &None));

        // A host gets the saved settings on the first frame, then only what changes the audio.
        app = LoopcraftApp::new(loopcraft_engine::Session::default()).with_audio_settings(Box::new(Host(calls.clone())));
        assert_eq!(app.session.view.theme, Theme::Dark, "the saved theme is back");
        sync(&mut app, &ctx);
        sync(&mut app, &ctx);
        app.exec("options.set", json!({"metronome": true}));
        sync(&mut app, &ctx);
        assert_eq!(
            (calls.borrow().as_slice(), &app.settings.opened),
            (
                &[String::new()][..],
                &Some(Ok("Speakers
48000 Hz, 2 ch"
                    .into()))
            )
        );

        app.exec("options.set", json!({"output_device": "gone"}));
        sync(&mut app, &ctx);
        assert_eq!(calls.borrow().len(), 2);
        assert!(app.status.contains("No audio: no such device") && matches!(app.settings.opened, Some(Err(_))));

        // The test tone ends by itself.
        app.exec("channel.noteOn", json!({"key": loopcraft_project::ROOT_KEY}));
        app.settings.tone = Some((1.0, 0));
        app.now = 2.0;
        sync(&mut app, &ctx);
        assert!(app.settings.tone.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn background_audio_open_reports_outcome_without_blocking_sync() {
        struct AsyncHost {
            pending: Rc<RefCell<Option<Result<String, String>>>>,
            starts: Rc<RefCell<usize>>,
        }

        impl AudioSettingsHost for AsyncHost {
            fn outputs(&self) -> Vec<String> {
                vec!["Speakers".into()]
            }

            fn inputs(&self) -> Vec<String> {
                Vec::new()
            }

            fn apply(&mut self, _: &prefs::Prefs) -> Result<String, String> {
                Err("sync must use non-blocking start_apply".into())
            }

            fn start_apply(&mut self, _: &prefs::Prefs) -> Option<Result<String, String>> {
                *self.starts.borrow_mut() += 1;
                None
            }

            fn poll(&mut self) -> Option<Result<String, String>> {
                self.pending.borrow_mut().take()
            }
        }

        let dir = sandbox("async_audio");
        let ctx = egui::Context::default();
        let pending = Rc::new(RefCell::new(None));
        let starts = Rc::new(RefCell::new(0));
        let mut app = LoopcraftApp::new(loopcraft_engine::Session::default())
            .with_context(&ctx)
            .with_audio_settings(Box::new(AsyncHost { pending: pending.clone(), starts: starts.clone() }));

        // First sync starts opening without blocking and leaves `opening` set.
        sync(&mut app, &ctx);
        assert_eq!((*starts.borrow(), app.settings.opening, &app.settings.opened), (1, true, &None));

        // While opening in the background, the Audio tab shows the pending state without blocking.
        app.session.view.settings = Some(Tab::Audio);
        ctx.begin_pass(egui::RawInput::default());
        show(&mut app, &ctx, Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 720.0)), egui::Frame::NONE);
        ctx.end_pass().textures_delta.clear();

        // Subsequent syncs while still pending do not restart or overwrite state.
        sync(&mut app, &ctx);
        assert_eq!((*starts.borrow(), app.settings.opening, &app.settings.opened), (1, true, &None));

        // Once the background open finishes, poll delivers the outcome even without a prefs change.
        *pending.borrow_mut() = Some(Ok("Speakers\n48000 Hz, 2 ch".into()));
        sync(&mut app, &ctx);
        assert!(!app.settings.opening);
        assert_eq!(app.settings.opened, Some(Ok("Speakers\n48000 Hz, 2 ch".into())));

        // A failed background open sets the status message too.
        app.exec("options.set", json!({"output_device": "gone"}));
        sync(&mut app, &ctx);
        assert_eq!((*starts.borrow(), app.settings.opening, &app.settings.opened), (2, true, &None));
        *pending.borrow_mut() = Some(Err("audio server busy".into()));
        sync(&mut app, &ctx);
        assert!(!app.settings.opening);
        assert!(app.status.contains("No audio: audio server busy"));
        assert_eq!(app.settings.opened, Some(Err("audio server busy".into())));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
