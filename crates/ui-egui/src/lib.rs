//! The LoopCraft egui frontend. A thin shell over [`loopcraft_engine::Session`]: panels read the
//! project and dispatch commands; nothing here owns document state. The same [`LoopcraftApp`] runs
//! in the desktop app, the web app and the headless snapshot harness, and is fully drivable through
//! [`ControlRequest`]s (commands, state inspection, synthetic pointer and keyboard input).
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

use std::sync::mpsc::{Receiver, Sender};

use egui::{Align2, Rect, Sense, pos2, vec2};
use loopcraft_engine::views::{self, Layout, Snap};
use loopcraft_engine::{COMMANDS, Held, LINKS, Session, Snapshot, prefs, recopts::LeadIn};
use loopcraft_project::{PluginKind, STEP};
use serde_json::{Value, json};

mod audioedit;
mod autocurve;
mod autoedit;
mod browser;
mod composer;
mod control;
mod controllers;
mod export;
mod focus;
mod jobs;
mod markerlane;
pub mod midi;
mod midiimport;
mod mixer;
mod overview;
mod pads;
mod patterns;
#[cfg(test)]
mod perf;
mod perform;
mod piano;
mod pianotools;
mod pickers;
mod playlist;
mod plugin;
mod rack;
mod recording;
#[cfg(test)]
mod rig;
mod scripts;
mod settings;
mod tempolane;
#[cfg(test)]
mod tests_agent;
#[cfg(test)]
mod tests_extras;
#[cfg(test)]
mod tests_journeys;
#[cfg(test)]
mod tests_journeys2;
#[cfg(test)]
mod tests_stack;
pub mod theme;
mod toolbar;
mod welcome;
mod widgets;
mod workspace;

use theme as t;
use widgets::Icon;

/// One request on the control channel; the reply is `{"ok": true, "result": …}` or
/// `{"ok": false, "error": "…"}`.
pub struct ControlRequest {
    pub method: String,
    pub params: Value,
    pub reply: Sender<Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileDialog {
    Open,
    Save,
    ExportWav,
    ImportAudio,
    ImportMidi,
    ExportMidi,
    /// A folder to write several files into.
    ExportFolder,
    ExportFlac,
    ExportMp3,
    ExportOgg,
    /// A folder to look for installed plugins in.
    PluginFolder,
    ExportZip,
    OpenZip,
    /// A mixer track state (`.loopmix`) to write, and one to read.
    SaveMixerState,
    OpenMixerState,
    /// A channel state (`.loopchan`) to write, and one to read.
    SaveChannelState,
    OpenChannelState,
}

impl FileDialog {
    /// The dialog for the state file `command` reads or writes, when a menu runs it: a
    /// programmatic call names its path.
    pub(crate) fn of_state(command: &str) -> Option<FileDialog> {
        Some(match command {
            "mixer.saveState" => FileDialog::SaveMixerState,
            "mixer.loadState" => FileDialog::OpenMixerState,
            "channel.saveState" => FileDialog::SaveChannelState,
            "channel.loadState" => FileDialog::OpenChannelState,
            _ => return None,
        })
    }
}

/// Supplied by the host (native dialogs on desktop); returns the chosen path.
pub type FilePicker = Box<dyn FnMut(FileDialog) -> Option<String>>;

pub use loopcraft_engine::recording::TakeFile;
pub use recording::{InputInfo, Latency, Monitored};

/// The system audio input, supplied by hosts that have one. `start` begins a take (opening the
/// device if it is not open: the moment the system may ask the user for the microphone) into
/// `file`: the host tells it the device's format (`TakeFile::begin`) and writes every channel of
/// what it hears to it as it comes, away from its audio callback. `stop` ends the take and hands
/// the file back.
pub trait AudioRecorder {
    fn start(&mut self, file: TakeFile) -> Result<(), String>;
    fn stop(&mut self) -> Result<TakeFile, String>;
    /// The loudest sample (0–1) heard since the last call while the device is open (a take,
    /// monitoring), from hosts that can say: the input meter shows it, and Options ▸ Start on
    /// input lets the song wait for it.
    fn level(&mut self) -> f32 {
        0.0
    }
    /// What the chosen input is, from hosts that can say: its channels, and its rate and latency
    /// once it has run. Asked when the audio settings change and after a take, not every frame.
    fn input(&mut self) -> Option<InputInfo> {
        None
    }
    /// Begins querying the chosen input's format without blocking the interface thread.
    /// Synchronous hosts answer immediately; desktop hosts probe on a background thread and
    /// deliver the result through [`Self::poll_input`].
    fn start_input_probe(&mut self) -> Option<Option<InputInfo>> {
        Some(self.input())
    }
    /// Finishes a background [`Self::start_input_probe`] once it has answered.
    fn poll_input(&mut self) -> Option<Option<InputInfo>> {
        None
    }
    /// Input monitoring: passes the live input on (opening the device) until handed `None`.
    fn monitor(&mut self, _to: Option<Monitored>) -> Result<(), String> {
        Err("this version of LoopCraft cannot pass its input on".into())
    }
}

/// How loud the audio input has to get to start a song that waits for it.
const INPUT_THRESHOLD: f32 = 0.05;

/// A take that began while the song waited for its input, from where the input was first heard:
/// the wait is not part of the take.
/// shortcut: a take whose song a key started (the input stayed quiet) keeps the wait at its head;
/// time the wait if recording audio is ever begun that way.
fn heard(mut audio: loopcraft_dsp::AudioBuffer) -> loopcraft_dsp::AudioBuffer {
    let loud = |i: usize| audio.channels.iter().any(|c| c.get(i).is_some_and(|s| s.abs() > INPUT_THRESHOLD));
    let first = (0..audio.frames()).find(|&i| loud(i)).unwrap_or(0);
    for channel in &mut audio.channels {
        channel.drain(..first.min(channel.len()));
    }
    audio
}

/// The system's audio devices, supplied by hosts that can choose among them. `apply` opens the
/// output as the preferences ask (falling back where the device will not) and answers with what
/// was actually opened, for display; an error leaves the app running silent.
pub trait AudioSettingsHost {
    fn outputs(&self) -> Vec<String>;
    fn inputs(&self) -> Vec<String>;
    fn apply(&mut self, prefs: &loopcraft_engine::prefs::Prefs) -> Result<String, String>;
    /// Begins opening the output for `prefs` without blocking the interface thread. Synchronous
    /// hosts answer immediately; desktop hosts open in the background and deliver the outcome
    /// through [`Self::poll`].
    fn start_apply(&mut self, prefs: &loopcraft_engine::prefs::Prefs) -> Option<Result<String, String>> {
        Some(self.apply(prefs))
    }
    /// Finishes a background [`Self::start_apply`] once the device has opened or failed.
    fn poll(&mut self) -> Option<Result<String, String>> {
        None
    }
    /// How late what is played is heard, as far as the open output says.
    fn latency(&self) -> Option<Latency> {
        None
    }
}

/// Installed plugins' own editors, supplied by hosts that load plugins
/// ([`loopcraft_engine::hosting`]). A copy is named by its handle ([`loopcraft_audio::hosted::Plugin::handle`]).
pub trait PluginHost {
    /// Does what the plugins left for the interface's thread. Called every frame.
    fn idle(&mut self);
    /// Shows the editor of the copy `handle`, its window titled `title`.
    fn open_editor(&mut self, handle: u64, title: &str) -> Result<(), String>;
    fn editor_open(&self, handle: u64) -> bool;
    /// What stopped the copy `handle`, when its code crashed.
    fn stopped(&self, handle: u64) -> Option<String>;
}

/// A plugin whose editor window is open, named so that the window stays on it: a channel's
/// instrument by the channel's id, an effect by its mixer track and slot, which
/// `plugin::show_windows` follows as the project changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PluginTarget {
    Channel(u32),
    Effect(usize, usize),
}

/// What the tempo well keeps at its right end for the marks that it turns, and on each side of its lettering.
const TEMPO_ARROWS: f32 = 10.0;
const TEMPO_PAD: f32 = 5.0;

/// The tempo's lettering: whole beats a minute large, then the thousandths small.
fn tempo_lettering(ctx: &egui::Context, tempo: f32) -> (std::sync::Arc<egui::Galley>, std::sync::Arc<egui::Galley>) {
    let thousandths = ((tempo.fract() * 1000.0).round() as u32).min(999);
    let lay = |text: String, size: f32| ctx.fonts_mut(|fonts| fonts.layout_no_wrap(text, t::display(size), t::ACCENT()));
    (lay(format!("{}", tempo.trunc().max(0.0) as u32), 19.0), lay(format!(".{thousandths:03}"), 13.0))
}

/// The tempo well's width: the widest tempo there is (999.999), the marks and room on each side,
/// as the lettering measures.
fn tempo_width(ctx: &egui::Context) -> f32 {
    let (whole, fraction) = tempo_lettering(ctx, 999.999);
    (whole.size().x + fraction.size().x + TEMPO_ARROWS + 2.0 * TEMPO_PAD).ceil()
}

/// Where the tempo's two parts go in its `well`: right-aligned before the marks, the small one
/// standing on the large one's foot.
fn tempo_places(well: Rect, whole: egui::Vec2, fraction: egui::Vec2) -> (Rect, Rect) {
    let right = well.right() - TEMPO_ARROWS - TEMPO_PAD / 2.0;
    let large = Rect::from_min_size(pos2(right - fraction.x - whole.x, well.center().y - whole.y / 2.0), whole);
    (large, Rect::from_min_size(pos2(right - fraction.x, large.bottom() - fraction.y - 2.0), fraction))
}

/// The main menu: each with its title, the first part of its commands' menu paths, and its id.
const MENUS: [(&str, &str); 8] = [
    ("File", "menu.file"),
    ("Edit", "menu.edit"),
    ("Add", "menu.add"),
    ("Patterns", "menu.patterns"),
    ("View", "menu.view"),
    ("Options", "menu.options"),
    ("Tools", "menu.tools"),
    ("Help", "menu.help"),
];

/// The frame round a floating window's panel: its sides, the strip over its title bar that the
/// window is dragged by too, and its foot.
const FRAME: egui::Margin = egui::Margin { left: 7, right: 7, top: 5, bottom: 7 };
/// How far outside a floating window its edges answer to the pointer.
const GRIP: f32 = 4.0;

/// The four workspace windows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Panel {
    Playlist,
    PianoRoll,
    Rack,
    Mixer,
}

impl Panel {
    const ALL: [Panel; 4] = [Panel::Playlist, Panel::PianoRoll, Panel::Rack, Panel::Mixer];

    fn title(self) -> &'static str {
        match self {
            Panel::Playlist => "Playlist",
            Panel::PianoRoll => "Piano roll",
            Panel::Rack => "Channel rack",
            Panel::Mixer => "Mixer",
        }
    }

    fn id(self) -> &'static str {
        match self {
            Panel::Playlist => "playlist",
            Panel::PianoRoll => "pianoRoll",
            Panel::Rack => "channelRack",
            Panel::Mixer => "mixer",
        }
    }

    /// Its title bar's height.
    pub(crate) fn header_h(self) -> f32 {
        if self == Panel::Rack { 30.0 } else { 23.0 }
    }

    /// The window key and command that shows and hides it.
    fn of_command(id: &str) -> Option<Panel> {
        Panel::ALL.into_iter().find(|p| p.command() == id)
    }

    fn command(self) -> &'static str {
        match self {
            Panel::Playlist => "view.playlist",
            Panel::PianoRoll => "view.pianoRoll",
            Panel::Rack => "view.channelRack",
            Panel::Mixer => "view.mixer",
        }
    }

    /// The layer of its window in the windows layout.
    fn layer(self) -> egui::LayerId {
        egui::LayerId::new(egui::Order::Middle, egui::Id::new(("window", self.id())))
    }

    /// Where it floats until it is moved, from the workspace's top left corner (that of a
    /// 1920 by 1080 app window: the window is kept in the workspace as it is shown).
    fn home(self) -> Rect {
        match self {
            Panel::Playlist => Rect::from_min_size(pos2(484.0, 18.0), vec2(1126.0, 378.0)),
            Panel::Mixer => Rect::from_min_size(pos2(22.0, 482.0), vec2(1552.0, 435.0)),
            Panel::PianoRoll => Rect::from_min_size(pos2(271.0, 57.0), vec2(1000.0, 640.0)),
            Panel::Rack => Rect::from_min_size(pos2(108.0, 112.0), self.fit(vec2(580.0, 290.0))),
        }
    }

    /// The size its floating window takes when asked for `size`: no smaller than it can be used
    /// at, and for the channel rack whole steps across and whole rows down.
    fn fit(self, size: egui::Vec2) -> egui::Vec2 {
        let chrome = vec2(f32::from(FRAME.left + FRAME.right), f32::from(FRAME.top + FRAME.bottom) + self.header_h());
        match self {
            Panel::Playlist => size.max(vec2(520.0, 220.0)),
            Panel::Mixer => size.max(vec2(560.0, 400.0)),
            Panel::PianoRoll => size.max(vec2(540.0, 320.0)),
            Panel::Rack => rack::fit(size, chrome),
        }
    }
}

/// Where the workspace windows sit. Docked panels are laid out from the app window's size every
/// frame; floating ones are free windows.
pub(crate) struct Dock {
    /// Width of the rack-and-mixer column on the right.
    pub side_width: f32,
    /// Which of playlist / piano roll shows when both are docked.
    pub top_tab: Panel,
    was_open: [bool; 4],
    /// The browser's width, its splitter included.
    pub browser_w: f32,
    /// The workspace windows that are open, back to front (the windows layout), and the one a
    /// window key asked to bring forward this frame.
    order: Vec<Panel>,
    raise: Option<Panel>,
    /// The title bar of the panel being drawn: where its tools may go (left of the window keys),
    /// and the least its title needs, which its tools leave free.
    pub bar: Rect,
    pub title_min: f32,
    /// What its tools left of the bar for the title: from the end of those on the left to the
    /// start of those on the right.
    pub title: Rect,
}

impl Dock {
    /// Brings `panel` to the front of the open windows.
    fn bring_forward(&mut self, panel: Panel) {
        self.order.retain(|p| *p != panel);
        self.order.push(panel);
    }

    /// The tools of a title bar laid out from both ends: the room left for the title is noted.
    pub fn tools_end(&mut self, left: f32, right: f32) {
        self.title = Rect::from_x_y_ranges(left..=right.max(left), self.bar.y_range());
    }
}

/// The toolbar's layout cursor: slots flow left to right, in groups with a rule between them.
struct Row {
    x: f32,
    top: f32,
    height: f32,
    /// Where the row ends: a group that would run past it is left out whole.
    right: f32,
    /// The open group: its reserved background shape, where it started, and where its width is kept.
    open: Option<(egui::layers::ShapeIdx, f32, egui::Id)>,
    /// Groups that have given way to a window too narrow for the whole row.
    away: Vec<&'static str>,
}

impl Row {
    fn new(x: f32, top: f32, height: f32, right: f32, away: Vec<&'static str>) -> Row {
        Row { x, top, height, right, open: None, away }
    }

    fn slot(&mut self, w: f32, gap: f32) -> Rect {
        self.x += gap;
        let r = Rect::from_min_size(pos2(self.x, self.top), vec2(w, self.height));
        self.x += w + 3.0;
        r
    }

    /// A toolbar key's place: 30 by 33, centred on the row, 33 from the next.
    fn key(&mut self) -> Rect {
        self.slot(30.0, 0.0).shrink2(vec2(0.0, (self.height - 33.0).max(0.0) / 2.0))
    }

    fn close(&mut self, p: &egui::Painter) {
        if let Some((idx, start, width)) = self.open.take() {
            let edge = Rect::from_min_size(pos2(self.x + 1.0, self.top + 2.0), vec2(2.0, self.height - 4.0));
            p.set(idx, egui::Shape::rect_filled(edge, 0.0, t::TOOLBAR_LINE()));
            p.ctx().data_mut(|d| d.insert_temp(width, self.x - start));
            self.x += 2.0;
        }
    }

    /// Of the groups of a row (each with about the width it takes), those that give way, in
    /// `order`, until the rest fit in `room`. A `group.part` is a part of a group that gives way
    /// before the rest of it does, and takes no rule of its own.
    fn away(groups: &[(&'static str, f32)], order: &[&'static str], room: f32) -> Vec<&'static str> {
        let width = |id: &str| {
            let (group, part) = id.split_once('.').map_or((id, false), |(group, _)| (group, true));
            groups.iter().filter(|g| g.0 == id && prefs::toolbar_shown(group)).map(|g| g.1 + if part { 0.0 } else { 9.0 }).sum::<f32>()
        };
        let mut over = groups.iter().map(|g| width(g.0)).sum::<f32>() - room;
        order
            .iter()
            .take_while(|id| {
                let cut = over > 0.0;
                over -= width(id);
                cut
            })
            .copied()
            .collect()
    }

    /// Ends the open group and starts the next, `id` in `views::TOOLBARS`. False when the user has
    /// that group hidden (View ▸ Toolbars), or when the window is too narrow for it (at a large
    /// interface scale, say): nothing of it is laid out, rather than half of it cut off. How wide
    /// a group is is known from the frame before.
    fn group(&mut self, p: &egui::Painter, id: &'static str) -> bool {
        self.close(p);
        let width = egui::Id::new(("toolbar.width", id));
        let fits = self.x + 7.0 + p.ctx().data(|d| d.get_temp::<f32>(width)).unwrap_or(0.0) <= self.right;
        let shown = fits && prefs::toolbar_shown(id) && !self.away.contains(&id);
        if shown {
            self.x += 7.0;
            self.open = Some((p.add(egui::Shape::Noop), self.x, width));
        }
        shown
    }
}

enum Confirm {
    /// Unsaved changes stand in the way of this command, which runs with these parameters.
    Unsaved(String, Value),
    Recover,
    /// The user has a preset of the name already: `preset.save` with these parameters replaces it.
    Replace(Value),
    /// Renders still run in the background, and this command (with these parameters) closes the
    /// project they came from.
    Jobs(String, Value),
}

/// The one-line text prompt (renaming).
struct Prompt {
    title: String,
    text: String,
    command: &'static str,
    params: Value,
    focused: bool,
}

#[derive(Default)]
pub(crate) struct Transport {
    pub playing: bool,
    pub tick: f64,
}

/// What is dragged out of the browser (`browser.rs` says what a drop of each does where).
pub(crate) enum DragPayload {
    /// A file on disk: its path and kind.
    File(String, String),
    Plugin(PluginKind),
    Pattern(usize),
}

