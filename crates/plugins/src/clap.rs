//! CLAP: plugin files, the copies made of their plugins, and how the render plays them.
//!
//! A [`Library`] is one loaded `.clap` file and lists the plugins it offers; it is shared by every
//! copy made of them and let go with the last. An [`Instance`] is one copy, made, set up, saved
//! and shown on the main thread ([`crate::main_thread`]); the render plays it through [`Clap`],
//! which the audio thread calls. Every call into the plugin's code runs under the crash guard.

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use clap_sys::audio_buffer::clap_audio_buffer;
use clap_sys::entry::clap_plugin_entry;
use clap_sys::events::{
    CLAP_CORE_EVENT_SPACE_ID, CLAP_EVENT_MIDI, CLAP_EVENT_NOTE_EXPRESSION, CLAP_EVENT_NOTE_OFF, CLAP_EVENT_NOTE_ON, CLAP_NOTE_EXPRESSION_PRESSURE,
    clap_event_header, clap_event_midi, clap_event_note, clap_event_note_expression, clap_input_events, clap_output_events,
};
use clap_sys::ext::audio_ports::{CLAP_EXT_AUDIO_PORTS, clap_audio_port_info, clap_plugin_audio_ports};
use clap_sys::ext::gui::{CLAP_EXT_GUI, clap_host_gui, clap_plugin_gui, clap_window, clap_window_handle};
use clap_sys::ext::latency::{CLAP_EXT_LATENCY, clap_host_latency, clap_plugin_latency};
use clap_sys::ext::params::{CLAP_EXT_PARAMS, clap_host_params};
use clap_sys::ext::state::{CLAP_EXT_STATE, clap_plugin_state};
use clap_sys::ext::thread_check::{CLAP_EXT_THREAD_CHECK, clap_host_thread_check};
use clap_sys::factory::plugin_factory::{CLAP_PLUGIN_FACTORY_ID, clap_plugin_factory};
use clap_sys::host::clap_host;
use clap_sys::plugin::clap_plugin;
use clap_sys::process::clap_process;
use clap_sys::stream::{clap_istream, clap_ostream};
use clap_sys::version::{CLAP_VERSION, clap_version_is_compatible};
use loopcraft_audio::hosted::{Note, Plugin as Played, Touch};

use crate::{guard, main_thread};

/// A plugin a file offers.
#[derive(Clone, Debug)]
pub struct Descriptor {
    pub id: String,
    pub name: String,
    pub vendor: String,
    /// It plays notes; else it is an effect.
    pub instrument: bool,
}

/// One loaded plugin file.
pub struct Library {
    entry: *const clap_plugin_entry,
    factory: *const clap_plugin_factory,
    pub path: PathBuf,
    pub plugins: Vec<Descriptor>,
    /// `None` for a plugin that is part of this program (a test's).
    _module: Option<libloading::Library>,
    crashed: AtomicU32,
}

// SAFETY: the entry and the factory are tables the plugin never changes, and CLAP lets a host call
// the factory from any thread.
unsafe impl Send for Library {}
// SAFETY: as above.
unsafe impl Sync for Library {}

/// The files loaded now, by path: a second copy of one of their plugins shares the file.
static LIBRARIES: Mutex<Vec<(PathBuf, Weak<Library>)>> = Mutex::new(Vec::new());

/// The text behind a C string the plugin gave; empty for none.
///
/// # Safety
/// `text` is null or a NUL-terminated string that outlives the call.
unsafe fn text(text: *const c_char) -> String {
    if text.is_null() { String::new() } else { unsafe { CStr::from_ptr(text) }.to_string_lossy().into_owned() }
}

impl Library {
    /// The plugin file at `path`, loaded now or shared with the copies that loaded it before.
    pub fn open(path: &Path) -> Result<Arc<Library>, String> {
        let mut open = LIBRARIES.lock().unwrap_or_else(PoisonError::into_inner);
        open.retain(|(_, lib)| lib.strong_count() > 0);
        if let Some(lib) = open.iter().find(|(at, _)| at == path).and_then(|(_, lib)| lib.upgrade()) {
            return Ok(lib);
        }
        // SAFETY: loading a plugin runs its initialisers: that is what loading it means. It runs
        // under the guard, and `clap_entry` is the table every CLAP file exports by that name.
        let lib = guard::call(|| unsafe {
            let module = libloading::Library::new(module_file(path)).map_err(|e| format!("{}: {e}", path.display()))?;
            let entry = *module.get::<*const clap_plugin_entry>(b"clap_entry\0").map_err(|_| format!("{} is no CLAP plugin", path.display()))?;
            Library::with_entry(entry, path, Some(module))
        })
        .map_err(|code| format!("{} crashed as it loaded: {}", path.display(), guard::describe(code)))??;
        open.push((path.to_path_buf(), Arc::downgrade(&lib)));
        Ok(lib)
    }

    /// The plugins `entry` offers, as the file at `path`.
    ///
    /// # Safety
    /// `entry` is null or a `clap_plugin_entry` that outlives `module` (for `None`, the program).
    pub unsafe fn with_entry(entry: *const clap_plugin_entry, path: &Path, module: Option<libloading::Library>) -> Result<Arc<Library>, String> {
        // SAFETY: the caller vouches for `entry`; what it points to is the plugin's to keep valid.
        unsafe {
            if entry.is_null() || !clap_version_is_compatible((*entry).clap_version) {
                return Err(format!("{} is for another version of CLAP", path.display()));
            }
            let at = CString::new(path.to_string_lossy().as_bytes()).unwrap_or_default();
            if !(*entry).init.is_some_and(|init| init(at.as_ptr())) {
                return Err(format!("{} would not start", path.display()));
            }
            let factory = (*entry).get_factory.map_or(ptr::null(), |get| get(CLAP_PLUGIN_FACTORY_ID.as_ptr())).cast::<clap_plugin_factory>();
            if factory.is_null() {
                (*entry).deinit.inspect(|deinit| deinit());
                return Err(format!("{} offers no plugins", path.display()));
            }
            let count = (*factory).get_plugin_count.map_or(0, |count| count(factory)).min(1024);
            let mut plugins = Vec::new();
            for i in 0..count {
                let Some(d) = (*factory).get_plugin_descriptor.map(|get| get(factory, i)).filter(|d| !d.is_null()) else { continue };
                let mut features = Vec::new();
                let mut at = (*d).features;
                while !at.is_null() && !(*at).is_null() && features.len() < 64 {
                    features.push(text(*at));
                    at = at.add(1);
                }
                let id = text((*d).id);
                if id.is_empty() {
                    continue;
                }
                plugins.push(Descriptor { id, name: text((*d).name), vendor: text((*d).vendor), instrument: features.iter().any(|f| f == "instrument") });
            }
            Ok(Arc::new(Library { entry, factory, path: path.to_path_buf(), plugins, _module: module, crashed: AtomicU32::new(0) }))
        }
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        let entry = self.entry;
        // SAFETY: the last copy of its plugins is gone; `deinit` is the entry's own.
        let ended = self.crashed.load(Ordering::Acquire) == 0 && guard::call(|| unsafe { (*entry).deinit.inspect(|deinit| deinit()) }).is_ok();
        // A file whose code crashed stays loaded, as the crash left it: unloading it could run more of it.
        if !ended {
            std::mem::forget(self._module.take());
        }
    }
}

/// The file the system loads for the plugin at `path`: on macOS a bundle's executable.
fn module_file(path: &Path) -> PathBuf {
    if cfg!(target_os = "macos") && path.is_dir() {
        let name = path.file_stem().unwrap_or_default();
        return path.join("Contents").join("MacOS").join(name);
    }
    path.to_path_buf()
}

/// The folders CLAP plugins are installed in, the user's first, and those `CLAP_PATH` names.
pub fn folders() -> Vec<PathBuf> {
    let mut v = Vec::new();
    let env = |name: &str| std::env::var_os(name).map(PathBuf::from);
    if cfg!(windows) {
        v.extend(env("LOCALAPPDATA").map(|dir| dir.join("Programs").join("Common").join("CLAP")));
        v.extend(env("COMMONPROGRAMFILES").map(|dir| dir.join("CLAP")));
    } else if cfg!(target_os = "macos") {
        v.extend(env("HOME").map(|home| home.join("Library/Audio/Plug-Ins/CLAP")));
        v.push(PathBuf::from("/Library/Audio/Plug-Ins/CLAP"));
    } else {
        v.extend(env("HOME").map(|home| home.join(".clap")));
        v.extend(["/usr/lib/clap", "/usr/local/lib/clap"].map(PathBuf::from));
    }
    if let Some(more) = std::env::var_os("CLAP_PATH") {
        v.extend(std::env::split_paths(&more).filter(|dir| dir.is_absolute()));
    }
    v
}

/// The CLAP plugins in `folders` and the folders under them (a macOS bundle is not looked inside).
pub fn files(folders: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut open: Vec<(PathBuf, usize)> = folders.iter().map(|dir| (dir.clone(), 0)).collect();
    while let Some((dir, depth)) = open.pop() {
        for item in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = item.path();
            let clap = path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("clap"));
            if clap && (path.is_file() || (cfg!(target_os = "macos") && path.is_dir())) {
                out.push(path);
            } else if path.is_dir() && depth < 8 {
                open.push((path, depth + 1));
            }
        }
    }
    out.sort();
    out
}

/// What the plugin's calls into the host leave for the main thread.
#[derive(Default)]
struct HostData {
    /// It asked to be called on the main thread (`request_callback`).
    callback: AtomicBool,
    /// Its editor asked for this size.
    resize: Mutex<Option<(u32, u32)>>,
}

static HOST_NAME: &CStr = c"LoopCraft";
static HOST_VENDOR: &CStr = c"Storyteller";
static HOST_URL: &CStr = c"https://getartcraft.com/apps/loopcraft";
static HOST_VERSION: &CStr = c"0.1";