/// A drag out of the browser: what it carries, the lettering that follows the pointer, and the
/// command letting go would run, which the panel under the pointer offers every frame.
pub(crate) struct Drag {
    pub payload: DragPayload,
    label: String,
    drop: Option<(&'static str, Value)>,
}

pub struct LoopcraftApp {
    #[cfg(not(target_arch = "wasm32"))]
    updates: updates::Updates,
    pub session: Session,
    pub(crate) drag: Option<Drag>,
    control: Option<Receiver<ControlRequest>>,
    synthetic: Vec<egui::Event>,
    synthetic_modifiers: Option<egui::Modifiers>,
    release_modifiers: bool,
    /// Pending `ui.screenshot` requests: path and where to answer.
    shots: Vec<(String, Sender<Value>)>,
    /// Pending `ui.widgets` requests, answered after the frame that notes the controls' values.
    widget_asks: Vec<ControlRequest>,
    /// Automation ids and rects of the controls painted this frame / last frame.
    widgets: Vec<(String, Rect)>,
    last_widgets: Vec<(String, Rect)>,
    /// The ids of the frame before last: the next ones are written into them, not allocated.
    spare_ids: Vec<String>,
    /// Which of `widgets` / `last_widgets` (by place) a scroll area has scrolled out of sight.
    clipped: Vec<usize>,
    last_clipped: Vec<usize>,
    /// Which of them (by place) are painted controls that show nothing in the hint bar.
    unhinted: Vec<usize>,
    last_unhinted: Vec<usize>,
    /// The `ui.click` that waits for its control to be scrolled into sight.
    reveal: Option<control::Reveal>,
    picker: Option<FilePicker>,
    /// The host window has no system frame: draw the window buttons and handle drag and resize.
    chrome: bool,
    styled: bool,
    fonts_ready: bool,
    /// Hint-bar text set by the hovered control; shown one frame later.
    pub(crate) hint: String,
    hint_shown: String,
    /// Last command error, shown in the hint bar until the next hint.
    pub(crate) status: String,
    /// Something to tell that is no error (what a controller is waited for, what was last
    /// tweaked): shown in the hint bar as plain lettering, until the next command.
    pub(crate) notice: String,
    pub(crate) transport: Transport,
    /// Smoothed mixer meters.
    pub(crate) meters: Vec<[f32; 2]>,
    pub(crate) mixer: mixer::State,
    /// Bumped at the start of every drag: the undo-merge key of continuous edits.
    pub(crate) gesture: u64,
    pub(crate) plugin_windows: Vec<PluginTarget>,
    /// The project the open plugin windows were last checked against.
    pub(crate) plugins_held: Held,
    pub(crate) piano: piano::View,
    pub(crate) playlist: playlist::View,
    /// The automation point the playlist's point menu is for, and the one its last click added.
    pub(crate) curves: autocurve::Picked,
    pub(crate) dock: Dock,
    pub(crate) browser_tab: usize,
    /// This frame's clock reading, in seconds.
    now: f64,
    /// Browser folders the user has closed.
    pub(crate) browser_closed: Vec<&'static str>,
    /// Listings of the browser folders that are open.
    pub(crate) browser_listing: browser::Listing,
    prompt: Option<Prompt>,
    confirm: Option<Confirm>,
    /// The user already answered the unsaved-changes question for the next command.
    confirmed: bool,
    recovery: bool,
    last_autosave: f64,
    /// File ▸ Exit was chosen: close the window on the next frame.
    quit: bool,
    /// Record is armed (as the session had it when the frame began): notes played on the typing
    /// keyboard and on MIDI inputs are written into the playing pattern.
    recording: bool,
    /// The lead-in the transport was in when the frame began: playing, but counting in or waiting.
    lead: LeadIn,
    /// The note-recording pass as the last frame saw it: whether one ran, and where the playhead was.
    pass: (bool, f64),
    /// Notes held on the typing keyboard and on MIDI inputs: the note, its channel, the tick it
    /// went down and how hard (see [`LoopcraftApp::play`]).
    held: Vec<(u8, usize, f64, Option<f32>)>,
    /// A MIDI keyboard's sustain pedal is down, and the keys let go while it is, still sounding.
    pedal: bool,
    sustained: Vec<u8>,
    /// The channel a MIDI keyboard's pitch wheel bent, while it is off its middle.
    bent: Option<usize>,
    /// The shortcuts as the preferences have them, most modifiers first, and the preferences
    /// revision they were read at.
    bound: (Option<u64>, Vec<(egui::KeyboardShortcut, &'static str)>),
    recorder: Option<Box<dyn AudioRecorder>>,
    pub(crate) plugin_host: Option<Box<dyn PluginHost>>,
    /// Last frame's answer to "should the audio input be captured now?".
    capture_wanted: bool,
    /// The audio take being captured: the song position (in ticks) it started at.
    take: Option<f64>,
    /// The input beside the take: its level, monitoring, the round trip ([`recording`]).
    pub(crate) rec: recording::State,
    /// The take began while the song waited for input: its head is the wait.
    waited: bool,
    /// What the renderer last reported: transport, meters, scope and load, read once a frame.
    pub(crate) heard: Snapshot,
    /// The readings of the load well in the top bar ([`toolbar`]).
    pub(crate) load_meter: toolbar::LoadMeter,
    pub(crate) settings: settings::State,
    pub(crate) controllers: controllers::State,
    /// The render strip: what it has told of and what waits for the renders to end.
    pub(crate) jobs: jobs::State,
    /// Where the keyboard is among the painted controls (see [`focus`]).
    pub(crate) focus: focus::Focus,
}

impl LoopcraftApp {
    /// Show the last update's result once the native window begins drawing.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn show_update_outcome_on_start(&mut self) {
        self.updates.startup();
    }

    pub fn new(session: Session) -> Self {
        #[cfg(test)]
        rig::scratch_data();
        LoopcraftApp {
            #[cfg(not(target_arch = "wasm32"))]
            updates: Default::default(),
            session,
            drag: None,
            control: None,
            synthetic: Vec::new(),
            synthetic_modifiers: None,
            release_modifiers: false,
            shots: Vec::new(),
            widget_asks: Vec::new(),
            widgets: Vec::new(),
            last_widgets: Vec::new(),
            spare_ids: Vec::new(),
            clipped: Vec::new(),
            last_clipped: Vec::new(),
            unhinted: Vec::new(),
            last_unhinted: Vec::new(),
            reveal: None,
            picker: None,
            chrome: false,
            styled: false,
            fonts_ready: false,
            hint: String::new(),
            hint_shown: String::new(),
            status: String::new(),
            notice: String::new(),
            transport: Transport::default(),
            meters: Vec::new(),
            mixer: mixer::State::default(),
            gesture: 0,
            plugin_windows: Vec::new(),
            plugins_held: Held::default(),
            piano: piano::View::default(),
            playlist: playlist::View::default(),
            curves: autocurve::Picked::default(),
            dock: Dock {
                side_width: rack::WIDTH + 12.0,
                top_tab: Panel::Playlist,
                was_open: [false; 4],
                browser_w: t::BROWSER_W,
                order: Vec::new(),
                raise: None,
                bar: Rect::NOTHING,
                title_min: 0.0,
                title: Rect::NOTHING,
            },
            browser_tab: 0,
            now: 0.0,
            browser_closed: Vec::new(),
            browser_listing: browser::Listing::default(),
            prompt: None,
            confirm: None,
            confirmed: false,
            recovery: false,
            last_autosave: 0.0,
            quit: false,
            recording: false,
            lead: LeadIn::None,
            pass: (false, 0.0),
            held: Vec::new(),
            pedal: false,
            sustained: Vec::new(),
            bent: None,
            bound: (None, Vec::new()),
            recorder: None,
            plugin_host: None,
            capture_wanted: false,
            take: None,
            rec: recording::State::default(),
            waited: false,
            heard: Snapshot::default(),
            load_meter: toolbar::LoadMeter::default(),
            settings: settings::State::new(),
            controllers: controllers::State::default(),
            jobs: jobs::State::default(),
            focus: focus::Focus::default(),
        }
    }

    pub fn with_control(mut self, rx: Receiver<ControlRequest>) -> Self {
        self.control = Some(rx);
        self
    }

    /// For hosts that open the window without decorations: LoopCraft draws its own title bar.
    pub fn with_custom_chrome(mut self) -> Self {
        self.chrome = true;
        self
    }

    /// Offers to recover work left behind by a session that did not end cleanly, and keeps a
    /// recovery copy of this one. For hosts with a real user (not the snapshot harness).
    pub fn with_recovery(mut self) -> Self {
        self.recovery = true;
        if loopcraft_engine::autosave::recovery().is_some() {
            self.confirm = Some(Confirm::Recover);
        }
        self
    }

    pub fn with_file_picker(mut self, picker: FilePicker) -> Self {
        self.picker = Some(picker);
        self
    }

    /// For hosts that load installed plugins: their editors show from the plugins' windows.
    pub fn with_plugin_host(mut self, host: Box<dyn PluginHost>) -> Self {
        self.plugin_host = Some(host);
        self
    }

    /// For hosts with an audio input: Options ▸ Record audio input captures it into the playlist.
    pub fn with_audio_recorder(mut self, recorder: Box<dyn AudioRecorder>) -> Self {
        self.recorder = Some(recorder);
        self
    }

    /// For hosts with a real user and audio devices: the saved preferences apply from the start
    /// (theme and options here, the audio settings through `host`) and are kept on exit.
    pub fn with_audio_settings(mut self, host: Box<dyn AudioSettingsHost>) -> Self {
        self.session.apply_prefs(&loopcraft_engine::prefs::stored());
        self.settings.attach(host);
        self
    }

    /// For hosts with MIDI input ports: the ones switched on in the settings play the selected
    /// channel, as the typing keyboard does.
    pub fn with_midi_input(mut self, host: Box<dyn midi::MidiInputHost>) -> Self {
        self.settings.attach_midi(host);
        self
    }

    /// For hosts with MIDI output ports: the one chosen in the settings is sent the notes that
    /// play and the clock (Options ▸ Enable MIDI output, Enable MIDI master sync).
    pub fn with_midi_output(mut self, host: Box<dyn midi::MidiOutputHost>) -> Self {
        self.settings.attach_midi_output(host);
        self
    }

    /// Installs the app's fonts and active theme on `ctx` before the first pass so the first
    /// rendered frame draws the workspace immediately instead of presenting a blank frame.
    pub fn with_context(mut self, ctx: &egui::Context) -> Self {
        theme::install_fonts(ctx);
        theme::set(self.session.view.theme);
        theme::install(ctx);
        self.styled = true;
        self.fonts_ready = true;
        self
    }

    /// Ends the take and keeps what it captured in the playlist: the channels the input
    /// settings pick, moved earlier by the round trip ([`recording`]).
    fn end_take(&mut self) {
        let (Some(pos), Some(recorder)) = (self.take.take(), self.recorder.as_mut()) else { return };
        let (waited, stopped, saved) = (std::mem::take(&mut self.waited), recorder.stop(), loopcraft_engine::prefs::stored());
        let kept = stopped.and_then(|mut file| {
            let committed = file.read().and_then(|audio| {
                let audio = recording::chosen(audio, saved.input_channel as usize, saved.input_stereo, saved.mono_files);
                let (start, take) = self.take_plan(pos, audio.sample_rate, waited);
                self.session.commit_take(if waited { heard(audio) } else { audio }, start, &take)
            });
            match committed {
                Ok(_) => Ok(file.trouble().map(str::to_string)),
                // Kept it could not be for want of disk: what was recorded stays where it is.
                Err(loopcraft_engine::Error::Io(e)) if file.frames() > 0 => Err(format!("{e}. The take is kept as it was recorded, in {}", file.keep())),
                Err(e) => Err(e.to_string()),
            }
        });
        match kept {
            Ok(Some(trouble)) => self.status = format!("Audio recording: {trouble}"),
            Ok(None) if self.rec.clipped => self.status = "The input clipped during this take: turn it down and record the take again".into(),
            Ok(None) => self.status.clear(),
            Err(e) => self.status = format!("Audio recording: {e}"),
        }
    }

    /// The song moves: it plays, and is past any count-in or wait for input.
    fn rolling(&self) -> bool {
        self.transport.playing && self.lead == LeadIn::None
    }

    /// Audio recording: with Record armed and Options ▸ Record audio input on, capture runs for
    /// as long as the song plays, and the take lands where the song was when capture began,
    /// moved earlier by the round trip (the engine's `recording` module says what that leaves).
    /// A count-in is not captured; a wait for input is, as the input may be what ends it.
    fn record_audio(&mut self) {
        if self.session.record_audio && self.recorder.is_none() {
            self.exec("options.recordAudio", json!({"on": false}));
            self.status = "Recording audio needs an audio input: it is not available in this version of LoopCraft".into();
        }
        // A cancelled recording lets its take go, and its file with it.
        if std::mem::take(&mut self.session.live.cancelled)
            && let (Some(_), Some(recorder)) = (self.take.take(), self.recorder.as_mut())
        {
            let _ = recorder.stop();
        }
        self.follow_input();
        let waiting = self.lead == LeadIn::Input;
        if waiting && self.take.is_some() && self.rec.level > INPUT_THRESHOLD {
            self.session.with_renderer(|r| r.go());
        }
        let want = self.recording && self.session.record_audio && self.transport.playing && self.lead != LeadIn::Count;
        if want == std::mem::replace(&mut self.capture_wanted, want) {
            return;
        }
        if !want {
            self.end_take();
        } else if !self.session.song_mode {
            self.status = "Audio is recorded into the playlist: switch to song mode (L)".into();
        } else if self.recorder.is_some() {
            match self.start_capture() {
                // Read once the device is open: opening it takes a moment, and the song plays on.
                Ok(()) => {
                    let pos = self.session.with_renderer(|r| r.pos_ticks());
                    (self.take, self.waited) = (Some(pos), waiting);
                    (self.rec.started, self.rec.lap, self.rec.clipped) = (self.now, self.session.looped(pos), false);
                }
                Err(e) => self.status = format!("Audio recording did not start: {e}. Choose an input under Options > Audio settings"),
            }
        }
    }

    /// Synthetic input queued by the control channel (the headless harness feeds it itself).
    pub fn take_synthetic_input(&mut self) -> Vec<egui::Event> {
        let mut n = self.synthetic.iter().position(control::is_pointer).map_or(self.synthetic.len(), |i| i + 1);
        // A press straight after a release (no move between them) is the second click of a
        // double-click. egui times clicks by the frames they arrive in, so the second one comes
        // whole in the frame after the first's release: the two are one frame apart (a third of
        // a second is the most egui allows), where an event a frame would make it two.
        let button = |at: usize, down: bool| matches!(self.synthetic.get(at), Some(egui::Event::PointerButton { pressed, .. }) if *pressed == down);
        if self.release_modifiers && n > 0 && button(n - 1, true) && button(n, false) {
            n += 1;
        }
        let events: Vec<egui::Event> = self.synthetic.drain(..n).collect();
        // Modifier keys are part of the frame's input state, not of single events: hold the ones a
        // synthetic press carried until its release has been seen.
        let before = self.synthetic_modifiers;
        if std::mem::take(&mut self.release_modifiers) {
            self.synthetic_modifiers = None;
        }
        for e in &events {
            match e {
                egui::Event::PointerButton { pressed: true, modifiers, .. } => self.synthetic_modifiers = Some(*modifiers),
                egui::Event::PointerButton { pressed: false, .. } => self.release_modifiers = true,
                egui::Event::Key { modifiers, .. } | egui::Event::MouseWheel { modifiers, .. } => {
                    self.synthetic_modifiers = Some(*modifiers);
                    self.release_modifiers = true;
                }
                _ => {}
            }
        }
        // egui learns modifier state from its own event, which has to come before the press.
        if self.synthetic_modifiers != before || self.synthetic_modifiers.is_some() {
            let mut out = vec![egui::Event::ModifiersChanged(self.synthetic_modifiers.unwrap_or_default())];
            out.extend(events);
            return out;
        }
        events
    }

    /// Whether `key` is for the tool window `id`: it was pressed, the window is the one in front,
    /// and nothing with a better claim to the key is up (a field being typed in, an open menu, a
    /// prompt, a question, a picker, a drag out of the browser). The key is used up, so one press
    /// reaches one window. The four workspace windows are editors, not dialogs: floating or
    /// docked, they do not ask.
    fn keyed(&self, ctx: &egui::Context, id: egui::Id, key: egui::Key) -> bool {
        // Asked by every open window every frame: the key itself comes first.
        if !ctx.input(|i| i.key_pressed(key)) || self.prompt.is_some() || self.confirm.is_some() || self.drag.is_some() {
            return false;
        }
        if self.session.view.tools.picker.is_some() || ctx.egui_wants_keyboard_input() || egui::Popup::is_any_open(ctx) {
            return false;
        }
        // egui keeps its layers back to front, the closed ones too.
        let front =
            ctx.memory(|m| m.layer_ids().filter(|layer| layer.order == egui::Order::Middle && m.areas().is_visible(layer)).last().map(|layer| layer.id));
        front == Some(id) && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, key))
    }

    /// Escape closes the window in front: every window asks this of itself once it is shown.
    pub(crate) fn escaped(&self, ctx: &egui::Context, id: egui::Id) -> bool {
        self.keyed(ctx, id, egui::Key::Escape)
    }

    /// Enter is the primary button of the window in front, for the windows that have one.
    pub(crate) fn entered(&self, ctx: &egui::Context, id: egui::Id) -> bool {
        self.keyed(ctx, id, egui::Key::Enter)
    }

    pub(crate) fn register(&mut self, id: &str, rect: Rect) {
        let mut kept = self.spare_ids.pop().unwrap_or_default();
        kept.clear();
        kept.push_str(id);
        self.widgets.push((kept, rect));
    }

    /// Registers a control laid out by `ui`, which may have it scrolled out of sight: a click by
    /// id on such a one scrolls it into sight first (see [`control::Reveal`]). Only a scroll area
    /// can bring a control back: one that an editor's own view has cut off is as it always was.
    pub(crate) fn register_in(&mut self, ui: &egui::Ui, id: &str, rect: Rect) {
        self.register(id, rect);
        let shown = ui.clip_rect().contains(rect.center()) || !ui.stack().iter().any(|above| above.kind() == Some(egui::UiKind::ScrollArea));
        if !shown {
            self.clipped.push(self.widgets.len().saturating_sub(1));
        }
        if let Some(reveal) = self.reveal.as_mut().filter(|reveal| reveal.id == id) {
            // In sight and at rest (scrolling eases in): the click can go there.
            reveal.ready = shown && reveal.seen == Some(rect);
            reveal.seen = Some(rect);
            if !shown {
                ui.scroll_to_rect(rect, Some(egui::Align::Center));
            }
        }
    }