/// What the host offers the plugin, by extension id.
///
/// # Safety
/// Called by the plugin with `id` null or a NUL-terminated string.
unsafe extern "C" fn host_extension(_host: *const clap_host, id: *const c_char) -> *const c_void {
    if id.is_null() {
        return ptr::null();
    }
    // SAFETY: as the function says.
    let id = unsafe { CStr::from_ptr(id) };
    if id == CLAP_EXT_THREAD_CHECK {
        return (&raw const THREAD_CHECK).cast();
    }
    if id == CLAP_EXT_GUI {
        return (&raw const GUI).cast();
    }
    if id == CLAP_EXT_LATENCY {
        return (&raw const LATENCY).cast();
    }
    if id == CLAP_EXT_PARAMS {
        return (&raw const PARAMS).cast();
    }
    ptr::null()
}

/// The host's own data behind `host`.
///
/// # Safety
/// `host` is one of ours: its `host_data` is the [`HostData`] of a live [`Instance`].
unsafe fn data<'a>(host: *const clap_host) -> &'a HostData {
    // SAFETY: as the function says.
    unsafe { &*(*host).host_data.cast::<HostData>() }
}

unsafe extern "C" fn host_request_callback(host: *const clap_host) {
    // SAFETY: the plugin calls back with the host it was given.
    unsafe { data(host) }.callback.store(true, Ordering::Release);
    crate::wake();
}

unsafe extern "C" fn host_nothing(_host: *const clap_host) {}

thread_local! {
    /// The thread is rendering audio: what CLAP's thread check asks.
    pub(crate) static AUDIO: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

unsafe extern "C" fn is_main_thread(_host: *const clap_host) -> bool {
    main_thread::here() && !AUDIO.with(std::cell::Cell::get)
}

unsafe extern "C" fn is_audio_thread(_host: *const clap_host) -> bool {
    AUDIO.with(std::cell::Cell::get)
}

static THREAD_CHECK: clap_host_thread_check = clap_host_thread_check { is_main_thread: Some(is_main_thread), is_audio_thread: Some(is_audio_thread) };

unsafe extern "C" fn gui_request_resize(host: *const clap_host, width: u32, height: u32) -> bool {
    // SAFETY: the plugin calls back with the host it was given.
    *unsafe { data(host) }.resize.lock().unwrap_or_else(PoisonError::into_inner) = Some((width, height));
    crate::wake();
    true
}

unsafe extern "C" fn gui_yes(_host: *const clap_host) -> bool {
    true
}

unsafe extern "C" fn gui_closed(_host: *const clap_host, _destroyed: bool) {}

static GUI: clap_host_gui = clap_host_gui {
    resize_hints_changed: Some(host_nothing),
    request_resize: Some(gui_request_resize),
    request_show: Some(gui_yes),
    request_hide: Some(gui_yes),
    closed: Some(gui_closed),
};

static LATENCY: clap_host_latency = clap_host_latency { changed: Some(host_nothing) };

unsafe extern "C" fn params_rescan(_host: *const clap_host, _flags: u32) {}
unsafe extern "C" fn params_clear(_host: *const clap_host, _id: u32, _flags: u32) {}

static PARAMS: clap_host_params = clap_host_params { rescan: Some(params_rescan), clear: Some(params_clear), request_flush: Some(host_nothing) };

/// One copy of a plugin, set up to play at one rate.
pub struct Instance {
    lib: Arc<Library>,
    plugin: *const clap_plugin,
    gui: *const clap_plugin_gui,
    state: *const clap_plugin_state,
    /// Kept alive for the plugin, which holds pointers to them.
    _host: Box<clap_host>,
    data: Box<HostData>,
    pub name: String,
    /// Channels of its main input and output, read as it was set up (0: none).
    ins: usize,
    outs: usize,
    /// The exception code of the crash that stopped it; 0 while it runs.
    crashed: AtomicU32,
    /// It was activated (and is deactivated before it goes).
    active: AtomicBool,
    /// The frames it said it delays its sound by, as it was activated.
    latency: AtomicU32,
    /// Its editor, while it shows (main thread).
    pub(crate) editor: Mutex<Option<crate::editor::Window>>,
}

// SAFETY: CLAP has a copy called from the main thread and the audio thread; which call is made on
// which is kept to here (main thread through `main_thread`, audio through `Clap`).
unsafe impl Send for Instance {}
// SAFETY: as above.
unsafe impl Sync for Instance {}

/// The copies alive now, by the handle the interface names them by ([`Played::handle`]).
static INSTANCES: Mutex<Vec<(u64, Weak<Instance>)>> = Mutex::new(Vec::new());
static NEXT: AtomicU64 = AtomicU64::new(1);

/// The copy named `handle`, while it is alive.
pub(crate) fn instance(handle: u64) -> Option<Arc<Instance>> {
    INSTANCES.lock().unwrap_or_else(PoisonError::into_inner).iter().find(|(h, _)| *h == handle).and_then(|(_, i)| i.upgrade())
}

/// The copies alive now.
pub(crate) fn instances() -> Vec<Arc<Instance>> {
    let mut all = INSTANCES.lock().unwrap_or_else(PoisonError::into_inner);
    all.retain(|(_, i)| i.strong_count() > 0);
    all.iter().filter_map(|(_, i)| i.upgrade()).collect()
}

impl Instance {
    /// Makes a copy of plugin `id` of `lib`, in `state` (its defaults for none), set up to play at
    /// `rate` in blocks of at most `max_block`. Main thread.
    pub fn new(lib: &Arc<Library>, id: &str, state: &[u8], rate: f32, max_block: usize) -> Result<Instance, String> {
        let name = lib.plugins.iter().find(|d| d.id == id).map_or_else(|| id.to_string(), |d| d.name.clone());
        let data = Box::new(HostData::default());
        let host = Box::new(clap_host {
            clap_version: CLAP_VERSION,
            host_data: (&raw const *data).cast_mut().cast(),
            name: HOST_NAME.as_ptr(),
            vendor: HOST_VENDOR.as_ptr(),
            url: HOST_URL.as_ptr(),
            version: HOST_VERSION.as_ptr(),
            get_extension: Some(host_extension),
            request_restart: Some(host_nothing),
            request_process: Some(host_nothing),
            request_callback: Some(host_request_callback),
        });
        let cid = CString::new(id).map_err(|_| format!("{id} is no plugin id"))?;
        let factory = lib.factory;
        let stopped = |code| {
            lib.crashed.store(code, Ordering::Release);
            format!("{name} crashed as it started: {}", guard::describe(code))
        };
        // SAFETY: the factory is the file's; `host` and `cid` outlive the call, and the host
        // outlives the plugin (it is kept in the instance, which destroys the plugin first).
        let plugin =
            guard::call(|| unsafe { (*factory).create_plugin.map_or(ptr::null(), |create| create(factory, &*host, cid.as_ptr())) }).map_err(stopped)?;
        if plugin.is_null() {
            return Err(format!("{} has no plugin {id}", lib.path.display()));
        }
        // SAFETY: a plugin the factory made, used as CLAP says: init first, then its extensions.
        let (ok, gui, state_ext, ports) = guard::call(|| unsafe {
            let ok = (*plugin).init.is_some_and(|init| init(plugin));
            let ext = |id: &CStr| (*plugin).get_extension.map_or(ptr::null(), |get| get(plugin, id.as_ptr()));
            (
                ok,
                ext(CLAP_EXT_GUI).cast::<clap_plugin_gui>(),
                ext(CLAP_EXT_STATE).cast::<clap_plugin_state>(),
                ext(CLAP_EXT_AUDIO_PORTS).cast::<clap_plugin_audio_ports>(),
            )
        })
        .map_err(stopped)?;
        let mut made = Instance {
            lib: lib.clone(),
            plugin,
            gui,
            state: state_ext,
            _host: host,
            data,
            name,
            ins: 2,
            outs: 2,
            crashed: AtomicU32::new(0),
            active: AtomicBool::new(false),
            latency: AtomicU32::new(0),
            editor: Mutex::new(None),
        };
        if !ok {
            return Err(format!("{} would not start", made.name));
        }
        if !state.is_empty() && !made.load(state) {
            log::warn!("{} did not take its saved state: it starts from its defaults", made.name);
        }
        (made.ins, made.outs) = made.channels(ports);
        let max = u32::try_from(max_block).unwrap_or(u32::MAX);
        // SAFETY: an initialised plugin, not active yet.
        let active = made.call(|plugin| unsafe { (*plugin).activate.is_some_and(|activate| activate(plugin, f64::from(rate), 1, max)) })?;
        if !active {
            return Err(format!("{} would not play at {rate} Hz", made.name));
        }
        made.active.store(true, Ordering::Release);
        // What it delays its sound by is asked once it is active, on the main thread (CLAP's rule).
        // SAFETY: the plugin's own extension, as CLAP says.
        let frames = made
            .call(|plugin| unsafe {
                let latency = (*plugin).get_extension.map_or(ptr::null(), |get| get(plugin, CLAP_EXT_LATENCY.as_ptr())).cast::<clap_plugin_latency>();
                latency.as_ref().and_then(|latency| latency.get).map_or(0, |get| get(plugin))
            })
            .unwrap_or(0);
        made.latency.store(frames, Ordering::Release);
        Ok(made)
    }

    /// Calls into the plugin under the guard; once it crashed, never again.
    fn call<R>(&self, f: impl FnOnce(*const clap_plugin) -> R) -> Result<R, String> {
        if let Some(code) = self.crash() {
            return Err(format!("{} was stopped after {}", self.name, guard::describe(code)));
        }
        let plugin = self.plugin;
        guard::call(|| f(plugin)).map_err(|code| {
            self.crashed.store(code, Ordering::Release);
            self.lib.crashed.store(code, Ordering::Release);
            log::error!("{} was stopped after {}", self.name, guard::describe(code));
            format!("{} was stopped after {}", self.name, guard::describe(code))
        })
    }

    /// The exception code of the crash that stopped it.
    pub fn crash(&self) -> Option<u32> {
        Some(self.crashed.load(Ordering::Acquire)).filter(|code| *code != 0)
    }

    /// Channels of its main input and output (stereo for a plugin that does not say). Main thread, inactive.
    fn channels(&self, ports: *const clap_plugin_audio_ports) -> (usize, usize) {
        let count = |input: bool| {
            // SAFETY: the plugin's own extension, asked as CLAP says; `info` is plain data it fills.
            self.call(|plugin| unsafe {
                let Some(ports) = ports.as_ref() else { return 2 };
                if ports.count.map_or(0, |count| count(plugin, input)) == 0 {
                    return 0;
                }
                let mut info: clap_audio_port_info = std::mem::zeroed();
                if ports.get.is_some_and(|get| get(plugin, 0, input, &mut info)) { (info.channel_count as usize).min(64) } else { 2 }
            })
            .unwrap_or(0)
        };
        (count(true), count(false))
    }

    /// Its state as it saves it. Main thread.
    pub fn save(&self) -> Option<Vec<u8>> {
        unsafe extern "C" fn write(stream: *const clap_ostream, buffer: *const c_void, size: u64) -> i64 {
            // SAFETY: `ctx` is the `Vec` below; the plugin hands `size` bytes at `buffer`.
            unsafe {
                let out = &mut *(*stream).ctx.cast::<Vec<u8>>();
                let size = usize::try_from(size).unwrap_or(0).min(loopcraft_project::hosted::MAX_STATE.saturating_sub(out.len()));
                if buffer.is_null() || size == 0 {
                    return if size == 0 { 0 } else { -1 };
                }
                out.extend_from_slice(std::slice::from_raw_parts(buffer.cast::<u8>(), size));
                size as i64
            }
        }
        let state = self.state;
        if state.is_null() {
            return None;
        }
        let mut out: Vec<u8> = Vec::new();
        let stream = clap_ostream { ctx: (&raw mut out).cast(), write: Some(write) };
        // SAFETY: the plugin's own extension, on the main thread; `stream` outlives the call.
        let saved = self.call(|plugin| unsafe { (*state).save.is_some_and(|save| save(plugin, &stream)) }).unwrap_or(false);
        saved.then_some(out)
    }

    /// Sets its state to `bytes`, as it once saved it. Main thread.
    fn load(&self, bytes: &[u8]) -> bool {
        struct Reader<'a>(&'a [u8]);
        unsafe extern "C" fn read(stream: *const clap_istream, buffer: *mut c_void, size: u64) -> i64 {
            // SAFETY: `ctx` is the `Reader` below; the plugin has room for `size` bytes at `buffer`.
            unsafe {
                let reader = &mut *(*stream).ctx.cast::<Reader>();
                let n = usize::try_from(size).unwrap_or(usize::MAX).min(reader.0.len());
                if buffer.is_null() {
                    return -1;
                }
                let (now, rest) = reader.0.split_at(n);
                ptr::copy_nonoverlapping(now.as_ptr(), buffer.cast::<u8>(), n);
                reader.0 = rest;
                n as i64
            }
        }
        let state = self.state;
        if state.is_null() {
            return false;
        }
        let mut reader = Reader(bytes);
        let stream = clap_istream { ctx: (&raw mut reader).cast(), read: Some(read) };
        // SAFETY: the plugin's own extension, on the main thread; `stream` outlives the call.
        self.call(|plugin| unsafe { (*state).load.is_some_and(|load| load(plugin, &stream)) }).unwrap_or(false)
    }

    /// What it asked the main thread for since the last time: its callback, a new editor size. Main thread.
    pub(crate) fn idle(&self) {
        if self.data.callback.swap(false, Ordering::AcqRel) {
            // SAFETY: what it asked for, on the main thread.
            let _ = self.call(|plugin| unsafe { (*plugin).on_main_thread.inspect(|f| f(plugin)) });
        }
        let resize = self.data.resize.lock().unwrap_or_else(PoisonError::into_inner).take();
        let mut editor = self.editor.lock().unwrap_or_else(PoisonError::into_inner);
        if let (Some((width, height)), Some(window)) = (resize, editor.as_mut()) {
            let gui = self.gui;
            // SAFETY: its own editor extension, on the main thread, while the editor shows.
            if self.call(|plugin| unsafe { (*gui).set_size.is_some_and(|set| set(plugin, width, height)) }).unwrap_or(false) {
                window.resize(width, height);
            }
        }
        // Closed by the user, or stopped by a crash: the editor goes.
        if editor.as_ref().is_some_and(|window| window.closed() || self.crash().is_some()) {
            drop(editor);
            self.close_editor();
        }
    }

    /// Whether it has an editor the host can show here.
    pub fn has_editor(&self) -> bool {
        let gui = self.gui;
        // SAFETY: its own editor extension, on the main thread.
        !gui.is_null()
            && self
                .call(|plugin| unsafe {
                    let supported = |floating| (*gui).is_api_supported.is_some_and(|f| f(plugin, crate::editor::API.as_ptr(), floating));
                    (crate::editor::EMBEDS && supported(false)) || supported(true)
                })
                .unwrap_or(false)
    }

    /// Shows its editor, in a window of the host's where it can be embedded, else in its own. Main thread.
    pub fn open_editor(&self, title: &str) -> Result<(), String> {
        if self.editor.lock().unwrap_or_else(PoisonError::into_inner).as_ref().is_some_and(|window| !window.closed()) {
            self.editor.lock().unwrap_or_else(PoisonError::into_inner).as_ref().inspect(|window| window.raise());
            return Ok(());
        }
        self.close_editor();
        let gui = self.gui;
        if gui.is_null() {
            return Err(format!("{} has no editor", self.name));
        }
        let api = crate::editor::API.as_ptr();
        // SAFETY: its own editor extension, on the main thread, as CLAP orders the calls: create,
        // scale, size, parent, show.
        let floating = !self.call(|plugin| unsafe { crate::editor::EMBEDS && (*gui).is_api_supported.is_some_and(|f| f(plugin, api, false)) })?;
        // SAFETY: as above.
        let made = self.call(|plugin| unsafe { (*gui).create.is_some_and(|create| create(plugin, api, floating)) })?;
        if !made {
            return Err(format!("{} could not make its editor", self.name));
        }
        if floating {
            let title = CString::new(title).unwrap_or_default();
            // SAFETY: as above; `title` outlives the calls.
            self.call(|plugin| unsafe {
                (*gui).suggest_title.inspect(|f| f(plugin, title.as_ptr()));
                (*gui).show.map(|f| f(plugin));
            })?;
            return Ok(());
        }
        let (mut width, mut height) = (640u32, 480u32);
        let scale = crate::editor::scale();
        // SAFETY: as above.
        let resizable = self.call(|plugin| unsafe {
            (*gui).set_scale.map(|f| f(plugin, scale));
            (*gui).get_size.map(|f| f(plugin, &mut width, &mut height));
            (*gui).can_resize.is_some_and(|f| f(plugin))
        })?;
        let window = crate::editor::Window::open(title, width.clamp(16, 8192), height.clamp(16, 8192), resizable)?;
        let parent = clap_window { api, specific: clap_window_handle { win32: window.handle() } };
        // SAFETY: as above; `parent` names a window that outlives the editor in it.
        let parented = self.call(|plugin| unsafe { (*gui).set_parent.is_some_and(|f| f(plugin, &parent)) })?;
        if !parented {
            // SAFETY: as above.
            let _ = self.call(|plugin| unsafe { (*gui).destroy.inspect(|f| f(plugin)) });
            return Err(format!("{} would not show its editor in a window of ours", self.name));
        }
        // SAFETY: as above.
        self.call(|plugin| unsafe { (*gui).show.map(|f| f(plugin)) })?;
        window.show();
        *self.editor.lock().unwrap_or_else(PoisonError::into_inner) = Some(window);
        Ok(())
    }

    pub fn editor_open(&self) -> bool {
        self.editor.lock().unwrap_or_else(PoisonError::into_inner).as_ref().is_some_and(|window| !window.closed())
    }

    /// Takes its editor down, and the window it was in. Main thread.
    pub fn close_editor(&self) {
        let Some(_window) = self.editor.lock().unwrap_or_else(PoisonError::into_inner).take() else { return };
        let gui = self.gui;
        // SAFETY: its own editor extension, on the main thread, while the editor exists.
        let _ = self.call(|plugin| unsafe {
            (*gui).hide.map(|f| f(plugin));
            (*gui).destroy.inspect(|f| f(plugin));
        });
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        self.close_editor();
        // SAFETY: the last use of the plugin, on the main thread ([`Clap`] posts it there): it is
        // deactivated and destroyed as CLAP orders. One that crashed is left as it is.
        let active = self.active.load(Ordering::Acquire);
        let _ = self.call(|plugin| unsafe {
            if active {
                (*plugin).deactivate.inspect(|f| f(plugin));
            }
            (*plugin).destroy.inspect(|f| f(plugin));
        });
    }
}