    /// Runs a command; an error lands in the hint bar instead of interrupting the user.
    pub(crate) fn exec(&mut self, id: &str, params: Value) -> Option<Value> {
        self.notice.clear();
        match self.session.execute(id, &params) {
            Ok(v) => {
                self.status.clear();
                // A plugin added by hand opens its editor. (A command from outside does not come
                // this way, and a channel made for a file is not asked to show its knobs.)
                let added = match id {
                    "channel.add" if params.get("sample").is_none() => v["id"].as_u64().map(|id| PluginTarget::Channel(id as u32)),
                    "mixer.addEffect" => {
                        let insert = params["insert"].as_u64().map_or(self.session.insert, |insert| insert as usize);
                        v["slot"].as_u64().map(|slot| PluginTarget::Effect(insert, slot as usize))
                    }
                    "plugin.addInstalled" => match (v["id"].as_u64(), v["insert"].as_u64(), v["slot"].as_u64()) {
                        (Some(id), ..) => Some(PluginTarget::Channel(id as u32)),
                        (None, Some(insert), Some(slot)) => Some(PluginTarget::Effect(insert as usize, slot as usize)),
                        _ => None,
                    },
                    _ => None,
                };
                if let Some(target) = added {
                    self.open_plugin(target);
                }
                Some(v)
            }
            Err(e) => {
                self.status = e.to_string();
                None
            }
        }
    }

    /// The snap grid in ticks: `auto` is the calling editor's own grid.
    pub(crate) fn snap_grid(&self, auto: u32, bar: u32) -> u32 {
        snap_cell(self.session.view.snap, auto, self.session.project.beat_ticks(), bar)
    }

    /// Undo-merge key for the drag in progress.
    pub(crate) fn drag_key(&self, what: &str) -> String {
        format!("{what}#{}", self.gesture)
    }

    /// Menu-style invocation: commands that need a path ask the host's file dialog first.
    pub fn invoke(&mut self, id: &str) {
        self.invoke_with(id, json!({}));
    }

    /// [`Self::invoke`] with parameters (an object) that are known already: a path among them is
    /// not asked for.
    pub(crate) fn invoke_with(&mut self, id: &str, mut params: Value) {
        // Anything that throws the open project away asks first when there is unsaved work.
        // (Every demo song and starter template has a command of its own under these two ids.)
        let discards = matches!(id, "file.new" | "file.open" | "file.revert" | "file.exit" | "file.recent" | "file.restoreBackup")
            || id.starts_with("file.newFromTemplate")
            || id.starts_with("file.openDemo")
            || (id == "file.importMidi" && params["mode"] == "newProject");
        // So does anything that would leave a render in the background behind.
        if discards && self.session.jobs.busy() {
            self.confirm = Some(Confirm::Jobs(id.to_string(), params));
            return;
        }
        if discards {
            // A take in progress belongs to the project that is about to go.
            self.end_take();
        }
        if discards && self.session.dirty && !std::mem::take(&mut self.confirmed) {
            self.confirm = Some(Confirm::Unsaved(id.to_string(), params));
            return;
        }
        // In the windows layout a window key shows a hidden window, brings a covered one to the
        // front, and hides the one in front.
        if let Some(panel) = Panel::of_command(id).filter(|_| self.session.view.layout == Layout::Windows) {
            let covered = *self.panel_open(panel) && self.dock.order.last() != Some(&panel);
            if covered || self.win_frame(panel).minimised && *self.panel_open(panel) {
                (self.dock.raise, self.win_frame(panel).minimised) = (Some(panel), false);
                self.dock.bring_forward(panel);
                return;
            }
        }
        // Renaming asks for the name first.
        if id == "view.tempoTapper" {
            // The tap is timed here, where the clock is.
            self.exec(id, json!({"seconds": self.now}));
            return;
        }
        if id == "options.project" {
            let title = self.session.project.title.clone();
            self.ask("Project title", &title, "options.project", json!({}));
            return;
        }
        if id == "pattern.timeSignature" {
            let project = &self.session.project;
            let signature = format!("{}/{}", project.beats_per_bar, project.beat_unit);
            self.ask("Time signature", &signature, "pattern.timeSignature", json!({}));
            return;
        }
        if id == "file.saveAsTemplate" {
            self.ask("Template name", "", "file.saveAsTemplate", json!({}));
            return;
        }
        if id == "pattern.set" {
            let pattern = self.session.pattern;
            let name = self.session.project.patterns.get(pattern).map_or(String::new(), |p| p.name.clone());
            self.ask("Rename pattern", &name, "pattern.set", json!({"pattern": pattern}));
            return;
        }
        // Rendering asks how first: the export dialog picks the path once the options are set.
        if export::open(self, id) {
            return;
        }
        // A bounce asked for by hand renders in the background: the render strip shows it.
        if matches!(id, "pattern.quickRender" | "pattern.render" | "pattern.renderAndReplace" | "playlist.consolidate") {
            params["background"] = json!(true);
        }
        let dialog = match id {
            "file.open" => Some(FileDialog::Open),
            "file.saveAs" => Some(FileDialog::Save),
            "file.save" if self.session.path.is_none() => Some(FileDialog::Save),
            "file.importSample" => Some(FileDialog::ImportAudio),
            "file.importMidi" => Some(FileDialog::ImportMidi),
            "file.exportZip" => Some(FileDialog::ExportZip),
            "file.openZip" => Some(FileDialog::OpenZip),
            _ => None,
        };
        if let Some(dialog) = dialog.filter(|_| params.get("path").is_none()) {
            let Some(path) = self.pick(dialog) else { return };
            params["path"] = json!(path);
        }
        // A MIDI file is imported in more than one way: its dialog asks how, and runs this again with the answer.
        if let ("file.importMidi", None, Some(path)) = (id, params.get("mode"), params["path"].as_str()) {
            return midiimport::open(self, path);
        }
        // Clipboard commands act on the piano roll's selection (every note when nothing is selected).
        let on_selection = matches!(id, "edit.copy" | "edit.cut" | "note.duplicate");
        if on_selection && !self.piano.selected.is_empty() {
            params["indexes"] = json!(self.piano.selected);
        }
        // The playlist's selection is kept here too.
        if id == "playlist.zoomSelection" {
            params["clips"] = json!(self.playlist.selected);
        }
        // These go by the snap setting, which is kept here.
        if matches!(id, "record.rest" | "tools.dumpScoreLog") {
            params["grid"] = json!(self.snap_grid(STEP, self.session.project.bar_ticks()));
        }
        let result = self.exec(id, params);
        match id {
            "file.exit" => self.quit = true,
            "edit.cut" => self.piano.selected.clear(),
            "tools.lastTweaked" => {
                let label = result.as_ref().and_then(|tweak| tweak["label"].as_str());
                self.notice = label.map_or("Nothing has been tweaked yet".into(), |l| {
                    format!("Last tweaked: {l} (right-click a control to automate it or link a controller)")
                });
            }
            "edit.paste" | "note.duplicate" => {
                if let Some(result) = result.as_ref().filter(|r| r["indexes"].is_array()) {
                    self.piano.select(piano::indexes_of(result), &self.session.project);
                }
            }
            _ => {}
        }
    }

    /// Opens the one-line prompt; on Enter `command` runs with `params` plus the typed `name`.
    pub(crate) fn ask(&mut self, title: &str, text: &str, command: &'static str, params: Value) {
        self.prompt = Some(Prompt { title: title.to_string(), text: text.to_string(), command, params, focused: false });
    }

    /// Whether `preset.save` with these parameters would replace a preset the user has.
    fn replaces_preset(&self, p: &Value) -> bool {
        let (project, session) = (&self.session.project, &self.session);
        let at = |key: &str, selected: usize| p[key].as_u64().map_or(selected, |i| i as usize);
        let plugin = if p.get("slot").is_some() {
            project.mixer.get(at("insert", session.insert)).and_then(|track| track.effects.get(at("slot", 0))).map(|fx| &fx.plugin)
        } else {
            project.channels.get(at("channel", session.channel)).map(|channel| &channel.plugin)
        };
        plugin.zip(p["name"].as_str()).is_some_and(|(plugin, name)| loopcraft_engine::userpresets::find(plugin.kind, name).is_some())
    }