/// A copy of a CLAP plugin as the render plays it.
pub struct Clap {
    instance: Option<Arc<Instance>>,
    handle: u64,
    instrument: bool,
    processing: bool,
    steady: i64,
    notes: Vec<clap_event_note>,
    /// Poly pressure, as note expressions; channel pressure and the pitch wheel, as MIDI.
    pressures: Vec<clap_event_note_expression>,
    midi: Vec<clap_event_midi>,
    order: Vec<*const clap_event_header>,
    /// The sound handed to an effect, and room for channels past the two the render has.
    input: Vec<Vec<f32>>,
    extra: Vec<Vec<f32>>,
    in_ptrs: Vec<*mut f32>,
    out_ptrs: Vec<*mut f32>,
}

// SAFETY: the pointers it holds point into its own buffers and its instance, used only by the one
// thread that holds it.
unsafe impl Send for Clap {}

/// Makes a copy of plugin `id` of the file at `path` for the render. Any thread: the making itself
/// is done on the main thread.
pub fn load(path: &Path, id: &str, state: &[u8], rate: f32, max_block: usize) -> Result<Box<dyn Played>, String> {
    let (path, id, state) = (path.to_path_buf(), id.to_string(), state.to_vec());
    main_thread::run(move || {
        let lib = Library::open(&path)?;
        let instrument = lib.plugins.iter().find(|d| d.id == id).is_some_and(|d| d.instrument);
        let instance = Instance::new(&lib, &id, &state, rate, max_block)?;
        Ok(Box::new(Clap::new(instance, instrument, max_block)) as Box<dyn Played>)
    })?
}

impl Clap {
    fn new(instance: Instance, instrument: bool, max_block: usize) -> Clap {
        let (ins, outs) = (instance.ins, instance.outs);
        let handle = NEXT.fetch_add(1, Ordering::Relaxed);
        let instance = Arc::new(instance);
        INSTANCES.lock().unwrap_or_else(PoisonError::into_inner).push((handle, Arc::downgrade(&instance)));
        let room = |n: usize| (0..n).map(|_| vec![0.0; max_block]).collect::<Vec<_>>();
        Clap {
            instance: Some(instance),
            handle,
            instrument,
            processing: false,
            steady: 0,
            notes: Vec::with_capacity(512),
            pressures: Vec::with_capacity(512),
            midi: Vec::with_capacity(512),
            order: Vec::with_capacity(512),
            input: room(ins),
            extra: room(outs.saturating_sub(2)),
            in_ptrs: Vec::with_capacity(ins),
            out_ptrs: Vec::with_capacity(outs),
        }
    }
}

/// Channel pressure or the pitch wheel as a MIDI 1.0 message on the first MIDI channel.
fn midi(n: &Note) -> [u8; 3] {
    match n.touch {
        Touch::Bend => {
            let wheel = ((n.vel.clamp(-1.0, 1.0) + 1.0) * 8192.0).round().min(16383.0) as u16;
            [0xE0, (wheel & 0x7F) as u8, (wheel >> 7) as u8]
        }
        _ => [0xD0, (n.vel.clamp(0.0, 1.0) * 127.0).round() as u8, 0],
    }
}