    fn show_prompt(&mut self, ctx: &egui::Context) {
        let Some(mut prompt) = self.prompt.take() else { return };
        self.focus.dialog(egui::Id::new("prompt"));
        let mut done = None;
        egui::Window::new(prompt.title.clone()).collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER, [0.0, -60.0]).show(ctx, |ui| {
            ui.add_space(6.0);
            let mut shown = egui::TextEdit::singleline(&mut prompt.text).desired_width(260.0).margin(egui::vec2(8.0, 6.0)).show(ui);
            let edit = shown.response;
            self.register("prompt.text", edit.rect);
            if !prompt.focused {
                // The text comes selected, so that typing replaces it.
                edit.request_focus();
                let all = egui::text::CCursorRange::two(egui::text::CCursor::new(0), egui::text::CCursor::new(prompt.text.chars().count()));
                shown.state.cursor.set_char_range(Some(all));
                shown.state.store(ui.ctx(), edit.id);
                prompt.focused = true;
            }
            ui.add_space(6.0);
            // Used up here: the answer to the prompt is not also the answer to a question it raises.
            let (enter, escape) = ui.input_mut(|i| [egui::Key::Enter, egui::Key::Escape].map(|key| i.consume_key(egui::Modifiers::NONE, key)).into());
            ui.horizontal(|ui| {
                ui.add_space(6.0);
                let ok = ui.button("   OK   ");
                self.register("prompt.ok", ok.rect);
                let cancel = ui.button(" Cancel ");
                self.register("prompt.cancel", cancel.rect);
                if ok.clicked() || enter {
                    done = Some(true);
                } else if cancel.clicked() || escape {
                    done = Some(false);
                }
            });
            ui.add_space(6.0);
        });
        match done {
            Some(true) => {
                prompt.params["name"] = json!(prompt.text.trim());
                // Saving over a preset of one's own is asked about first.
                if prompt.command == "preset.save" && self.replaces_preset(&prompt.params) {
                    self.confirm = Some(Confirm::Replace(prompt.params));
                } else {
                    self.exec(prompt.command, prompt.params);
                }
            }
            Some(false) => {}
            None => self.prompt = Some(prompt),
        }
    }

    /// The questions LoopCraft ever interrupts with: unsaved changes before they are lost, renders
    /// still running, work left behind by a session that ended badly, and a preset about to be saved over.
    fn show_confirm(&mut self, ctx: &egui::Context) {
        let Some(confirm) = self.confirm.take() else { return };
        self.focus.dialog(egui::Id::new("confirm"));
        let (title, text, buttons): (&str, String, &[&str]) = match &confirm {
            Confirm::Unsaved(..) => ("Unsaved changes", "This project has changes that are not saved.".into(), &["Save", "Don't save", "Cancel"]),
            Confirm::Replace(params) => {
                ("Replace preset?", format!("You already have a preset called \"{}\".", params["name"].as_str().unwrap_or_default()), &["Replace", "Cancel"])
            }
            Confirm::Jobs(..) => ("Still rendering", "A render is still running in the background.".into(), &["Wait", "Cancel job", "Keep working"]),
            Confirm::Recover => {
                ("Recover your work?", "LoopCraft did not close cleanly last time. The work that was not saved has been kept.".into(), &["Recover", "Discard"])
            }
        };
        let mut picked = None;
        egui::Window::new(title).collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER, [0.0, -40.0]).show(ctx, |ui| {
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.add_space(10.0);
                ui.label(text);
                ui.add_space(10.0);
            });
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.add_space(10.0);
                for (i, label) in buttons.iter().enumerate() {
                    let button = ui.button(format!("  {label}  "));
                    // The padding is for the eye: a screen reader hears the word.
                    widgets::access(self, ui, button.id, |node| node.set_label(*label));
                    self.register(&format!("confirm.{}", label.to_lowercase().replace([' ', '\''], "")), button.rect);
                    if button.clicked() {
                        picked = Some(i);
                    }
                }
            });
            ui.add_space(8.0);
        });
        let pressed = |key| ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, key));
        if picked.is_none() && pressed(egui::Key::Enter) {
            picked = Some(0);
        } else if picked.is_none() && pressed(egui::Key::Escape) {
            picked = buttons.iter().position(|label| matches!(*label, "Cancel" | "Keep working"));
        }
        match (confirm, picked) {
            (confirm, None) => self.confirm = Some(confirm),
            (Confirm::Unsaved(then, params), Some(0)) => {
                self.invoke("file.save");
                // A cancelled save dialog or a failed save leaves the project dirty: stay put.
                if !self.session.dirty {
                    self.invoke_with(&then, params);
                }
            }
            (Confirm::Unsaved(then, params), Some(1)) => {
                self.confirmed = true;
                self.invoke_with(&then, params);
            }
            (Confirm::Replace(params), Some(0)) => {
                self.exec("preset.save", params);
            }
            (Confirm::Recover, Some(0)) => {
                self.exec("file.recover", json!({}));
            }
            (Confirm::Recover, Some(_)) => {
                self.exec("file.discardRecovery", json!({}));
            }
            // The command runs once the renders have ended (`jobs::show` sees to it), or now without them.
            (Confirm::Jobs(then, params), Some(0)) => self.jobs.after = Some((then, params)),
            (Confirm::Jobs(then, params), Some(1)) => {
                let _ = self.session.cancel_jobs(None);
                self.invoke_with(&then, params);
            }
            (Confirm::Unsaved(..) | Confirm::Replace(_) | Confirm::Jobs(..), Some(_)) => {}
        }
    }

    /// Keeps the recovery copy fresh while there is unsaved work.
    fn autosave(&mut self, ctx: &egui::Context) {
        let every = self.settings.autosave_secs;
        let now = ctx.input(|i| i.time);
        if now - self.last_autosave >= every {
            self.last_autosave = now;
            if let Err(e) = self.session.autosave() {
                self.status = e.to_string();
            }
        }
        if self.session.dirty {
            ctx.request_repaint_after(std::time::Duration::from_secs_f64(every));
        }
    }

    fn show_about(&mut self, ctx: &egui::Context) {
        let mut open = self.session.view.about;
        if !open {
            return;
        }
        let id = egui::Id::new("about");
        egui::Window::new("About LoopCraft").id(id).open(&mut open).collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(
            ctx,
            |ui| {
                ui.add_space(8.0);
                ui.vertical_centered(|ui| {
                    ui.label(egui::RichText::new("LoopCraft").font(t::display(26.0)).color(t::ACCENT()));
                    ui.label(format!("Version {}", env!("CARGO_PKG_VERSION")));
                    ui.add_space(6.0);
                    ui.label("Beats, patterns and songs. Free and open source,");
                    ui.label("written from scratch in Rust by the ArtCraft team and community.");
                    ui.add_space(8.0);
                    for (id, label, url) in LINKS {
                        let link = ui.link(*label);
                        self.register(&format!("about.{id}"), link.rect);
                        if link.clicked() {
                            ui.ctx().open_url(egui::OpenUrl::new_tab(*url));
                        }
                    }
                    ui.add_space(8.0);
                    ui.label(egui::RichText::new("MIT OR Apache-2.0. The lettering is Roboto Condensed (SIL OFL 1.1).").color(t::TEXT_DIM()).small());
                    ui.add_space(8.0);
                    // What a bug report needs: the version, the system, the audio engine and the size of the project.
                    let (button, _) = ui.allocate_exact_size(vec2(150.0, 24.0), Sense::hover());
                    let hint = "Copies the version, the system and the state of the audio engine, for a bug report";
                    if widgets::text_button(self, ui, "about.diagnostics", button, "Copy diagnostics", false, hint)
                        && let Some(report) = self.exec("help.diagnostics", json!({}))
                    {
                        ui.ctx().copy_text(serde_json::to_string_pretty(&report).unwrap_or_default());
                        self.notice = "Diagnostics copied".into();
                    }
                });
                ui.add_space(8.0);
            },
        );
        self.session.view.about = open && !self.escaped(ctx, id);
    }

    /// Files dropped on the window: packages open, and the rest does what it does out of the
    /// browser (a project opens, a MIDI file is imported, a SoundFont gets its player, audio a sampler).
    fn dropped_files(&mut self, ctx: &egui::Context) {
        let paths: Vec<String> = ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_string_lossy().into_owned()).filter(|p| !p.is_empty()).collect());
        for path in paths {
            let file = std::path::Path::new(&path);
            if file.extension().and_then(|e| e.to_str()).is_some_and(|ext| ext.eq_ignore_ascii_case("zip")) {
                self.exec("file.openZip", json!({"path": path}));
            } else {
                self.open_file(&path, loopcraft_engine::library::kind_of(file));
            }
        }
    }

    /// Starts a drag out of the browser.
    pub(crate) fn start_drag(&mut self, payload: DragPayload, label: &str) {
        self.drag = Some(Drag { payload, label: label.to_string(), drop: None });
    }

    /// A panel under a drag out of the browser says what letting go there would do. Returns whether
    /// that is anything, for the panel to mark the place.
    pub(crate) fn offer_drop(&mut self, offer: impl FnOnce(&DragPayload) -> Option<(&'static str, Value)>) -> bool {
        let Some(drag) = &mut self.drag else { return false };
        drag.drop = offer(&drag.payload);
        drag.drop.is_some()
    }

    /// The drag out of the browser, once the panels have made their offers: its lettering follows
    /// the pointer, letting go runs the offer and Esc lets it fall. The mixer makes no offer of
    /// its own: an effect goes to the track whose controls are under the pointer.
    fn finish_drag(&mut self, ctx: &egui::Context) {
        let Some(mut drag) = self.drag.take() else { return };
        let (pos, down, cancel) = ctx.input(|i| (i.pointer.latest_pos(), i.pointer.primary_down(), i.key_pressed(egui::Key::Escape)));
        let Some(pos) = pos.filter(|_| !cancel) else { return };
        let p = ctx.layer_painter(egui::LayerId::new(egui::Order::Tooltip, egui::Id::new("drag")));
        let mut drop = drag.drop.take();
        if drop.is_none() {
            let strips = self.widgets.iter().filter_map(|(id, rect)| Some((id.strip_prefix("mixer.")?.split('.').next()?.parse::<usize>().ok()?, *rect)));
            let strip = strips.fold(std::collections::BTreeMap::new(), |mut all, (i, rect)| {
                all.entry(i).and_modify(|strip: &mut Rect| *strip = strip.union(rect)).or_insert(rect);
                all
            });
            if let Some((insert, rect)) = strip.into_iter().find(|(_, rect)| rect.contains(pos)) {
                drop = drag.payload.on_mixer(insert);
                if drop.is_some() {
                    p.rect_stroke(rect, 3.0, egui::Stroke::new(1.5, t::ACCENT()), egui::StrokeKind::Inside);
                }
            }
        }
        if !down {
            if let Some((command, params)) = drop {
                self.exec(command, params);
            }
            return;
        }
        ctx.set_cursor_icon(if drop.is_some() { egui::CursorIcon::Copy } else { egui::CursorIcon::NoDrop });
        let galley = p.layout_no_wrap(drag.label.clone(), t::font(12.0), t::TEXT());
        let tag = Rect::from_min_size(pos + vec2(14.0, 12.0), galley.size() + vec2(14.0, 8.0));
        p.rect_filled(tag, 3.0, t::WINDOW_TITLE());
        p.rect_stroke(tag, 3.0, t::line(if drop.is_some() { t::ACCENT() } else { t::BORDER() }), egui::StrokeKind::Inside);
        p.galley(tag.min + vec2(7.0, 4.0), galley, t::TEXT());
        self.drag = Some(drag);
    }

    pub(crate) fn open_plugin(&mut self, target: PluginTarget) {
        if !self.plugin_windows.contains(&target) {
            self.plugin_windows.push(target);
        }
    }

    fn shortcuts(&mut self, ctx: &egui::Context) {
        // A text field keeps every key but the ones with Ctrl; a focused control keeps the bare
        // keys, which press and adjust it (the rule is `focus`'s).
        let (typing, focused) = (ctx.text_edit_focused(), ctx.egui_wants_keyboard_input());
        let revision = prefs::revision();
        if self.bound.0 != Some(revision) {
            let mut bound: Vec<_> = COMMANDS.iter().filter_map(|c| Some((control::parse_shortcut(&prefs::shortcut_of(c.id))?, c.id))).collect();
            // Most modifiers first: Ctrl+Shift+Z must win over Ctrl+Z.
            bound.sort_by_key(|(s, _)| std::cmp::Reverse(u8::from(s.modifiers.shift) + u8::from(s.modifiers.alt) + u8::from(s.modifiers.command)));
            self.bound = (Some(revision), bound);
        }
        // Lent out while the commands run: they borrow the whole app.
        let bound = std::mem::take(&mut self.bound.1);
        for &(shortcut, id) in &bound {
            // Over the playlist, cut, copy, paste and duplicate are the playlist's; over the audio editor, its own.
            if self.playlist.claims(ctx, id) || audioedit::claims(ctx, id) {
                continue;
            }
            // (A canvas has nothing for Space to press: there it plays, as it does with nothing focused.)
            let own = focused && !focus::passes(&shortcut) && !(self.focus.on_canvas() && shortcut.logical_key == egui::Key::Space);
            let kept = if typing { !shortcut.modifiers.command } else { own };
            if kept || !ctx.input_mut(|i| i.consume_shortcut(&shortcut)) {
                continue;
            }
            self.invoke(id);
        }
        self.bound.1 = bound;
    }

    /// One event of the note-recording pass (the engine's `recopts` module): everything a take
    /// records is one undo step.
    fn record(&mut self, mut event: Value) {
        event["drag"] = json!("take");
        self.exec("record.pass", event);
    }

    /// Follows the pass of note recording over the playing pattern, so the session knows where
    /// it begins, wraps and ends: what Blend and Loop record make of that is its business. A
    /// playhead that went back is taken for a wrap.
    fn record_pass(&mut self) {
        let (tick, on) = (self.transport.tick, self.recording && self.rolling() && !self.session.song_mode);
        let (was, last) = std::mem::replace(&mut self.pass, (on, tick));
        self.record(match (was, on) {
            (false, true) => json!({"from": tick}),
            (true, true) if tick < last => json!({"to": self.session.project.pattern_len(self.session.pattern), "from": 0}),
            (true, false) => json!({"to": last}),
            _ => return,
        });
    }

    /// A key of the typing keyboard or of a MIDI keyboard going down (`on`) or coming up, on the
    /// selected channel. While a MIDI keyboard's sustain pedal is down a key let go keeps sounding
    /// (and recording) until the pedal lifts ([`Self::pedal`]); struck again, it ends and starts
    /// over. `vel` (0–1) is how hard the key was struck; keys with no touch leave it to the engine.
    fn play(&mut self, note: u8, on: bool, vel: Option<f32>) {
        let sustained = self.sustained.iter().position(|key| *key == note).map(|at| self.sustained.swap_remove(at));
        if on && sustained.is_some() {
            self.sound(note, false, None);
        } else if !on && self.pedal && self.held.iter().any(|held| held.0 == note) {
            self.sustained.push(note);
            return;
        }
        self.sound(note, on, vel);
    }

    /// The sustain pedal went down, or came up and ended the keys it held.
    fn pedal(&mut self, down: bool) {
        self.pedal = down;
        if !down {
            for key in std::mem::take(&mut self.sustained) {
                self.sound(key, false, None);
            }
        }
    }

    /// A key going down or up as [`Self::play`] has it, the pedal aside. With Record armed and a
    /// pattern playing, what is played is written into that pattern, snapped to the grid; what
    /// else a key does while recording (starting a song that waits for input, step edit) is the
    /// engine's `record.key`.
    fn sound(&mut self, note: u8, on: bool, vel: Option<f32>) {
        let (tick, rolling, now) = (self.transport.tick, self.rolling(), self.now);
        let grid = self.snap_grid(STEP, self.session.project.bar_ticks());
        let key = |channel: usize| json!({"channel": channel, "key": note, "on": on, "vel": vel, "seconds": now, "grid": grid});
        match (on, self.held.iter().position(|h| h.0 == note)) {
            (true, None) => {
                let channel = self.session.channel;
                self.exec("record.key", key(channel));
                self.held.push((note, channel, tick, vel));
            }
            (false, Some(at)) => {
                let (note, channel, start, vel) = self.held.remove(at);
                self.exec("record.key", key(channel));
                if self.recording && rolling {
                    if self.session.song_mode {
                        self.status = "Recording writes into a pattern: switch to pattern mode (L)".into();
                        return;
                    }
                    // A note held across the loop point ends at the pattern's end.
                    let end = if tick < start { f64::from(self.session.project.pattern_len(self.session.pattern)) } else { tick };
                    let begin = snap(start as f32 + grid as f32 / 2.0, grid);
                    let len = (snap((end - start) as f32 + grid as f32 / 2.0, grid)).max(grid);
                    self.record(json!({"channel": channel, "start": begin, "key": note, "len": len, "vel": vel}));
                }
            }
            _ => {}
        }
    }

    /// Notes from the MIDI inputs play and record as the typing keyboard's do, at their own
    /// velocity through their port's curve (Settings ▸ MIDI), whether or not the typing keyboard
    /// is on. The sustain pedal holds keys let go, the pitch wheel bends the selected channel and
    /// key pressure goes to its hosted instrument. Controllers move what they are linked to; an
    /// external clock moves the transport.
    fn midi_input(&mut self) {
        // The wheel bends the selected channel: one bent before goes back to its middle.
        if let Some(old) = self.bent.filter(|old| *old != self.session.channel) {
            self.bent = None;
            self.exec("channel.bend", json!({"channel": old, "amount": 0}));
        }
        // shortcut: notes are taken once a frame, so they sound up to a frame late; hand them to
        // the renderer from the MIDI thread when that is too loose.
        let (mut moved, mut pressed, mut bend) = (Vec::<midi::MidiControl>::new(), Vec::<(Option<u8>, f32)>::new(), None);
        for (port, event) in self.settings.midi_events() {
            match event {
                midi::MidiEvent::Note(note) if perform::midi(self, note) => {}
                midi::MidiEvent::Note(note) => {
                    let vel = prefs::velocity_of(&port).apply(note.vel);
                    self.play(note.key, vel > 0, Some(f32::from(vel) / 127.0));
                }
                midi::MidiEvent::Control(control) => match control.pedal() {
                    Some(down) => self.pedal(down),
                    // A sweep is many messages: only where each controller stands by now is acted on.
                    None => {
                        bend = control.bend().or(bend);
                        moved.retain(|m| (m.channel, m.cc) != (control.channel, control.cc));
                        moved.push(control);
                    }
                },
                midi::MidiEvent::Pressure { key, value, .. } => {
                    pressed.retain(|p| p.0 != key);
                    pressed.push((key, value));
                }
                midi::MidiEvent::Sync { message, micros } => controllers::clocked(self, message, micros),
            }
        }
        if let Some(amount) = bend {
            let channel = self.session.channel;
            self.bent = (amount != 0.0).then_some(channel);
            self.exec("channel.bend", json!({"channel": channel, "amount": amount, "drag": "wheel"}));
        }
        for (key, amount) in pressed {
            self.exec("channel.pressure", json!({"channel": self.session.channel, "key": key, "amount": amount, "drag": "pressure"}));
        }
        controllers::moved(self, &moved);
    }

    /// What the keyboards do this frame. A shortcut cell that is waiting for its combination
    /// takes the computer keyboard whole.
    fn keyboards(&mut self, ctx: &egui::Context) {
        if !settings::capture(self, ctx) {
            self.shortcuts(ctx);
            focus::keys(self, ctx);
            self.typing_keyboard(ctx);
        }
        self.midi_input();
        if let Some(host) = self.plugin_host.as_mut() {
            host.idle();
        }
    }

    /// The computer keyboard as a two-octave piano for the selected channel: Z S X D C… from C5,
    /// Q 2 W 3 E… from C6 (see [`Self::play`]).
    fn typing_keyboard(&mut self, ctx: &egui::Context) {
        use egui::Key as K;
        const KEYS: [(K, u8); 25] = [
            (K::Z, 0),
            (K::S, 1),
            (K::X, 2),
            (K::D, 3),
            (K::C, 4),
            (K::V, 5),
            (K::G, 6),
            (K::B, 7),
            (K::H, 8),
            (K::N, 9),
            (K::J, 10),
            (K::M, 11),
            (K::Q, 12),
            (K::Num2, 13),
            (K::W, 14),
            (K::Num3, 15),
            (K::E, 16),
            (K::R, 17),
            (K::Num5, 18),
            (K::T, 19),
            (K::Num6, 20),
            (K::Y, 21),
            (K::Num7, 22),
            (K::U, 23),
            (K::I, 24),
        ];
        if !self.session.typing_keyboard || ctx.text_edit_focused() {
            return;
        }
        let events: Vec<(K, bool)> = ctx.input(|i| {
            i.events
                .iter()
                .filter_map(|e| match e {
                    egui::Event::Key { key, pressed, repeat: false, modifiers, .. } if !modifiers.any() => Some((*key, *pressed)),
                    _ => None,
                })
                .collect()
        });
        for (key, pressed) in events {
            if let Some((_, offset)) = KEYS.iter().find(|(k, _)| *k == key) {
                self.play(loopcraft_project::ROOT_KEY + offset, pressed, None);
            }
        }
    }

    fn begin_frame(&mut self, ctx: &egui::Context) {
        self.now = ctx.input(|i| i.time);
        self.focus.begin(ctx);
        let wanted = self.session.view.theme;
        if !self.styled || wanted != theme::current() {
            if !self.styled {
                theme::install_fonts(ctx);
            }
            theme::set(wanted);
            theme::install(ctx);
            self.styled = true;
        }
        self.spare_ids.extend(self.last_widgets.drain(..).map(|(id, _)| id));
        std::mem::swap(&mut self.last_widgets, &mut self.widgets);
        self.last_clipped.clear();
        std::mem::swap(&mut self.last_clipped, &mut self.clipped);
        self.last_unhinted.clear();
        std::mem::swap(&mut self.last_unhinted, &mut self.unhinted);
        self.hint_shown = std::mem::take(&mut self.hint);
        // The spectra are asked for by the analyser editors that are open (`plugin::spectrum`).
        let windows = &self.plugin_windows;
        self.heard.spectra.retain(|(insert, slot, _)| windows.contains(&PluginTarget::Effect(*insert, *slot)));
        let record = self.session.with_renderer(|r| {
            r.snapshot(&mut self.heard);
            r.take_record()
        });
        // The song passed a record marker: recording starts there.
        if record && !self.session.live.armed {
            self.exec("transport.record", json!({"on": true}));
        }
        let playing = self.heard.playing;
        self.transport = Transport { playing, tick: self.heard.tick };
        (self.lead, self.recording) = (self.heard.lead, self.session.live.armed);
        self.meters.resize(self.heard.peaks.len(), [0.0; 2]);
        // The meters fall back slowly, unless motion is reduced: then they show the level as it is.
        let fall = if t::eases() { 0.86 } else { 0.0 };
        for (m, p) in self.meters.iter_mut().zip(&self.heard.peaks) {
            for (m, p) in m.iter_mut().zip(p) {
                *m = if playing { p.max(*m * fall) } else { *m * fall };
            }
        }
        self.mixer.hold(&self.meters);
        if playing || self.meters.iter().flatten().any(|m| *m > 1e-3) {
            ctx.request_repaint();
        }
    }

    /// A command in the main menu (`menu.<command id>`). A switch that is on shows it, and Last
    /// tweaked names the parameter. Returns whether it was chosen.
    fn menu_command(&mut self, ui: &mut egui::Ui, c: &'static loopcraft_engine::Command, label: &str) -> bool {
        let session = &self.session;
        let checked = session.checked(c.id).or_else(|| session.controllers.checked(c.id)).or_else(|| loopcraft_engine::workspace::checked(c.id));
        let tweaked = session.controllers.last_tweaked.as_ref().filter(|_| c.id == "tools.lastTweaked").map(|tweak| format!("{label}: {}", tweak.label));
        let (shortcut, mark) = (prefs::shortcut_of(c.id), checked.map_or(widgets::Mark::None, widgets::Mark::Tick));
        let row = widgets::MenuRow::new(tweaked.as_deref().unwrap_or(label)).shortcut(&shortcut).mark(mark);
        widgets::menu_entry(self, ui, "menu", c.id, label, row, true)
    }

    /// File ▸ Recent (`menu.file.sub.recent`): the projects last opened or saved, newest first
    /// (`menu.file.recent.<n>`), one whose file is gone dimmed, and Clear list
    /// (`menu.file.recent.clear`). Returns what `file.recent` is to be run with for the entry
    /// chosen, and whether that opens a project.
    fn recent_menu(&mut self, ui: &mut egui::Ui) -> Option<(Value, bool)> {
        let mut chosen = None;
        let entry = widgets::sub_menu(ui, "Recent", |ui| {
            let recent = prefs::recent_projects();
            for (n, path) in recent.iter().enumerate() {
                let (file, there) = (std::path::Path::new(path), std::path::Path::new(path).is_file());
                let name = file.file_name().map_or(path.as_str().into(), |name| name.to_string_lossy());
                let folder = file.parent().map_or_else(Default::default, |folder| folder.to_string_lossy());
                let mut label = egui::text::LayoutJob::default();
                let lettering = |color| egui::TextFormat { font_id: t::font(13.0), color, ..Default::default() };
                label.append(&name, 0.0, lettering(if there { t::TEXT() } else { t::TEXT_DIM() }));
                label.append(if there { folder.as_ref() } else { "no longer there" }, 12.0, lettering(t::TEXT_DIM()));
                if widgets::menu_entry(self, ui, "menu.file.recent", &n.to_string(), &name, widgets::MenuRow::new(label), true) {
                    chosen = Some((json!({"index": n}), there));
                }
            }
            if !recent.is_empty() {
                ui.separator();
            }
            let clear = if recent.is_empty() { "No recent projects" } else { "Clear list" };
            if widgets::menu_item(self, ui, "menu.file.recent", "clear", clear, !recent.is_empty()) {
                chosen = Some((json!({"clear": true}), false));
            }
        });
        widgets::submenu(self, ui, "menu.file.sub.recent", "Recent", &entry);
        chosen
    }

    /// The main menu: each bar entry is `menu.<name>`, a command in it `menu.<command id>`, a
    /// submenu `menu.<name>.sub.<submenu>`, an instrument of the Add menu `menu.add.<kind>` and a
    /// link of the Help menu `menu.<link id>`.
    fn menus(&mut self, ui: &mut egui::Ui) {
        let mut chosen: Option<&'static str> = None;
        let mut add_kind: Option<PluginKind> = None;
        let mut recent = None;
        egui::MenuBar::new().ui(ui, |ui| {
            for (top, id) in MENUS {
                let bar = ui.menu_button(egui::RichText::new(top).font(t::font(t::BODY)), |ui| {
                    let mut subs: Vec<&str> = Vec::new();
                    for c in COMMANDS.iter() {
                        let Some(rest) = c.menu.strip_prefix(top).and_then(|r| r.strip_prefix('/')) else { continue };
                        match rest.split_once('/') {
                            None => {
                                if self.menu_command(ui, c, rest) {
                                    chosen = Some(c.id);
                                }
                                // What was open before sits right under Open.
                                if c.id == "file.open" {
                                    recent = self.recent_menu(ui).or(recent.take());
                                }
                            }
                            Some((sub, _)) if !subs.contains(&sub) => {
                                subs.push(sub);
                                let entry = widgets::sub_menu(ui, sub, |ui| {
                                    for c in COMMANDS.iter() {
                                        if let Some(leaf) = c
                                            .menu
                                            .strip_prefix(top)
                                            .and_then(|r| r.strip_prefix('/'))
                                            .and_then(|r| r.strip_prefix(sub))
                                            .and_then(|r| r.strip_prefix('/'))
                                            && self.menu_command(ui, c, leaf)
                                        {
                                            chosen = Some(c.id);
                                        }
                                    }
                                    if (top, sub) == ("Tools", "Scripts") {
                                        scripts::menu(self, ui);
                                    }
                                });
                                widgets::submenu(self, ui, &format!("{id}.sub.{}", widgets::menu_id(sub)), sub, &entry);
                            }
                            Some(_) => {}
                        }
                    }
                    if top == "Add" {
                        // The picker is in the View menu too: one command, two places.
                        if let Some(c) = COMMANDS.iter().find(|c| c.id == "view.pluginPicker")
                            && self.menu_command(ui, c, c.label)
                        {
                            chosen = Some(c.id);
                        }
                        for kind in loopcraft_engine::workspace::visible_kinds().into_iter().filter(|k| k.is_generator()) {
                            if widgets::menu_item(self, ui, id, kind.id(), &workspace::kind_label(kind), true) {
                                add_kind = Some(kind);
                            }
                        }
                    }
                    if top == "Help" {
                        #[cfg(not(target_arch = "wasm32"))]
                        if widgets::menu_item(self, ui, "menu", "help.checkForUpdates", "Check for Updates…", true) {
                            self.updates.check(ui.ctx());
                            ui.close();
                        }
                        for (link, label, url) in LINKS {
                            if widgets::menu_item(self, ui, "menu", link, label, true) {
                                ui.ctx().open_url(egui::OpenUrl::new_tab(*url));
                            }
                        }
                    }
                });
                self.register(id, bar.response.rect);
                self.focus.entry(&bar.response, top, focus::Menu::Bar);
            }
        });
        if let Some(id) = chosen {
            self.invoke(id);
        }
        if let Some(kind) = add_kind {
            self.exec("channel.add", json!({"kind": kind.id()}));
        }
        match recent {
            // Opening one throws the open project away: unsaved work is asked about first.
            Some((params, true)) => self.invoke_with("file.recent", params),
            // One that is gone is taken off the list, and the hint bar says so.
            Some((params, false)) => drop(self.exec("file.recent", params)),
            None => {}
        }
    }

    /// Minimize, maximize and close at the right end of the bar (custom chrome only). Returns the
    /// x where they begin, so the bar's own controls stop short of them.
    fn window_buttons(&mut self, ui: &egui::Ui, bar: Rect) -> f32 {
        if !self.chrome {
            return bar.right();
        }
        const W: f32 = 42.0;
        let p = ui.painter().clone();
        let ctx = ui.ctx().clone();
        let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        for (i, (id, hint)) in [("window.minimize", "Minimize"), ("window.maximize", "Maximize / restore"), ("window.close", "Close")].into_iter().enumerate() {
            let r = Rect::from_min_max(pos2(bar.right() - W * (3 - i) as f32, bar.top()), pos2(bar.right() - W * (2 - i) as f32, bar.top() + 28.0));
            let resp = widgets::hit(self, ui, id, r, Sense::click(), hint);
            let close = i == 2;
            if resp.hovered() {
                p.rect_filled(r, 0.0, if close { t::RECORD() } else { widgets::tint(t::TOOLBAR(), 0.16) });
            }
            let stroke = egui::Stroke::new(1.2, if resp.hovered() && close { egui::Color32::WHITE } else { t::TEXT() });
            let (c, s) = (r.center(), 4.5);
            match i {
                0 => {
                    p.line_segment([c + vec2(-s, 0.0), c + vec2(s, 0.0)], stroke);
                }
                1 if maximized => {
                    p.rect_stroke(Rect::from_center_size(c + vec2(-1.0, 1.0), vec2(8.0, 8.0)), 1.0, stroke, egui::StrokeKind::Middle);
                    p.line_segment([c + vec2(-2.0, -5.0), c + vec2(5.0, -5.0)], stroke);
                    p.line_segment([c + vec2(5.0, -5.0), c + vec2(5.0, 2.0)], stroke);
                }
                1 => {
                    p.rect_stroke(Rect::from_center_size(c, vec2(2.0 * s, 2.0 * s)), 1.5, stroke, egui::StrokeKind::Middle);
                }
                _ => {
                    p.line_segment([c + vec2(-s, -s), c + vec2(s, s)], stroke);
                    p.line_segment([c + vec2(-s, s), c + vec2(s, -s)], stroke);
                }
            }
            if resp.clicked() {
                match i {
                    0 => ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true)),
                    1 => ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized)),
                    _ => self.invoke("file.exit"),
                }
            }
        }
        bar.right() - W * 3.0
    }

    /// With custom chrome the window has no system frame: its edges resize it.
    fn resize_edges(&mut self, ctx: &egui::Context, full: Rect) {
        use egui::viewport::ResizeDirection as D;
        const EDGE: f32 = 5.0;
        let (pos, pressed, maximized) = ctx.input(|i| (i.pointer.hover_pos(), i.pointer.primary_pressed(), i.viewport().maximized.unwrap_or(false)));
        let Some(pos) = pos.filter(|_| self.chrome && !maximized) else { return };
        let (n, s, w, e) = (pos.y < full.top() + EDGE, pos.y > full.bottom() - EDGE, pos.x < full.left() + EDGE, pos.x > full.right() - EDGE);
        let (direction, cursor) = match (n, s, w, e) {
            (true, _, true, _) => (D::NorthWest, egui::CursorIcon::ResizeNwSe),
            (true, _, _, true) => (D::NorthEast, egui::CursorIcon::ResizeNeSw),
            (_, true, true, _) => (D::SouthWest, egui::CursorIcon::ResizeNeSw),
            (_, true, _, true) => (D::SouthEast, egui::CursorIcon::ResizeNwSe),
            (true, ..) => (D::North, egui::CursorIcon::ResizeVertical),
            (_, true, ..) => (D::South, egui::CursorIcon::ResizeVertical),
            (_, _, true, _) => (D::West, egui::CursorIcon::ResizeHorizontal),
            (_, _, _, true) => (D::East, egui::CursorIcon::ResizeHorizontal),
            _ => return,
        };
        ctx.set_cursor_icon(cursor);
        if pressed {
            ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(direction));
        }
    }

    /// The project panel at the start of the bar: the file over the project's title, and a key
    /// that names the project.
    fn project_panel(&mut self, ui: &egui::Ui, p: &egui::Painter, panel: Rect) {
        widgets::sunken(p, panel, 5.0, t::INSET());
        let file = self.session.path.as_deref().and_then(|path| std::path::Path::new(path).file_name()).and_then(|f| f.to_str()).unwrap_or("untitled");
        let title = &self.session.project.title;
        let text = Rect::from_min_max(panel.min + vec2(8.0, 0.0), pos2(panel.right() - 30.0, panel.bottom()));
        let clip = p.with_clip_rect(text);
        let dirty = if self.session.dirty { " •" } else { "" };
        clip.text(text.left_top() + vec2(0.0, 2.0), Align2::LEFT_TOP, format!("[{file}]{dirty}"), t::font(13.0), t::TEXT_DIM());
        clip.text(text.left_bottom() - vec2(0.0, 2.0), Align2::LEFT_BOTTOM, if title.is_empty() { "New project" } else { title }, t::font(14.0), t::TEXT());
        let key = Rect::from_center_size(pos2(panel.right() - 15.0, panel.center().y), egui::Vec2::splat(widgets::MIN_HIT + 2.0));
        if widgets::bare_button(self, ui, "options.project", key, Icon::Settings, false, t::TEXT_DIM(), "Project settings: name the project").clicked() {
            self.invoke("options.project");
        }
    }

    /// The hint bar at the end of the bar's lower row: the last error, a notice, the lead-in, or
    /// what the control under the pointer does; at rest, how far into the song the playhead is.
    fn hint_bar(&self, p: &egui::Painter, well: Rect) {
        widgets::sunken(p, well, 5.0, t::INSET());
        let inner = well.shrink2(vec2(8.0, 0.0));
        let lead = match self.lead {
            LeadIn::None => "",
            LeadIn::Count => "Counting in: recording starts after one bar",
            LeadIn::Input => "Waiting for input: the first note or sound starts recording",
        };
        let (text, color) = if !self.status.is_empty() {
            (self.status.clone(), t::RECORD())
        } else if !self.notice.is_empty() {
            (self.notice.clone(), t::TEXT())
        } else if !lead.is_empty() {
            (lead.to_string(), t::ACCENT())
        } else if !self.hint_shown.is_empty() {
            (self.hint_shown.clone(), t::TEXT())
        } else {
            let secs = self.session.secs_at(self.transport.tick);
            (format!("{}:{:02}:{:02}", (secs / 60.0) as u32, (secs % 60.0) as u32, (secs.fract() * 100.0) as u32), t::TEXT_DIM())
        };
        widgets::label(p, inner, &text, 12.5, color);
    }

    /// The top bar, two rows read left to right. Row one: the project panel, the transport,
    /// tempo, the metronome and recording switches, the song position, the output monitor and
    /// the engine's load, undo and redo, quick actions, and the window buttons (custom chrome). Row
    /// two: the menus, master volume and pitch, the song position slider, typing keyboard and step edit,
    /// snap, the pattern selector, the window shortcuts and the hint bar. Its empty space drags
    /// the window.
    fn toolbar(&mut self, ui: &mut egui::Ui, rect: Rect) {
        self.focus.panel();
        let p = ui.painter().clone();
        let ctx = ui.ctx().clone();
        let (upper, lower) = rect.split_top_bottom_at_y(rect.top() + 41.0);
        // Flat: the upper row a step lighter than the lower, no gradient.
        p.rect_filled(upper, 0.0, widgets::tint(t::TOOLBAR(), 0.03));
        p.rect_filled(lower, 0.0, t::TOOLBAR());
        p.line_segment([upper.left_bottom() + vec2(0.0, 0.5), upper.right_bottom() + vec2(0.0, 0.5)], t::line(t::TOOLBAR_LINE()));
        p.line_segment([rect.left_bottom() - vec2(0.0, 1.0), rect.right_bottom() - vec2(0.0, 1.0)], egui::Stroke::new(2.0, t::TOOLBAR_LINE()));
        if self.chrome {
            // It says nothing of its own: the hint bar under the pointer keeps naming the project.
            self.register_in(ui, "window.titlebar", rect);
            // No stop for the keyboard: the bar does nothing a key could ask of it. Its empty part
            // moves the window, and a double-click there maximises it.
            craft_window::title_bar::empty_area(ui, rect);
        }
        let project = self.session.project.clone();
        let on = |app: &LoopcraftApp, id: &str| app.session.checked(id) == Some(true);
        // The window's own buttons keep the right end of the upper row.
        let (y1, y2, right) = (rect.top() + 3.0, rect.top() + 45.0, rect.right() - 4.0);
        let right_one = self.window_buttons(ui, rect) - 4.0;
        let panel = Rect::from_min_size(pos2(rect.left() + 4.0, y1 + 1.0), vec2(304.0, 36.0));
        self.project_panel(ui, &p, panel);

        // Row one: the groups by about what each takes, and the order they give way in when the
        // window is too narrow for all of them, the least needed first.
        const ROW_ONE: [(&str, f32); 8] = [
            ("transport", 130.0),
            ("tempo", 72.0),
            ("metronome", 195.0),
            ("position", 128.0),
            ("monitor", 292.0),
            ("monitor.graph", 20.0),
            ("history", 63.0),
            ("actions", 195.0),
        ];
        let order = ["monitor.graph", "monitor", "actions", "history", "metronome", "position"];
        let away = Row::away(&ROW_ONE, &order, right_one - panel.right());
        let mut row = Row::new(panel.right() + 2.0, y1, 38.0, right_one, away);
        if row.group(&p, "transport") {
            // PAT over SONG, play and stop in one capsule; record beside it.
            let capsule = row.slot(100.0, 0.0).shrink2(vec2(0.0, 1.0));
            widgets::sunken(&p, capsule, 5.0, t::INSET());
            let mode = Rect::from_min_size(capsule.min, vec2(35.0, capsule.height()));
            let play = Rect::from_min_max(pos2(mode.right(), capsule.top()), pos2(mode.right() + 31.0, capsule.bottom()));
            for x in [mode.right(), play.right()] {
                p.line_segment([pos2(x, capsule.top() + 7.0), pos2(x, capsule.bottom() - 7.0)], t::line(t::TOOLBAR_LINE()));
            }
            let resp = widgets::hit(self, ui, "transport.mode", mode, Sense::click(), "Pattern / song mode (L)");
            let song = self.session.song_mode;
            for (i, (text, lit)) in [("PAT", !song), ("SONG", song)].into_iter().enumerate() {
                let half = Rect::from_min_size(pos2(mode.left() + 3.0, mode.top() + 3.0 + 15.0 * i as f32), vec2(mode.width() - 6.0, 14.0));
                if lit {
                    widgets::lit(&p, half, 2.0, 0.0);
                }
                p.text(half.center(), Align2::CENTER_CENTER, text, t::font(10.5), if lit { t::TEXT_DARK() } else { t::TEXT_DIM() });
            }
            widgets::access(self, ui, resp.id, |node| node.set_value(if song { "Song" } else { "Pattern" }));
            if resp.clicked() {
                self.exec("transport.mode", json!({}));
            }
            let playing = self.transport.playing;
            let hint = widgets::shortcut_hint("Play", "transport.play");
            if widgets::bare_button(self, ui, "transport.play", play.shrink(3.0), Icon::Play, playing, t::TEXT(), &hint).clicked() {
                self.exec("transport.play", json!({}));
            }
            let stop = Rect::from_min_max(pos2(play.right(), capsule.top()), capsule.max).shrink(3.0);
            if widgets::bare_button(self, ui, "transport.stop", stop, Icon::Stop, false, t::TEXT(), "Stop").clicked() {
                self.exec("transport.stop", json!({}));
            }
            let recording = self.recording;
            let hint = "Record: typing-keyboard and MIDI notes go into the playing pattern; with Options > Record audio input, the input is recorded into the playlist in song mode";
            let record = row.slot(27.0, 0.0).shrink2(vec2(0.0, 5.0));
            if widgets::bare_button(self, ui, "transport.record", record, Icon::Record, recording, t::RECORD(), hint).clicked() {
                self.exec("transport.record", json!({}));
            }
        }
        if row.group(&p, "tempo") {
            let tempo = row.slot(tempo_width(&ctx), 0.0).shrink2(vec2(0.0, 2.0));
            let resp =
                widgets::hit(self, ui, "transport.tempo", tempo, Sense::click_and_drag(), "Tempo: drag up or down, right-click to tap it in or automate it");
            widgets::sunken(&p, tempo, 5.0, t::INSET_DARK());
            // Whole beats large, the thousandths small, and a mark that it turns up and down.
            let (whole, fraction) = tempo_lettering(&ctx, project.tempo);
            let (at, after) = tempo_places(tempo, whole.size(), fraction.size());
            let clip = p.with_clip_rect(tempo);
            clip.galley(at.min, whole, t::ACCENT());
            clip.galley(after.min, fraction, t::ACCENT());
            for (y, up) in [(tempo.center().y - 4.0, true), (tempo.center().y + 4.0, false)] {
                let tip = if up { -2.0 } else { 2.0 };
                let x = tempo.right() - 5.0;
                p.add(egui::Shape::convex_polygon(vec![pos2(x - 2.5, y - tip), pos2(x + 2.5, y - tip), pos2(x, y + tip)], t::TEXT_DIM(), egui::Stroke::NONE));
            }
            let tools = || {
                let [automate, link] = mixer::target_items(json!({"type": "tempo"}));
                [("Tap tempo", "view.tempoTapper", json!({})), automate, link]
            };
            match mixer::menu(self, &resp, "transport.tempo", tools) {
                // The tap is timed by `invoke`.
                Some(("view.tempoTapper", _)) => self.invoke("view.tempoTapper"),
                Some((command, params)) => drop(self.exec(command, params)),
                None => {}
            }
            widgets::access(self, ui, resp.id, |node| focus::slider(node, (project.tempo - 10.0) / 512.0, Some(format!("{:.3} BPM", project.tempo))));
            // An arrow key is a beat a minute.
            let nudged = self.focus.nudge(ui, &resp).and_then(focus::Nudge::pixels);
            if let Some(d) = widgets::drag_amount(ui, &resp, 1.0).or(nudged) {
                let key = self.drag_key("tempo");
                self.exec("transport.tempo", json!({"bpm": project.tempo + d * 0.5, "drag": key}));
            }
        }
        if row.group(&p, "metronome") {
            for (id, glyph, label) in [
                ("options.metronome", Icon::Metronome, "Metronome"),
                ("options.startOnInput", Icon::Hourglass, "Start on input: recording waits for the first note or sound"),
                ("options.precount", Icon::Stopwatch, "Recording precount: a bar is counted in before recording"),
                ("options.blendNotes", Icon::Blend, "Blend recorded notes: a new take adds to the notes already there"),
                ("options.loopRecord", Icon::Loop, "Loop record: the pattern keeps looping while recording"),
                ("transport.panic", Icon::Panic, "Stop sound"),
            ] {
                let lit = on(self, id);
                if widgets::icon_button(self, ui, id, row.key(), glyph, lit, t::KNOB_MARK(), &widgets::shortcut_hint(label, id)).clicked() {
                    self.exec(id, json!({}));
                }
            }
        }
        if row.group(&p, "position") {
            // A place in the song goes by the signature in force there; one in a pattern by the project's own.
            let (tick, bars) = (self.transport.tick.max(0.0) as u32, project.bars());
            let metre = if self.session.song_mode { *bars.at(tick) } else { bars.base };
            let time = format!("{}:{:02}:{:02}", metre.bar_of(tick) + 1, metre.offset(tick) / STEP + 1, metre.offset(tick) % STEP);
            let clock = row.slot(128.0, 0.0).shrink2(vec2(0.0, 1.0));
            widgets::readout(self, ui, "transport.position", clock, "Position", &time, "Position: where the playhead is, as bar, step and tick");
            widgets::sunken(&p, clock, 5.0, t::INSET_DARK());
            let digits = t::ACCENT();
            p.with_clip_rect(clock).text(clock.right_center() + vec2(-9.0, 3.0), Align2::RIGHT_CENTER, &time, t::font(28.0), digits);
            p.text(clock.right_top() + vec2(-9.0, 2.0), Align2::RIGHT_TOP, "B:S:T", t::font(8.0), t::TEXT_DIM());
        }
        if row.group(&p, "monitor") {
            let graph = !row.away.contains(&"monitor.graph");
            let slots = [row.slot(86.0, 0.0), row.slot(77.0, 0.0), row.slot(if graph { 140.0 } else { 120.0 }, 0.0)];
            self.output_monitor(ui, &p, slots, graph);
        }
        if row.group(&p, "history") {
            for (id, glyph, enabled, label) in
                [("edit.undo", Icon::Undo, self.session.can_undo(), "Undo"), ("edit.redo", Icon::Redo, self.session.can_redo(), "Redo")]
            {
                let color = if enabled { t::KNOB_MARK() } else { t::TEXT_DIM().gamma_multiply(0.5) };
                if widgets::icon_button(self, ui, id, row.key(), glyph, false, color, &widgets::shortcut_hint(label, id)).clicked() {
                    self.exec(id, json!({}));
                }
            }
        }
        if row.group(&p, "actions") {
            for (id, glyph, label) in [
                ("edit.cut", Icon::Cut, "Cut the selected notes"),
                ("options.recordAudio", Icon::Mic, "Record audio input: recording takes the audio input into the playlist"),
                ("help.index", Icon::Help, "Help: the manual"),
                ("file.save", Icon::Save, "Save the project"),
                ("file.export", Icon::Export, "Export the song as a WAV file"),
                ("options.files", Icon::Info, "Project info and file settings"),
            ] {
                let lit = on(self, id);
                if widgets::icon_button(self, ui, id, row.key(), glyph, lit, t::KNOB_MARK(), &widgets::shortcut_hint(label, id)).clicked() {
                    match LINKS.iter().find(|link| link.0 == id) {
                        Some((.., url)) => ctx.open_url(egui::OpenUrl::new_tab(*url)),
                        None => self.invoke(id),
                    }
                }
            }
        }
        row.close(&p);

        // Row two: the menus, on a panel of their own as wide as their names.
        let face = t::font(t::BODY);
        let names: f32 = MENUS.iter().map(|menu| p.layout_no_wrap(menu.0.to_string(), face.clone(), t::TEXT()).size().x + 7.0).sum();
        let menus = Rect::from_min_size(pos2(rect.left() + 4.0, y2 + 1.0), vec2(names + 8.0, 32.0));
        widgets::raised(&p, menus, 5.0, t::WINDOW_TITLE(), false);
        let mut menu_ui = ui.new_child(egui::UiBuilder::new().max_rect(menus.shrink2(vec2(4.0, 4.0))));
        menu_ui.spacing_mut().button_padding.x = 3.0;
        menu_ui.spacing_mut().item_spacing.x = 1.0;
        self.menus(&mut menu_ui);
        const ROW_TWO: [(&str, f32); 7] =
            [("volume", 30.0), ("volume.pitch", 39.0), ("seek", 190.0), ("modes", 63.0), ("snap", 92.0), ("patterns", 170.0), ("windows", 195.0)];
        let away = Row::away(&ROW_TWO, &["seek", "modes", "volume.pitch", "volume"], right - menus.right() - 120.0);
        let mut row = Row::new(menus.right() + 2.0, y2, 33.0, right, away);
        if row.group(&p, "volume") {
            let level = mixer::gain_to_fader(project.mixer.first().map_or(1.0, |m| m.volume));
            if let Some(to) = widgets::knob(self, ui, "master.volume", row.slot(30.0, 0.0), level, 0.8, "Master volume") {
                let key = self.drag_key("master.volume");
                self.exec("mixer.set", json!({"insert": 0, "volume": mixer::fader_to_gain(to), "drag": key}));
            }
            widgets::access(self, ui, egui::Id::new("master.volume"), |node| node.set_value(mixer::db_reading(mixer::fader_to_gain(level))));
            if !row.away.contains(&"volume.pitch") {
                self.master_pitch(ui, row.slot(36.0, 2.0));
            }
        }
        if row.group(&p, "seek") {
            let well = row.slot(190.0, 0.0);
            let len = if self.session.song_mode { project.song_len() } else { project.pattern_len(self.session.pattern) }.max(1) as f32;
            let at = (self.transport.tick as f32 / len).clamp(0.0, 1.0);
            let resp = widgets::hit(self, ui, "transport.seek", well, Sense::click_and_drag(), "Song position: drag or click to move the playhead");
            let track = Rect::from_center_size(well.center(), vec2(well.width() - 12.0, 2.0));
            p.rect_filled(track, 1.0, t::TOOLBAR_LINE());
            p.rect_filled(track.with_max_x(track.left() + track.width() * at), 1.0, t::ACCENT().gamma_multiply(0.6));
            let thumb = Rect::from_center_size(pos2(track.left() + track.width() * at, track.center().y), vec2(7.0, 15.0));
            widgets::raised(&p, thumb, 2.0, widgets::mix(t::BUTTON(), t::HAIRLINE(), widgets::hover(&p, &resp)), resp.dragged());
            widgets::access(self, ui, resp.id, |node| focus::slider(node, at, None));
            let to = match self.focus.nudge(ui, &resp) {
                Some(nudge) => Some(nudge.of(at, 0.0)),
                None => resp.interact_pointer_pos().filter(|_| resp.dragged() || resp.clicked()).map(|ptr| (ptr.x - track.left()) / track.width()),
            };
            if let Some(to) = to {
                self.exec("transport.seek", json!({"tick": (to.clamp(0.0, 1.0) * len) as u32}));
            }
        }
        if row.group(&p, "modes") {
            for (id, glyph, label) in [
                ("options.typingKeyboard", Icon::Keyboard, "Typing keyboard to piano"),
                ("options.stepEdit", Icon::StepEdit, "Step edit: notes played while recording is armed go in at the cursor, which steps on"),
            ] {
                let lit = on(self, id);
                if widgets::icon_button(self, ui, id, row.key(), glyph, lit, t::KNOB_MARK(), &widgets::shortcut_hint(label, id)).clicked() {
                    self.exec(id, json!({}));
                }
            }
        }
        if row.group(&p, "snap") {
            let magnet = row.slot(18.0, 0.0);
            let snap_rect = Rect::from_min_size(pos2(row.slot(68.0, 0.0).left(), y2 + 5.5), vec2(68.0, 22.0));
            let resp = widgets::hit(self, ui, "snap", magnet.union(snap_rect), Sense::click(), "Snap: what edits align to. Click for the next setting");
            let near = widgets::hover(&p, &resp);
            widgets::icon(&p, Icon::Magnet, Rect::from_center_size(magnet.center(), egui::Vec2::splat(15.0)), widgets::mix(t::TEXT_DIM(), t::TEXT(), near));
            widgets::sunken(&p, snap_rect, 3.0, t::INSET());
            let snap = self.session.view.snap;
            widgets::label(&p, snap_rect.shrink2(vec2(7.0, 0.0)), snap.label(), 13.0, t::TEXT());
            widgets::caret(&p, snap_rect.right_center() - vec2(9.0, 0.0), widgets::mix(t::TEXT_DIM(), t::ACCENT(), near));
            widgets::access(self, ui, resp.id, |node| node.set_value(snap.label()));
            if resp.clicked() {
                self.session.view.snap = snap.next();
            }
        }
        if row.group(&p, "patterns") {
            if widgets::bare_button(self, ui, "pattern.prev", row.slot(14.0, 0.0), Icon::Left, false, t::TEXT_DIM(), "Previous pattern").clicked() {
                self.exec("pattern.select", json!({"delta": -1}));
            }
            let name = row.slot(104.0, 0.0).shrink2(vec2(0.0, 1.0));
            let hint = "Pattern selector: click to pick. In the list, drag a pattern to another place, right-click it for more";
            let resp = widgets::hit(self, ui, "pattern.picker", name, Sense::click(), hint);
            widgets::sunken(&p, name, 5.0, widgets::mix(t::INSET_DARK(), t::HAIRLINE(), 0.25 * widgets::hover(&p, &resp)));
            let label = project.patterns.get(self.session.pattern).map_or("", |pat| pat.name.as_str());
            p.with_clip_rect(name.shrink2(vec2(6.0, 0.0))).text(name.right_center() - vec2(9.0, 0.0), Align2::RIGHT_CENTER, label, t::display(21.0), t::TEXT());
            widgets::access(self, ui, resp.id, |node| {
                node.set_role(egui::accesskit::Role::ComboBox);
                node.set_value(label);
            });
            patterns::picker(self, &resp);
            if widgets::bare_button(self, ui, "pattern.next", row.slot(14.0, 0.0), Icon::Right, false, t::TEXT_DIM(), "Next pattern").clicked() {
                self.exec("pattern.select", json!({"delta": 1}));
            }
            let hint = widgets::shortcut_hint("New pattern", "pattern.add");
            if widgets::bare_button(self, ui, "pattern.add", row.slot(20.0, 0.0), Icon::Plus, false, t::TEXT(), &hint).clicked() {
                self.exec("pattern.add", json!({}));
            }
        }
        if row.group(&p, "windows") {
            let v = self.session.view.clone();
            for (id, glyph, open, label) in [
                ("view.playlist", Icon::Playlist, v.playlist, "View playlist"),
                ("view.pianoRoll", Icon::PianoRoll, v.piano_roll, "View piano roll"),
                ("view.channelRack", Icon::Rack, v.channel_rack, "View channel rack"),
                ("view.mixer", Icon::Mixer, v.mixer, "View mixer"),
                ("view.browser", Icon::Browser, v.browser, "View browser"),
                ("view.pluginPicker", Icon::Plug, v.tools.picker.is_some(), "Plugin picker"),
            ] {
                // An open window lights its key's glyph, not the key: there are often several.
                let glyph_color = if open { t::ACCENT() } else { t::KNOB_MARK() };
                let resp = widgets::icon_button(self, ui, id, row.key(), glyph, false, glyph_color, &widgets::shortcut_hint(label, id));
                widgets::access(self, ui, resp.id, |node| node.set_toggled(open.into()));
                if resp.clicked() {
                    self.invoke(id);
                }
            }
        }
        row.close(&p);
        let well = Rect::from_min_max(pos2(row.x + 7.0, y2 + 1.0), pos2(right, y2 + 33.0));
        if well.width() > 60.0 {
            self.hint_bar(&p, well);
        }
    }

    /// The output monitor: the scope, the master's peaks, and the engine's load well (with its
    /// graph when `graph`).
    fn output_monitor(&mut self, ui: &egui::Ui, p: &egui::Painter, [scope, peaks, load]: [Rect; 3], graph: bool) {
        let scope = scope.shrink2(vec2(0.0, 2.5));
        widgets::sunken(p, scope, 5.0, t::INSET_DARK());
        let n = self.heard.scope.len().max(2) as f32;
        let at = |(i, s): (usize, &f32)| {
            pos2(scope.left() + 4.0 + (scope.width() - 8.0) * i as f32 / n, scope.center().y - s.clamp(-1.0, 1.0) * (scope.height() / 2.0 - 3.0))
        };
        let trace: Vec<egui::Pos2> = self.heard.scope.iter().enumerate().map(at).collect();
        if trace.len() > 1 {
            p.with_clip_rect(scope).add(egui::Shape::line(trace, egui::Stroke::new(1.2, t::LED())));
        } else {
            p.line_segment([scope.left_center() + vec2(4.0, 0.0), scope.right_center() - vec2(4.0, 0.0)], egui::Stroke::new(1.2, t::LED().gamma_multiply(0.6)));
        }
        // Left over right, each as long as its peak reads on the meters' scale.
        let peaks = peaks.shrink2(vec2(0.0, 7.5));
        widgets::sunken(p, peaks, 4.0, t::INSET_DARK());
        for (i, level) in self.meters.first().copied().unwrap_or_default().into_iter().enumerate() {
            let frac = widgets::meter_frac(20.0 * level.max(1e-6).log10());
            let lane = Rect::from_min_size(peaks.min + vec2(4.0, 4.0 + 8.0 * i as f32), vec2((peaks.width() - 8.0) * frac, 4.0));
            if frac > 0.0 {
                p.rect_filled(lane, 1.0, if frac > 0.89 { t::RECORD() } else { t::METER_LOW() });
            }
        }
        self.load_well(ui, p, load.shrink2(vec2(0.0, 2.5)), graph);
    }

    /// A panel's body, and its tools in its title bar (`ui` has both: the bar is its top, the
    /// room for tools in it `self.dock.bar`).
    fn show_panel(&mut self, panel: Panel, ui: &mut egui::Ui) {
        let whole = ui.max_rect();
        let body = whole.with_min_y(self.dock.bar.bottom());
        let below = |ui: &mut egui::Ui| ui.new_child(egui::UiBuilder::new().max_rect(body).id_salt("body"));
        match panel {
            // These two lay out their tool strips themselves: the piano roll's wraps under the bar.
            Panel::Playlist => playlist::show(self, ui),
            Panel::PianoRoll => {
                piano::show(self, ui);
                // What the roll did to the notes itself, it has brought its selection in line with.
                self.piano.held.keep(&self.session.project);
            }
            Panel::Mixer => mixer::show(self, &mut below(ui)),
            Panel::Rack => {
                rack::tools(self, ui);
                let mut ui = below(ui);
                ui.set_clip_rect(body.intersect(ui.clip_rect()));
                ui.painter().rect_filled(body, 0.0, t::RACK());
                egui::ScrollArea::both().id_salt("rack.scroll").auto_shrink(false).show(&mut ui, |ui| rack::show(self, ui));
            }
        }
    }

    fn panel_open(&mut self, panel: Panel) -> &mut bool {
        let v = &mut self.session.view;
        match panel {
            Panel::Playlist => &mut v.playlist,
            Panel::PianoRoll => &mut v.piano_roll,
            Panel::Rack => &mut v.channel_rack,
            Panel::Mixer => &mut v.mixer,
        }
    }

    /// Whether `panel` floats over the desk (when it is open) instead of sitting docked in it.
    pub(crate) fn floating(&mut self, panel: Panel) -> &mut bool {
        let floating = &mut self.session.view.floating;
        match panel {
            Panel::Playlist => &mut floating.playlist,
            Panel::PianoRoll => &mut floating.piano_roll,
            Panel::Rack => &mut floating.channel_rack,
            Panel::Mixer => &mut floating.mixer,
        }
    }

    /// What a panel's title says after its name: where in the project it is (the arrangement the
    /// playlist shows and the pattern it places, the channel the piano roll edits), each part
    /// followed by a chevron.
    fn crumbs(&self, panel: Panel) -> Vec<String> {
        let project = &self.session.project;
        let pattern = project.patterns.get(self.session.pattern).map_or(String::new(), |pat| pat.name.clone());
        let channel = project.channels.get(self.session.channel).map_or(String::new(), |ch| ch.name.clone());
        match panel {
            Panel::Playlist => {
                let arrangement = project.arrangements.get(project.arrangement).map_or("", |a| a.name.as_str());
                vec![format!("{} \u{2013} {arrangement}", panel.title()), pattern]
            }
            Panel::PianoRoll => vec![format!("{} \u{2013} {channel}", panel.title())],
            Panel::Rack | Panel::Mixer => vec![panel.title().to_string()],
        }
    }

    /// A panel, docked or floating, in `rect`: its title bar (the panel's own tools, its title
    /// and tabs, its window keys) over its `body` (none while it is folded). Returns whether its
    /// title was double-clicked.
    fn panel(&mut self, ui: &mut egui::Ui, rect: Rect, tabs: &[Panel], active: Panel, body: bool) -> bool {
        self.focus.panel();
        // Ctrl+F6 lands on the tab that is shown, not on the first of them nor on the tools before it.
        let entered = self.focus.take_entry();
        let header = Rect::from_min_size(rect.min, vec2(rect.width(), active.header_h()));
        let p = ui.painter().with_clip_rect(header);
        p.rect_filled(header, egui::CornerRadius { nw: 3, ne: 3, sw: 0, se: 0 }, t::WINDOW_TITLE());
        p.line_segment([header.left_bottom() - vec2(0.0, 0.5), header.right_bottom() - vec2(0.0, 0.5)], t::line(t::BORDER()));
        // The tools go between the left end and the window keys, leaving the title room for the
        // names of the tabs.
        let names: f32 = tabs.iter().map(|tab| p.layout_no_wrap(tab.title().to_string(), t::display(t::TITLE), t::TEXT()).size().x + 18.0).sum();
        let keys = if self.session.view.layout == Layout::Windows { 66.0 } else { 46.0 };
        self.dock.bar = Rect::from_min_max(header.min + vec2(6.0, 0.0), pos2(header.right() - keys, header.bottom()));
        self.dock.title_min = names;
        // The title is laid out first, where the tools left it room the frame before: to the
        // keyboard the tab comes first, then the window keys, the tools and the body.
        let bar = self.dock.bar;
        let kept = egui::Id::new(("panel.title", active.id()));
        let (left, right) = ui.ctx().data(|d| d.get_temp::<(f32, f32)>(kept)).unwrap_or_default();
        self.dock.tools_end(bar.left() + left, bar.right() - right);
        let flip = self.panel_title(ui, header, tabs, active, entered);
        self.dock.tools_end(bar.left(), bar.right());
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(if body { rect } else { header }).id_salt(("dock", active.id())));
        child.set_clip_rect(child.max_rect().intersect(ui.clip_rect()));
        self.show_panel(active, &mut child);
        let room = (self.dock.title.left() - bar.left(), bar.right() - self.dock.title.right());
        if room != (left, right) {
            ui.ctx().data_mut(|d| d.insert_temp(kept, room));
            ui.ctx().request_repaint();
        }
        flip
    }

    /// The title bar's lettering and keys: the tab of each panel docked here (the one in front
    /// first, with where it is as a trail of chevrons), then the window keys: in the windows
    /// layout minimise, maximise or float, and close; tiled, float or dock, and close. Returns
    /// whether the title was double-clicked.
    fn panel_title(&mut self, ui: &egui::Ui, header: Rect, tabs: &[Panel], active: Panel, entered: bool) -> bool {
        let mut flip = false;
        let room = self.dock.title.intersect(header);
        let p = ui.painter().with_clip_rect(room);
        let mut x = room.left() + 8.0;
        // The one in front first, with its trail; the others after it.
        for &tab in std::iter::once(&active).chain(tabs.iter().filter(|tab| **tab != active)) {
            let front = tab == active;
            let parts = if front { self.crumbs(tab) } else { vec![tab.title().to_string()] };
            let start = x;
            for part in &parts {
                let galley = p.layout_no_wrap(part.clone(), t::display(t::TITLE), if front { t::TEXT() } else { t::TEXT_DIM() });
                let width = galley.size().x;
                p.galley(pos2(x, header.center().y - galley.size().y / 2.0), galley, t::TEXT());
                x += width;
                if front && tab != Panel::Rack && tab != Panel::Mixer {
                    let c = pos2(x + 10.0, header.center().y);
                    p.add(egui::Shape::line(vec![c + vec2(-2.0, -4.0), c + vec2(2.0, 0.0), c + vec2(-2.0, 4.0)], egui::Stroke::new(1.3, t::TEXT_DIM())));
                    x += 20.0;
                } else {
                    x += 6.0;
                }
            }
            let r = Rect::from_x_y_ranges(start - 4.0..=(x - 2.0).min(room.right()).max(start + widgets::MIN_HIT - 4.0), header.y_range());
            let hint = if tabs.len() > 1 {
                "Show this window in front of the others docked with it"
            } else {
                "Drag the window's edges to resize it; float or close it at the right"
            };
            let resp = widgets::hit(self, ui, &format!("panel.{}.tab", tab.id()), r, Sense::click(), hint);
            widgets::access(self, ui, resp.id, |node| {
                node.set_role(egui::accesskit::Role::Tab);
                node.set_label(tab.title());
                node.set_selected(front);
            });
            if entered && front {
                resp.request_focus();
            }
            if tabs.len() > 1 && front {
                p.line_segment([r.left_bottom() + vec2(3.0, -1.5), r.right_bottom() + vec2(-3.0, -1.5)], egui::Stroke::new(2.0, t::ACCENT()));
            }
            if resp.clicked() {
                self.dock.top_tab = tab;
            }
            flip |= resp.double_clicked() && front;
            x += 10.0;
        }
        let p = ui.painter().with_clip_rect(header);
        let floating = *self.floating(active);
        let windows = self.session.view.layout == Layout::Windows;
        let float = match (windows, floating) {
            (true, true) => "Maximise this window in the workspace",
            (false, true) => "Dock this window",
            (_, false) => "Float this window",
        };
        let keys = [("close", "Close this window"), ("float", float), ("minimize", "Minimise this window to its title bar, or restore it")];
        for (i, (what, hint)) in keys.into_iter().take(if windows { 3 } else { 2 }).enumerate() {
            // The marks are small; what answers to the pointer is all the room there is between them.
            let r = Rect::from_center_size(pos2(header.right() - 13.0 - 20.0 * i as f32, header.center().y), egui::Vec2::splat(widgets::MIN_HIT));
            let resp = widgets::hit(self, ui, &format!("panel.{}.{what}", active.id()), r, Sense::click(), hint);
            widgets::access(self, ui, resp.id, |node| node.set_label(format!("{} {}", hint.trim_end_matches(" this window"), active.title())));
            let stroke = egui::Stroke::new(1.3, if resp.hovered() { t::TEXT() } else { t::TEXT_DIM() });
            let c = r.center();
            if i == 2 {
                p.line_segment([c + vec2(-4.0, 0.0), c + vec2(4.0, 0.0)], stroke);
                if resp.clicked() {
                    let folded = &mut self.win_frame(active).minimised;
                    *folded = !*folded;
                }
            } else if i == 0 {
                p.line_segment([c + vec2(-4.0, -4.0), c + vec2(4.0, 4.0)], stroke);
                p.line_segment([c + vec2(-4.0, 4.0), c + vec2(4.0, -4.0)], stroke);
                if resp.clicked() {
                    *self.panel_open(active) = false;
                }
            } else {
                p.rect_stroke(Rect::from_center_size(c + vec2(1.5, -1.5), vec2(7.0, 7.0)), 1.0, stroke, egui::StrokeKind::Middle);
                p.rect_stroke(Rect::from_center_size(c + vec2(-1.5, 1.5), vec2(7.0, 7.0)), 1.0, stroke, egui::StrokeKind::Middle);
                if resp.clicked() {
                    *self.floating(active) = !floating;
                    self.win_frame(active).minimised = false;
                }
            }
        }
        flip
    }

    /// A docked panel: frame, title bar and body laid into `rect`, so it follows the window size.
    fn docked(&mut self, ui: &mut egui::Ui, rect: Rect, tabs: &[Panel], active: Panel) {
        let radius = t::RADIUS;
        ui.painter().rect_filled(rect, radius, t::WINDOW());
        let mut framed = ui.new_child(egui::UiBuilder::new().max_rect(rect));
        // The corners are the frame's: what is drawn inside keeps to them.
        framed.set_clip_rect(rect.shrink(1.0).intersect(ui.clip_rect()));
        self.panel(&mut framed, rect.shrink(1.0), tabs, active, true);
        ui.painter().rect_stroke(rect, radius, t::line(t::BORDER()), egui::StrokeKind::Inside);
    }

    /// The tiled layout: the playlist (and piano roll, as tabs) filling the left, the channel rack
    /// over the mixer in a column on the right, each following the app window as it resizes. The
    /// divider between them drags the column wider or narrower. A window that floats is left to
    /// [`Self::window`].
    fn tiled(&mut self, ui: &mut egui::Ui, ws: Rect, open: impl Fn(Panel) -> bool) {
        // A window that was just opened comes to the front of its tab group.
        if open(Panel::PianoRoll) && !self.dock.was_open[Panel::PianoRoll as usize] {
            self.dock.top_tab = Panel::PianoRoll;
        } else if open(Panel::Playlist) && !self.dock.was_open[Panel::Playlist as usize] {
            self.dock.top_tab = Panel::Playlist;
        }
        for p in Panel::ALL {
            self.dock.was_open[p as usize] = open(p);
        }
        let floating = Panel::ALL.map(|p| *self.floating(p));
        let docked = |p: Panel| open(p) && !floating[p as usize];
        let (rack, mixer) = (docked(Panel::Rack), docked(Panel::Mixer));
        let main: Vec<Panel> = [Panel::Playlist, Panel::PianoRoll].into_iter().filter(|p| docked(*p)).collect();

        const GAP: f32 = 4.0;
        let area = ws.shrink(GAP);
        let (mut side, mut rest) = (None, None);
        match (rack || mixer, !main.is_empty()) {
            (true, true) => {
                let width = self.dock.side_width.clamp(260.0, (area.width() - 320.0).max(260.0));
                let (left, _) = area.split_left_right_at_x(area.right() - width - GAP);
                let handle = Rect::from_min_max(pos2(left.right(), area.top()), pos2(left.right() + GAP, area.bottom()));
                let resp = widgets::hit(self, ui, "dock.split", handle, Sense::drag(), "Drag to resize the panels");
                if resp.hovered() || resp.dragged() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                    ui.painter().rect_filled(handle.shrink2(vec2(1.0, 0.0)), 1.0, t::ACCENT().gamma_multiply(0.6));
                }
                if resp.dragged() {
                    self.dock.side_width = width - resp.drag_delta().x;
                }
                (rest, side) = (Some(left), Some(Rect::from_min_max(pos2(handle.right(), area.top()), area.max)));
            }
            (true, false) => side = Some(area),
            (false, true) => rest = Some(area),
            (false, false) => {}
        }
        if let Some(side) = side {
            match (rack, mixer) {
                (true, true) => {
                    // The rack takes the height its channels need, up to 55% of the column.
                    let wanted = rack::height(&self.session, ui.ctx()) + Panel::Rack.header_h();
                    let (top, bottom) = side.split_top_bottom_at_y(side.top() + wanted.min(side.height() * 0.55));
                    self.docked(ui, top, &[Panel::Rack], Panel::Rack);
                    self.docked(ui, Rect::from_min_max(bottom.min + vec2(0.0, GAP), bottom.max), &[Panel::Mixer], Panel::Mixer);
                }
                (true, false) => self.docked(ui, side, &[Panel::Rack], Panel::Rack),
                _ => self.docked(ui, side, &[Panel::Mixer], Panel::Mixer),
            }
        }
        if let Some(rest) = rest {
            let active = if main.contains(&self.dock.top_tab) { self.dock.top_tab } else { main.first().copied().unwrap_or(Panel::Playlist) };
            self.docked(ui, rest, &main, active);
        }
    }

    /// Where a floating window's rect may go in the workspace `ws`: its left edge in it and at
    /// least 100 points of it in sight at the right, its top in it and 30 points above the foot.
    fn held(rect: Rect, ws: Rect) -> Rect {
        let x = rect.left().clamp(ws.left(), (ws.right() - 100.0).max(ws.left()));
        let y = rect.top().clamp(ws.top(), (ws.bottom() - 30.0).max(ws.top()));
        Rect::from_min_size(pos2(x, y), rect.size())
    }

    /// Opens the workspace window of `panel` (unfolded) and brings it to the front.
    pub(crate) fn show_window(&mut self, panel: Panel) {
        *self.panel_open(panel) = true;
        self.win_frame(panel).minimised = false;
        self.dock.raise = Some(panel);
        self.dock.bring_forward(panel);
        if panel == Panel::PianoRoll || panel == Panel::Playlist {
            self.dock.top_tab = panel;
        }
    }

    /// The frame of a workspace window: where it floats and whether it is folded.
    pub(crate) fn win_frame(&mut self, panel: Panel) -> &mut views::Frame {
        let frames = &mut self.session.view.frames;
        match panel {
            Panel::Playlist => &mut frames.playlist,
            Panel::PianoRoll => &mut frames.piano_roll,
            Panel::Rack => &mut frames.channel_rack,
            Panel::Mixer => &mut frames.mixer,
        }
    }

    /// A workspace window over the workspace `ws`: `maximised` it fills it (no frame, no edges),
    /// else it floats where it was left, framed. Minimised, it is folded to its title bar in
    /// place. Only its title bar drags it, and a double-click there maximises it or lets it float
    /// again; its edges and corners resize it. A press anywhere in it brings it to the front.
    fn window(&mut self, ctx: &egui::Context, ws: Rect, panel: Panel, maximised: bool) {
        let frame = *self.win_frame(panel);
        // Where it starts out, in a workspace smaller than that of a 1920 by 1080 window, in
        // proportion; and never larger than the workspace.
        let k = (ws.size() / vec2(1711.0, 997.0)).min(egui::Vec2::splat(1.0));
        let home = panel.home();
        let home = Rect::from_min_size(ws.min + home.min.to_vec2() * k, panel.fit(home.size() * k));
        let kept = frame.rect.map_or(home, |[x, y, w, h]| Rect::from_min_size(ws.min + vec2(x, y), vec2(w, h)));
        let floated = Self::held(Rect::from_min_size(kept.min, kept.size().min(ws.size()).max(egui::Vec2::splat(GRIP * 8.0))), ws);
        let inset = if maximised { egui::Margin::ZERO } else { FRAME };
        let bar = f32::from(inset.top) + panel.header_h();
        let mut rect = if maximised { ws } else { floated };
        if frame.minimised {
            rect.set_height(bar + f32::from(inset.bottom).min(2.0));
        }
        let grip = if maximised || frame.minimised { 0.0 } else { GRIP };
        let layer = panel.layer();
        if self.dock.raise == Some(panel) {
            ctx.move_to_top(layer);
        }
        let mut moved: Option<Rect> = None;
        let mut flip = false;
        egui::Area::new(layer.id).order(egui::Order::Middle).fixed_pos(rect.min - egui::Vec2::splat(grip)).constrain(false).show(ctx, |ui| {
            let (outer, _) = ui.allocate_exact_size(rect.size() + egui::Vec2::splat(2.0 * grip), Sense::hover());
            let rect = outer.shrink(grip);
            if let Some(at) = ui.input(|i| i.pointer.any_pressed().then_some(i.pointer.interact_pos()).flatten())
                && ctx.layer_id_at(at) == Some(layer)
            {
                self.dock.bring_forward(panel);
            }
            let radius = if maximised { 0.0 } else { t::RADIUS_PANEL };
            if !maximised {
                ui.painter().add(ui.style().visuals.window_shadow.as_shape(rect, radius));
            }
            ui.painter().rect_filled(rect, radius, if maximised { t::WINDOW() } else { t::WINDOW_TITLE() });
            // The title bar takes the drag and the double-click; the keys on it take their clicks.
            let strip = Rect::from_min_size(rect.min, vec2(rect.width(), bar));
            let id = format!("panel.{}.titlebar", panel.id());
            self.register_in(ui, &id, strip);
            let grab = ui.interact(strip, egui::Id::new(&id), Sense::click_and_drag());
            let foot = if frame.minimised { 0.0 } else { f32::from(inset.bottom) };
            let inner = Rect::from_min_max(rect.min + vec2(f32::from(inset.left), f32::from(inset.top)), rect.max - vec2(f32::from(inset.right), foot));
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(inner).id_salt(("window", panel.id())));
            child.set_clip_rect(inner.intersect(ui.clip_rect()));
            flip = self.panel(&mut child, inner, &[panel], panel, !frame.minimised) || grab.double_clicked();
            if !maximised {
                ui.painter().rect_stroke(rect, radius, t::line(t::BORDER()), egui::StrokeKind::Inside);
            }
            if grab.dragged() && !maximised && !flip {
                moved = Some(floated.translate(grab.drag_delta()));
            }
            if grip > 0.0 {
                moved = self.edges(ui, panel, rect).or(moved);
            }
        });
        if flip {
            *self.floating(panel) = maximised;
            self.win_frame(panel).minimised = false;
        }
        if let Some(to) = moved {
            let to = Self::held(to, ws).translate(-ws.min.to_vec2());
            self.win_frame(panel).rect = Some([to.left(), to.top(), to.width(), to.height()]);
        }
    }

    /// The edges and corners of a floating window, which resize it: its new rect while one is
    /// dragged. Each edge answers a little outside the window and a little inside; the one
    /// opposite stays put. A window is no smaller than its panel allows, and the channel rack
    /// takes whole steps and rows.
    fn edges(&mut self, ui: &egui::Ui, panel: Panel, rect: Rect) -> Option<Rect> {
        use egui::CursorIcon as C;
        const IN: f32 = 2.0;
        const CORNER: f32 = 8.0;
        // Which edges a zone moves (left, top, right, bottom), and its pointer.
        let zones = [
            ("w", [true, false, false, false], C::ResizeHorizontal),
            ("e", [false, false, true, false], C::ResizeHorizontal),
            ("n", [false, true, false, false], C::ResizeVertical),
            ("s", [false, false, false, true], C::ResizeVertical),
            ("nw", [true, true, false, false], C::ResizeNwSe),
            ("se", [false, false, true, true], C::ResizeNwSe),
            ("ne", [false, true, true, false], C::ResizeNeSw),
            ("sw", [true, false, false, true], C::ResizeNeSw),
        ];
        let mut resized = None;
        for (name, [left, top, right, bottom], cursor) in zones {
            let reach = if name.len() == 2 { CORNER } else { IN };
            let span = |lo: bool, hi: bool, a: f32, b: f32| match (lo, hi) {
                (true, _) => a - GRIP..=a + reach,
                (_, true) => b - reach..=b + GRIP,
                _ => a + CORNER..=b - CORNER,
            };
            let zone = Rect::from_x_y_ranges(span(left, right, rect.left(), rect.right()), span(top, bottom, rect.top(), rect.bottom()));
            let resp = ui.interact(zone, egui::Id::new(("window.edge", panel.id(), name)), Sense::drag());
            if resp.hovered() || resp.dragged() {
                ui.ctx().set_cursor_icon(cursor);
            }
            if resp.dragged() {
                let d = resp.drag_delta();
                let mut to = rect;
                (to.min.x, to.min.y) = (to.min.x + if left { d.x } else { 0.0 }, to.min.y + if top { d.y } else { 0.0 });
                (to.max.x, to.max.y) = (to.max.x + if right { d.x } else { 0.0 }, to.max.y + if bottom { d.y } else { 0.0 });
                let size = panel.fit(to.size());
                // The edge that moved gives way; the one opposite stays where it was.
                if left {
                    to.min.x = to.max.x - size.x;
                } else {
                    to.max.x = to.min.x + size.x;
                }
                if top {
                    to.min.y = to.max.y - size.y;
                } else {
                    to.max.y = to.min.y + size.y;
                }
                resized = Some(to);
            }
        }
        resized
    }

    /// The workspace windows in the layout the view asks for (see [`Layout`]), then the tool
    /// windows over them.
    fn windows(&mut self, ui: &mut egui::Ui, ws: Rect) {
        let ctx = ui.ctx().clone();
        let view = self.session.view.clone();
        let open = |p: Panel| match p {
            Panel::Playlist => view.playlist,
            Panel::PianoRoll => view.piano_roll,
            Panel::Rack => view.channel_rack,
            Panel::Mixer => view.mixer,
        };
        let tiled = view.layout == Layout::Tiled;
        // (As the frame began: a window floated or docked this frame moves in the next.)
        let floating = Panel::ALL.map(|p| *self.floating(p));
        if tiled {
            self.tiled(ui, ws, open);
        }
        // The windows that are open, back to front: one just opened comes to the front.
        self.dock.order.retain(|p| open(*p));
        let opened: Vec<Panel> = Panel::ALL.into_iter().filter(|p| open(*p) && !self.dock.order.contains(p)).collect();
        self.dock.order.extend(opened);
        for panel in [Panel::Playlist, Panel::Mixer, Panel::PianoRoll, Panel::Rack] {
            if open(panel) && (!tiled || floating[panel as usize]) {
                self.window(&ctx, ws, panel, !tiled && !floating[panel as usize]);
            }
        }
        self.dock.raise = None;

        let frame = egui::Frame::new()
            .fill(t::WINDOW())
            .stroke(t::line(t::BORDER()))
            .corner_radius(t::RADIUS_PANEL as u8)
            .shadow(ctx.global_style().visuals.window_shadow);
        plugin::show_windows(self, &ctx, ws, frame);
        settings::show(self, &ctx, ws, frame);
        export::show(self, &ctx, ws, frame);
        midiimport::show(self, &ctx, ws, frame);
        pickers::show(self, &ctx, ws, frame);
        workspace::show(self, &ctx, ws, frame);
        controllers::show(self, &ctx, ws, frame);
        composer::show(self, &ctx, ws, frame);
        pianotools::show(self, &ctx, ws, frame);
        audioedit::show(self, &ctx, ws, frame);
        autoedit::show(self, &ctx, ws, frame);
        welcome::show(self, &ctx, ws, frame);
        jobs::show(self, &ctx, ws);
        perform::show(self, &ctx, ws, frame);
    }

    fn frame(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        self.record_pass();
        self.keyboards(&ctx);
        self.midi_output();
        self.record_audio();
        let full = ui.max_rect();
        let (bar, mut ws) = full.split_top_bottom_at_y(full.top() + t::TOOLBAR_H);
        workspace::desk(ui.painter(), ws);
        // First, as it is the first thing read: the keyboard walks the controls in the order they are laid out.
        self.toolbar(ui, bar);
        if self.session.view.browser {
            // The browser, then its splitter: 6 points with a dark line down its right side.
            let width = self.dock.browser_w.clamp(150.0, (ws.width() * 0.5).max(150.0));
            let (side, rest) = ws.split_left_right_at_x(ws.left() + width);
            let (side, split) = side.split_left_right_at_x(side.right() - 6.0);
            ws = rest;
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(side));
            self.focus.panel();
            browser::show(self, &mut child, side);
            let resp = widgets::hit(self, ui, "dock.browser", split, Sense::drag(), "Drag to resize the browser");
            ui.painter().rect_filled(split, 0.0, t::WORKSPACE());
            ui.painter().rect_filled(Rect::from_min_max(pos2(split.right() - 2.0, split.top()), split.max), 0.0, t::BORDER());
            if resp.hovered() || resp.dragged() {
                ctx.set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
            }
            if resp.dragged() {
                self.dock.browser_w = width + resp.drag_delta().x;
            }
        }
        self.dropped_files(&ctx);
        // File > Exit run as a command from outside (`invoke` has seen to its own): it gets the
        // question about unsaved changes too.
        if std::mem::take(&mut self.session.view.tools.exit) && !self.quit {
            self.invoke("file.exit");
        }
        if self.quit {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        self.windows(ui, ws);
        self.finish_drag(&ctx);
        self.show_prompt(&ctx);
        self.show_confirm(&ctx);
        if self.recovery {
            self.autosave(&ctx);
        }
        self.show_about(&ctx);
        self.resize_edges(&ctx, full);
        self.focus.end(&ctx);
        if let Some(request) = self.focus.wanted() {
            self.synthetic.push(request);
            ctx.request_repaint();
        }
    }
}