unsafe extern "C" fn events_size(list: *const clap_input_events) -> u32 {
    // SAFETY: `ctx` is the `Clap::order` of the process call that handed the list over.
    unsafe { (*(*list).ctx.cast::<Vec<*const clap_event_header>>()).len() as u32 }
}

unsafe extern "C" fn events_get(list: *const clap_input_events, index: u32) -> *const clap_event_header {
    // SAFETY: as above.
    let order = unsafe { &*(*list).ctx.cast::<Vec<*const clap_event_header>>() };
    order.get(index as usize).copied().unwrap_or(ptr::null())
}

unsafe extern "C" fn events_out(_list: *const clap_output_events, _event: *const clap_event_header) -> bool {
    true
}

static NO_EVENTS_OUT: clap_output_events = clap_output_events { ctx: ptr::null_mut(), try_push: Some(events_out) };

impl Played for Clap {
    fn process(&mut self, notes: &[Note], l: &mut [f32], r: &mut [f32]) {
        let Some(instance) = self.instance.as_ref().filter(|i| i.crash().is_none()) else {
            if self.instrument {
                l.fill(0.0);
                r.fill(0.0);
            }
            return;
        };
        let frames = l.len().min(r.len()).min(self.input.first().map_or(usize::MAX, Vec::len)).min(self.extra.first().map_or(usize::MAX, Vec::len));
        if frames == 0 {
            return;
        }
        AUDIO.with(|audio| audio.set(true));
        if !self.processing {
            // SAFETY: an active plugin, on the thread that renders it.
            self.processing = instance.call(|plugin| unsafe { (*plugin).start_processing.is_none_or(|start| start(plugin)) }).unwrap_or(false);
        }
        self.notes.clear();
        self.pressures.clear();
        self.midi.clear();
        let header = |n: &Note, size: usize, type_| clap_event_header { size: size as u32, time: n.at, space_id: CLAP_CORE_EVENT_SPACE_ID, type_, flags: 0 };
        let key = |n: &Note| i16::from(n.key.min(127));
        let notes = notes.iter().filter(|n| (n.at as usize) < frames);
        for n in notes.clone() {
            match n.touch {
                Touch::Key => self.notes.push(clap_event_note {
                    header: header(n, size_of::<clap_event_note>(), if n.vel > 0.0 { CLAP_EVENT_NOTE_ON } else { CLAP_EVENT_NOTE_OFF }),
                    note_id: -1,
                    port_index: 0,
                    channel: 0,
                    key: key(n),
                    velocity: f64::from(n.vel.clamp(0.0, 1.0)),
                }),
                Touch::Pressure => self.pressures.push(clap_event_note_expression {
                    header: header(n, size_of::<clap_event_note_expression>(), CLAP_EVENT_NOTE_EXPRESSION),
                    expression_id: CLAP_NOTE_EXPRESSION_PRESSURE,
                    note_id: -1,
                    port_index: 0,
                    channel: 0,
                    key: key(n),
                    value: f64::from(n.vel.clamp(0.0, 1.0)),
                }),
                Touch::ChannelPressure | Touch::Bend => {
                    self.midi.push(clap_event_midi { header: header(n, size_of::<clap_event_midi>(), CLAP_EVENT_MIDI), port_index: 0, data: midi(n) })
                }
            }
        }
        // In the order they were handed over, which is the order they sound in.
        let (mut kept, mut pressed, mut sent) = (self.notes.iter(), self.pressures.iter(), self.midi.iter());
        self.order.clear();
        for n in notes {
            let next = match n.touch {
                Touch::Key => kept.next().map(|e| &raw const e.header),
                Touch::Pressure => pressed.next().map(|e| &raw const e.header),
                Touch::ChannelPressure | Touch::Bend => sent.next().map(|e| &raw const e.header),
            };
            self.order.extend(next);
        }
        let events_in = clap_input_events { ctx: (&raw mut self.order).cast(), size: Some(events_size), get: Some(events_get) };

        // The sound in: the render's two sides, a mono input their mix.
        let ins = self.input.len();
        for (i, side) in self.input.iter_mut().enumerate() {
            match (ins, i) {
                (1, _) => side.iter_mut().zip(l.iter().zip(r.iter())).for_each(|(x, (a, b))| *x = (a + b) * 0.5),
                (_, 0) => side.get_mut(..frames).into_iter().for_each(|x| x.copy_from_slice(&l[..frames])),
                (_, 1) => side.get_mut(..frames).into_iter().for_each(|x| x.copy_from_slice(&r[..frames])),
                _ => side.fill(0.0),
            }
        }
        self.in_ptrs.clear();
        self.in_ptrs.extend(self.input.iter_mut().map(|side| side.as_mut_ptr()));
        let outs = 2 + self.extra.len();
        self.out_ptrs.clear();
        self.out_ptrs.push(l.as_mut_ptr());
        if outs > 1 {
            self.out_ptrs.push(r.as_mut_ptr());
        }
        self.out_ptrs.extend(self.extra.iter_mut().map(|side| side.as_mut_ptr()));
        let declared = instance.outs;
        let buffer = |ptrs: &mut Vec<*mut f32>, channels: usize| clap_audio_buffer {
            data32: ptrs.as_mut_ptr(),
            data64: ptr::null_mut(),
            channel_count: channels as u32,
            latency: 0,
            constant_mask: 0,
        };
        let audio_in = buffer(&mut self.in_ptrs, ins);
        let mut audio_out = buffer(&mut self.out_ptrs, declared.min(outs));
        let process = clap_process {
            steady_time: self.steady,
            frames_count: frames as u32,
            transport: ptr::null(),
            audio_inputs: &audio_in,
            audio_outputs: &mut audio_out,
            audio_inputs_count: u32::from(ins > 0),
            audio_outputs_count: u32::from(declared > 0),
            in_events: &events_in,
            out_events: &NO_EVENTS_OUT,
        };
        if self.instrument || declared == 0 {
            l[..frames].fill(0.0);
            r[..frames].fill(0.0);
        }
        // SAFETY: an active, processing plugin on the render's thread; every buffer and list named
        // in `process` lives until the call returns.
        let done = instance.call(|plugin| unsafe { (*plugin).process.map(|process_block| process_block(plugin, &process)) });
        AUDIO.with(|audio| audio.set(false));
        self.steady = self.steady.saturating_add(frames as i64);
        match done {
            // A mono plugin: both sides hear it.
            Ok(_) if declared == 1 => r[..frames].copy_from_slice(&l[..frames]),
            Ok(_) => {}
            // Stopped: an instrument falls silent, an effect passes what it was handed.
            Err(_) => {
                l[..frames].fill(0.0);
                r[..frames].fill(0.0);
                if !self.instrument && ins > 0 {
                    for (out, side) in [&mut *l, &mut *r].into_iter().zip(self.input.iter().cycle()) {
                        out[..frames].copy_from_slice(&side[..frames]);
                    }
                }
            }
        }
    }