impl eframe::App for LoopcraftApp {
    fn on_exit(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        self.updates.finish();
        // The window closed mid-take: the recording is still written to disk.
        self.end_take();
        // Options switched from the toolbar and the menus are remembered too.
        if self.settings.persistent() {
            self.exec("options.set", json!({}));
        }
        // A clean exit: whatever was unsaved was let go on purpose.
        if self.recovery {
            loopcraft_engine::autosave::clear();
        }
    }

    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        let events = self.take_synthetic_input();
        raw_input.events.extend(events);
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        #[cfg(not(target_arch = "wasm32"))]
        if self.updates.installing() {
            // Keep control commands from changing the saved document while files are replaced.
            // Once ready, retain macOS's application-quit path for the deferred restart.
            if self.updates.ready() {
                craft_quit::on_close_request(ctx);
            } else if ctx.input(|i| i.viewport().close_requested()) {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            }
            return;
        }
        self.begin_frame(ctx);
        self.drain_control(ctx);
        self.collect_screenshots(ctx);
        if !self.synthetic.is_empty() {
            ctx.request_repaint();
        }
        // The system's own close button gets the same question as File > Exit. Here rather than in
        // `ui`, which does not run while the window is minimised.
        if ctx.input(|i| i.viewport().close_requested()) && (self.session.dirty || self.session.jobs.busy()) && !self.quit {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.invoke("file.exit");
        }
        // Last, so it sees the CancelClose above: on macOS the app quits through AppKit, as closing
        // the window there can crash.
        craft_quit::on_close_request(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // Fonts set this frame are usable from the next one: draw nothing until then.
        if !self.fonts_ready {
            self.fonts_ready = true;
            ui.ctx().request_repaint();
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if self.updates.show(ui.ctx(), !self.session.dirty && !self.session.jobs.busy() && !self.transport.playing) {
            return;
        }
        self.frame(ui);
    }
}

/// The snap grid in ticks where a beat is `beat` ticks and a bar `bar`: `auto` is the calling
/// editor's own grid. (The playlist asks for each stretch of the song with its own signature.)
pub(crate) fn snap_cell(snap: Snap, auto: u32, beat: u32, bar: u32) -> u32 {
    match snap {
        Snap::Auto => auto,
        Snap::Step => STEP,
        Snap::Beat => beat,
        Snap::Bar => bar.max(1),
        Snap::None => 1,
    }
}

/// Ticks per pixel-independent helpers shared by the playlist and the piano roll.
pub(crate) fn snap(tick: f32, grid: u32) -> u32 {
    ((tick.max(0.0) / grid as f32).floor() as u32).saturating_mul(grid)
}

/// Auto scrolling: turns an editor's page (`scroll`, in ticks, `page` of them wide) when the
/// playhead leaves it, rather than creeping every frame.
pub(crate) fn follow(scroll: &mut f32, tick: f32, page: f32, bar: u32) {
    if tick < *scroll || tick >= *scroll + page {
        let bar_start = (tick / bar as f32).floor() * bar as f32;
        *scroll = if tick - bar_start < page { bar_start } else { tick };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BEAT: u32 = loopcraft_project::PPQ;

    /// An input that "hears" a short ramp at this level, or cannot be opened; the take it writes.
    struct Input(bool, std::rc::Rc<std::cell::Cell<f32>>, Option<TakeFile>);

    impl AudioRecorder for Input {
        fn start(&mut self, mut file: TakeFile) -> Result<(), String> {
            if !self.0 {
                return Err("no audio input device".into());
            }
            file.begin(1, 48000);
            self.2 = Some(file);
            Ok(())
        }

        fn stop(&mut self) -> Result<TakeFile, String> {
            let mut file = self.2.take().ok_or("no take is being recorded")?;
            file.write(&(0..480).map(|i| i as f32 / 480.0).collect::<Vec<_>>());
            Ok(file)
        }

        fn level(&mut self) -> f32 {
            self.1.get()
        }
    }

    /// An app whose project is "saved" in its own temporary folder, at 120 BPM: 250 frames a tick.
    fn app(name: &str) -> (LoopcraftApp, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("loopcraft-ui-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut app = LoopcraftApp::new(Session::default());
        app.session.path = Some(dir.join("song.loopproj").to_string_lossy().into_owned());
        app.exec("transport.tempo", json!({"bpm": 120}));
        (app, dir)
    }

    /// The audio device plays `frames`, and the next frame of the app begins: it sees the
    /// transport and Record as the session has them, and follows the recording pass.
    fn advance(app: &mut LoopcraftApp, frames: usize) {
        let (playing, tick, lead) = app.session.with_renderer(|r| {
            r.render(&mut vec![0.0; frames * 2]);
            (r.playing, r.pos_ticks(), r.leading())
        });
        (app.transport, app.lead, app.recording) = (Transport { playing, tick }, lead, app.session.live.armed);
        app.record_pass();
    }

    /// (start, key, len) of the first channel's notes in the first pattern, in order.
    fn notes(app: &LoopcraftApp) -> Vec<(u32, u8, u32)> {
        let project = &app.session.project;
        let mut notes: Vec<_> = project.patterns[0].notes.get(&project.channels[0].id).into_iter().flatten().map(|n| (n.start, n.key, n.len)).collect();
        notes.sort_unstable();
        notes
    }

    #[test]
    fn charcoal_is_the_default_theme_and_every_theme_draws_the_whole_desk() {
        use loopcraft_engine::Theme;
        assert_eq!((Session::default().view.theme, loopcraft_engine::prefs::Prefs::default().theme), (Theme::Charcoal, Theme::Charcoal));
        for theme in Theme::ALL {
            let mut session = Session::default();
            session.view.theme = theme;
            // Every docked panel, and a floating one: their title bars carry their tools.
            (session.view.piano_roll, session.view.mixer, session.view.floating.mixer) = (true, true, true);
            let mut h =
                egui_kittest::Harness::builder().with_size(egui::vec2(1600.0, 900.0)).build_eframe(move |_| LoopcraftApp::new(session).with_custom_chrome());
            h.run_steps(4);
            assert_eq!(theme::current(), theme);
            let drawn = |id: &str| h.state().last_widgets.iter().any(|(drawn, _)| drawn == id);
            for id in
                ["transport.play", "master.volume", "window.close", "panel.pianoRoll.tab", "piano.tool.draw", "rack.filter", "rack.swing", "panel.mixer.float"]
            {
                assert!(drawn(id), "{theme:?}: {id} is not drawn");
            }
        }
    }

    #[test]
    fn the_tempo_well_holds_the_widest_tempo_with_room_for_its_marks() {
        let ctx = egui::Context::default();
        theme::install_fonts(&ctx);
        for _ in 0..2 {
            ctx.run_ui(egui::RawInput::default(), |_| {}).textures_delta.clear();
        }
        let well = Rect::from_min_size(pos2(100.0, 4.0), vec2(tempo_width(&ctx), 34.0));
        for tempo in [999.999, 126.0, 60.5, 10.0] {
            let (whole, fraction) = tempo_lettering(&ctx, tempo);
            let (a, b) = tempo_places(well, whole.size(), fraction.size());
            let room = well.with_max_x(well.right() - TEMPO_ARROWS);
            assert!(room.contains_rect(a.union(b)), "{tempo}: {:?} is not inside {room:?}", a.union(b));
        }
    }

    #[test]
    fn start_on_input_waits_for_the_first_note_or_sound() {
        let (mut app, dir) = app("start-on-input");
        app.exec("options.startOnInput", json!({}));
        app.exec("transport.record", json!({}));
        app.exec("transport.play", json!({}));
        advance(&mut app, 48000);
        assert!(app.transport.playing && app.transport.tick == 0.0 && app.lead == LeadIn::Input && !app.rolling(), "Play waits");

        // The first note starts the song and is recorded where the song started.
        app.play(60, true, None);
        advance(&mut app, 12000);
        assert!(app.rolling() && app.transport.tick == 48.0);
        app.play(60, false, None);
        assert_eq!(notes(&app), [(0, 60, 48)]);
        app.exec("transport.stop", json!({}));
        advance(&mut app, 0);

        // So does a sound on the audio input; the take starts where it was heard, not where the wait began.
        let loud = std::rc::Rc::new(std::cell::Cell::new(0.0));
        app = app.with_audio_recorder(Box::new(Input(true, loud.clone(), None)));
        let channels = app.session.project.channels.len();
        app.exec("tools.recordAudio", json!({}));
        for _ in 0..3 {
            advance(&mut app, 4800);
            app.record_audio();
            assert!(app.lead == LeadIn::Input && app.take == Some(0.0) && app.waited, "listening, and the song waits in the quiet");
        }
        loud.set(0.5);
        app.record_audio();
        advance(&mut app, 24000);
        assert!(app.rolling() && app.transport.tick == 96.0);
        app.record_audio();
        app.exec("transport.stop", json!({}));
        advance(&mut app, 0);
        app.record_audio();
        let project = app.session.project.clone();
        let (take, clip) = (project.channels.last().unwrap(), project.clips.last().unwrap());
        assert_eq!((project.channels.len(), take.name.as_str(), clip.start), (channels + 1, "Take 1", 0));
        // The ramp reaches the threshold at its 25th frame.
        assert_eq!(app.session.sample(&take.plugin.sample).unwrap().frames(), 480 - 25);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn step_edit_writes_played_chords_at_the_cursor_on_the_snap_grid() {
        let (mut app, _) = app("step-edit");
        app.exec("options.stepEdit", json!({}));
        app.session.view.snap = Snap::Beat;
        app.play(60, true, None);
        app.play(60, false, None);
        assert!(notes(&app).is_empty(), "only with Record armed");

        app.exec("transport.record", json!({}));
        advance(&mut app, 0);
        for (key, on) in [(60, true), (64, true), (60, false), (64, false), (67, true), (67, false)] {
            app.play(key, on, Some(0.5));
        }
        assert_eq!(notes(&app), [(0, 60, BEAT), (0, 64, BEAT), (BEAT, 67, BEAT)]);
        assert!(app.held.is_empty() && app.session.live.step == 2 * BEAT);
        // The rest key moves on by the same grid.
        app.invoke("record.rest");
        app.play(72, true, None);
        app.play(72, false, None);
        assert_eq!(notes(&app).last(), Some(&(3 * BEAT, 72, BEAT)));
    }

    #[test]
    fn a_recording_pass_follows_blend_and_loop_record_and_can_be_cancelled() {
        let (mut app, dir) = app("pass");
        app.exec("note.add", json!({"start": 0, "key": 59}));
        app.exec("options.blendNotes", json!({"on": false}));
        app.exec("transport.record", json!({}));
        app.exec("transport.play", json!({}));
        let steps = app.session.history().0.len();
        // One bar is 96000 frames. Lap one: a note over the first two steps.
        advance(&mut app, 0);
        app.play(62, true, None);
        advance(&mut app, 12000);
        app.play(62, false, None);
        assert_eq!(notes(&app), [(0, 59, STEP), (0, 62, 48)], "what was there stays until the pass is over it");
        // Lap two replaces lap one with the note played in it.
        advance(&mut app, 90000);
        assert!(app.transport.tick == 24.0 && notes(&app) == [(0, 62, 48)], "the wrap closed the first lap");
        app.play(64, true, None);
        advance(&mut app, 6000);
        app.play(64, false, None);
        advance(&mut app, 90000);
        assert_eq!(notes(&app), [(24, 64, STEP)]);
        assert_eq!(app.session.history().0.len(), steps + 1, "the take is one undo step");

        // Cancelling stops and takes all of it back.
        app.invoke("transport.cancelRecording");
        advance(&mut app, 0);
        assert!(notes(&app) == [(0, 59, STEP)] && !app.transport.playing && app.recording);

        // Loop record off: the first wrap ends the recording, and the song plays on.
        app.exec("options.blendNotes", json!({"on": true}));
        app.exec("options.loopRecord", json!({"on": false}));
        app.exec("transport.play", json!({}));
        advance(&mut app, 0);
        app.play(65, true, None);
        advance(&mut app, 6000);
        app.play(65, false, None);
        advance(&mut app, 93000);
        advance(&mut app, 0);
        assert!(!app.recording && app.transport.playing);
        app.play(67, true, None);
        advance(&mut app, 6000);
        app.play(67, false, None);
        assert_eq!(notes(&app), [(0, 59, STEP), (0, 65, STEP)], "nothing more is written");

        // A cancelled audio take is let go: no channel, no clip, no file.
        app = app.with_audio_recorder(Box::new(Input(true, Default::default(), None)));
        let channels = app.session.project.channels.len();
        app.exec("tools.recordAudio", json!({}));
        advance(&mut app, 4800);
        app.record_audio();
        assert!(app.recording && app.take.is_some());
        app.invoke("transport.cancelRecording");
        app.record_audio();
        advance(&mut app, 0);
        app.record_audio();
        let files = std::fs::read_dir(dir.join("recordings")).map_or(0, Iterator::count);
        assert!(app.take.is_none() && app.session.project.channels.len() == channels && app.session.project.clips.is_empty() && files == 0);
    }

    /// Record armed, the option on, and the transport as given: one frame of the recording logic.
    fn frame(app: &mut LoopcraftApp, playing: bool) {
        app.recording = true;
        app.transport.playing = playing;
        app.record_audio();
    }

    #[test]
    fn a_take_runs_from_play_to_stop_and_lands_in_the_playlist() {
        let dir = std::env::temp_dir().join(format!("loopcraft-ui-take-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut app = LoopcraftApp::new(Session::default());
        app.session.path = Some(dir.join("song.loopproj").to_string_lossy().into_owned());
        let channels = app.session.project.channels.len();

        // No input (web, headless): the option says so and switches itself off.
        app.session.record_audio = true;
        frame(&mut app, true);
        assert!(!app.session.record_audio && app.status.contains("audio input") && app.take.is_none());
        frame(&mut app, false);

        // An input that cannot be opened is a message, and nothing is recorded.
        app = app.with_audio_recorder(Box::new(Input(false, Default::default(), None)));
        app.session.execute("transport.mode", &json!({"mode": "song"})).unwrap();
        app.session.record_audio = true;
        frame(&mut app, true);
        assert!(app.status.contains("no audio input device") && app.take.is_none());
        frame(&mut app, false);
        assert_eq!(app.session.project.channels.len(), channels);

        // Pattern mode has no playlist position to record at.
        app = app.with_audio_recorder(Box::new(Input(true, Default::default(), None)));
        app.session.song_mode = false;
        frame(&mut app, true);
        assert!(app.status.contains("song mode") && app.take.is_none());
        frame(&mut app, false);

        app.session.song_mode = true;
        app.session.execute("transport.seek", &json!({"tick": 192})).unwrap();
        frame(&mut app, true);
        frame(&mut app, true);
        assert_eq!((app.take, app.session.project.channels.len()), (Some(192.0), channels), "capturing, nothing committed yet");
        frame(&mut app, false);
        let (project, clip) = (app.session.project.clone(), app.session.project.clips.last().cloned().unwrap());
        assert_eq!((project.channels.len(), project.channels.last().unwrap().name.as_str(), clip.start), (channels + 1, "Take 1", 192));
        assert!(app.take.is_none() && app.status.is_empty());

        // Disarming Record ends a take too.
        frame(&mut app, true);
        app.recording = false;
        app.record_audio();
        assert_eq!(app.session.project.channels.len(), channels + 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_dropped_soundfont_gets_its_player_and_a_dropped_project_asks_about_unsaved_work() {
        /// A file as the windowing backend hands it over: only its path is asked for.
        #[derive(Debug)]
        struct Dropped(std::path::PathBuf);

        impl egui::DroppedFile for Dropped {
            fn path(&self) -> &std::path::Path {
                &self.0
            }

            fn bytes(&self) -> Result<Vec<u8>, String> {
                Err("not read".into())
            }
        }

        let mut app = LoopcraftApp::new(Session::default());
        let ctx = egui::Context::default();
        let drop = |app: &mut LoopcraftApp, path: &str| {
            let file: egui::DroppedFileHandle = std::sync::Arc::new(Dropped(path.into()));
            ctx.begin_pass(egui::RawInput { dropped_files: vec![file], ..Default::default() });
            app.dropped_files(&ctx);
            // No renderer to hand the font atlas to.
            ctx.end_pass().textures_delta.clear();
        };
        // As out of the browser: a SoundFont is no sample to decode. (The file is not there: the channel waits for it.)
        drop(&mut app, "Grand Piano.SF2");
        let added = app.session.project.channels.last().unwrap();
        assert_eq!((added.plugin.kind, added.name.as_str(), added.plugin.sample.as_str()), (PluginKind::SoundFont, "Grand Piano", "Grand Piano.SF2"));
        // A project is asked about first: the question holds the command that would open it.
        let project = app.session.project.clone();
        drop(&mut app, "another song.loopproj");
        let asked = matches!(&app.confirm, Some(Confirm::Unsaved(then, params)) if then == "file.open" && params["path"] == "another song.loopproj");
        assert!(asked && app.session.project == project && app.session.dirty, "{}", app.status);
    }

    #[test]
    fn with_context_installs_fonts_so_the_first_pass_draws_the_workspace() {
        let ctx = egui::Context::default();
        let app = LoopcraftApp::new(Session::default()).with_context(&ctx);
        assert!(app.styled && app.fonts_ready);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            // Fonts installed before the first pass are active on pass 0 (including custom families).
            let galley = ui.ctx().fonts_mut(|f| f.layout_no_wrap("LoopCraft".into(), t::display(14.0), t::TEXT()));
            assert!(galley.size().x > 0.0);
        });
        assert!(!output.textures_delta.set.is_empty());
        // No renderer to hand the font atlas to.
        output.textures_delta.clear();
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub mod updates;