    fn silence(&mut self) {
        let Some(instance) = self.instance.as_ref() else { return };
        if self.processing {
            // SAFETY: the render's thread; stopping lets the plugin drop what it holds.
            let _ = instance.call(|plugin| unsafe { (*plugin).stop_processing.inspect(|stop| stop(plugin)) });
            self.processing = false;
        }
    }

    fn save(&mut self) -> Option<Vec<u8>> {
        let instance = self.instance.clone()?;
        main_thread::run(move || instance.save()).ok().flatten()
    }

    fn handle(&self) -> u64 {
        self.handle
    }

    fn latency(&self) -> usize {
        self.instance.as_ref().map_or(0, |instance| instance.latency.load(Ordering::Acquire) as usize)
    }
}

impl Drop for Clap {
    fn drop(&mut self) {
        self.silence();
        // Deactivated and destroyed on the main thread, where CLAP wants it.
        if let Some(instance) = self.instance.take() {
            main_thread::post(move || drop(instance));
        }
    }
}

/// Keeps `lib` among the files loaded now, by its path: a test's plugins, part of this program.
#[cfg(test)]
pub(crate) fn remember(lib: &Arc<Library>) {
    LIBRARIES.lock().unwrap_or_else(PoisonError::into_inner).push((lib.path.clone(), Arc::downgrade(lib)));
}
