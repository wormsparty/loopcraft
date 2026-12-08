//! VST3: plugin bundles, the copies made of their plugins, and how the render plays them.
//!
//! A [`Module`] is one loaded `.vst3` file and lists the audio classes it offers. An [`Instance`]
//! is one copy: its component (the sound) and its edit controller (the parameters and the editor),
//! connected, set up and shown on the main thread ([`crate::main_thread`]); the render plays it
//! through [`Vst3`] on the audio thread, handing it its notes and the edits its editor made since
//! the last block. Every call into the plugin's code runs under the crash guard.
//!
//! shortcut: VST3 bundles load on Windows and Linux; macOS needs the bundle as a `CFBundleRef`.
//! Add that when a user on macOS asks. The host makes no messages for a plugin whose component
//! and controller talk through the host (`IHostApplication::createInstance`): most do not.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use loopcraft_audio::hosted::{Note, Plugin as Played, Touch};
use vst3::Steinberg::Vst::{
    AudioBusBuffers, AudioBusBuffers__type0, BusDirections_, BusInfo, Event, Event_, Event__type0, IAudioProcessor, IAudioProcessorTrait, IComponent,
    IComponentHandler, IComponentHandlerTrait, IComponentTrait, IConnectionPoint, IConnectionPointTrait, IEditController, IEditControllerTrait, IEventList,
    IEventListTrait, IHostApplication, IHostApplicationTrait, IParamValueQueue, IParamValueQueueTrait, IParameterChanges, IParameterChangesTrait, MediaTypes_,
    NoteOffEvent, NoteOnEvent, ParamID, ParamValue, PolyPressureEvent, ProcessData, ProcessModes_, ProcessSetup, SpeakerArr, SpeakerArrangement, String128,
    SymbolicSampleSizes_, ViewType,
};
use vst3::Steinberg::{
    FUnknown, IBStream, IBStream_, IBStreamTrait, IPlugFrame, IPlugFrameTrait, IPlugView, IPlugViewTrait, IPluginBaseTrait, IPluginFactory, IPluginFactory2,
    IPluginFactory2Trait, IPluginFactoryTrait, PClassInfo, PClassInfo2, TUID, ViewRect, int32, int64, kInvalidArgument, kNotImplemented, kPlatformTypeHWND,
    kResultFalse, kResultOk, kResultTrue, tresult,
};
use vst3::{Class, ComPtr, ComWrapper, Interface};

use crate::{guard, main_thread};

/// An audio class a bundle offers.
#[derive(Clone, Debug)]
pub struct Descriptor {
    /// Its class id, as 32 hex digits.
    pub id: String,
    pub name: String,
    pub vendor: String,
    /// It plays notes; else it is an effect.
    pub instrument: bool,
}

/// One loaded plugin bundle.
pub struct Module {
    /// Its factory, released before the bundle is told it is let go (`None` only then).
    factory: Option<ComPtr<IPluginFactory>>,
    pub path: PathBuf,
    pub plugins: Vec<Descriptor>,
    /// The library, let go after the factory; `None` for a module that is part of this program (a test's).
    library: Option<libloading::Library>,
    crashed: AtomicU32,
}

// SAFETY: a factory may be asked for classes and instances from any thread (VST3's own rule for
// it); the rest is plain data.
unsafe impl Send for Module {}
// SAFETY: as above.
unsafe impl Sync for Module {}

static MODULES: Mutex<Vec<(PathBuf, Weak<Module>)>> = Mutex::new(Vec::new());

/// The text in a fixed C string field of the plugin's.
fn field(chars: &[std::ffi::c_char]) -> String {
    let bytes: Vec<u8> = chars.iter().take_while(|c| **c != 0).map(|c| *c as u8).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// A class id as 32 hex digits, and back.
pub fn hex(cid: &TUID) -> String {
    cid.iter().map(|b| format!("{:02X}", *b as u8)).collect()
}

fn from_hex(text: &str) -> Option<TUID> {
    let mut cid: TUID = [0; 16];
    if text.len() != 32 {
        return None;
    }
    for (i, slot) in cid.iter_mut().enumerate() {
        *slot = u8::from_str_radix(text.get(2 * i..2 * i + 2)?, 16).ok()? as std::ffi::c_char;
    }
    Some(cid)
}

/// The library inside the bundle at `path` that the system loads: a bundle's binary for this
/// system, or the file itself (a bare `.vst3` file on Windows).
fn binary(path: &Path) -> Result<PathBuf, String> {
    if !path.is_dir() {
        return Ok(path.to_path_buf());
    }
    let name = path.file_stem().unwrap_or_default();
    let found = if cfg!(windows) {
        path.join("Contents").join(if cfg!(target_arch = "aarch64") { "arm64-win" } else { "x86_64-win" }).join(path.file_name().unwrap_or_default())
    } else if cfg!(target_os = "linux") || cfg!(target_os = "freebsd") {
        path.join("Contents").join(format!("{}-linux", std::env::consts::ARCH)).join(name).with_extension("so")
    } else {
        return Err(format!("{}: VST3 plugins load on Windows and Linux", path.display()));
    };
    if found.is_file() { Ok(found) } else { Err(format!("{} has no binary for this system", path.display())) }
}

impl Module {
    /// The bundle at `path`, loaded now or shared with the copies that loaded it before.
    pub fn open(path: &Path) -> Result<Arc<Module>, String> {
        let mut open = MODULES.lock().unwrap_or_else(PoisonError::into_inner);
        open.retain(|(_, module)| module.strong_count() > 0);
        if let Some(module) = open.iter().find(|(at, _)| at == path).and_then(|(_, module)| module.upgrade()) {
            return Ok(module);
        }
        let file = binary(path)?;
        // SAFETY: loading a plugin runs its initialisers and its entry functions, by the names
        // every VST3 binary exports them under; all of it under the guard.
        let module = guard::call(|| unsafe {
            let library = libloading::Library::new(&file).map_err(|e| format!("{}: {e}", path.display()))?;
            if cfg!(windows) {
                if let Ok(init) = library.get::<unsafe extern "system" fn() -> bool>(b"InitDll\0") {
                    init();
                }
            } else if let Ok(entry) = library.get::<unsafe extern "C" fn(*mut c_void) -> bool>(b"ModuleEntry\0")
                && !entry(ptr::null_mut())
            {
                return Err(format!("{} would not start", path.display()));
            }
            let get = library
                .get::<unsafe extern "system" fn() -> *mut IPluginFactory>(b"GetPluginFactory\0")
                .map_err(|_| format!("{} is no VST3 plugin", path.display()))?;
            let factory = ComPtr::from_raw(get()).ok_or_else(|| format!("{} offers no plugins", path.display()))?;
            Module::with_factory(factory, path, Some(library))
        })
        .map_err(|code| format!("{} crashed as it loaded: {}", path.display(), guard::describe(code)))??;
        open.push((path.to_path_buf(), Arc::downgrade(&module)));
        Ok(module)
    }

    /// The audio classes `factory` offers, as the bundle at `path`.
    pub fn with_factory(factory: ComPtr<IPluginFactory>, path: &Path, library: Option<libloading::Library>) -> Result<Arc<Module>, String> {
        let second = factory.cast::<IPluginFactory2>();
        // SAFETY: the factory's own listing, with plain structs it fills.
        let plugins = unsafe {
            let count = factory.countClasses().clamp(0, 1024);
            (0..count)
                .filter_map(|i| {
                    let (category, cid, name, vendor, sub) = match &second {
                        Some(second) => {
                            let mut info: PClassInfo2 = std::mem::zeroed();
                            if second.getClassInfo2(i, &mut info) != kResultOk {
                                return None;
                            }
                            (field(&info.category), info.cid, field(&info.name), field(&info.vendor), field(&info.subCategories))
                        }
                        None => {
                            let mut info: PClassInfo = std::mem::zeroed();
                            if factory.getClassInfo(i, &mut info) != kResultOk {
                                return None;
                            }
                            (field(&info.category), info.cid, field(&info.name), String::new(), String::new())
                        }
                    };
                    (category == "Audio Module Class").then(|| Descriptor {
                        id: hex(&cid),
                        name,
                        vendor,
                        instrument: sub.split('|').any(|s| s == "Instrument"),
                    })
                })
                .collect()
        };
        Ok(Arc::new(Module { factory: Some(factory), path: path.to_path_buf(), plugins, library, crashed: AtomicU32::new(0) }))
    }

    /// An object of class `cid` from the factory, as interface `I`.
    fn create<I: Interface>(&self, cid: &TUID) -> Option<ComPtr<I>> {
        let mut object: *mut c_void = ptr::null_mut();
        let factory = self.factory.as_ref()?;
        // SAFETY: the factory makes the object; `ComPtr` takes the reference it hands back.
        let made = guard::call(|| unsafe { factory.createInstance(cid.as_ptr(), I::IID.as_ptr().cast(), &mut object) }).ok()?;
        if made != kResultOk {
            return None;
        }
        // SAFETY: a new reference to an object of interface `I`, as asked.
        unsafe { ComPtr::from_raw(object.cast::<I>()) }
    }
}

impl Drop for Module {
    fn drop(&mut self) {
        let Some(library) = self.library.take() else { return };
        // A bundle whose code crashed stays loaded, its factory too, as the crash left it.
        if self.crashed.load(Ordering::Acquire) != 0 {
            std::mem::forget(self.factory.take());
            std::mem::forget(library);
            return;
        }
        // The factory goes first, then the bundle is told it is let go: a bridged plugin
        // (yabridge) takes its other process down in its exit function, and a reference released
        // after that ends the app.
        let factory = self.factory.take();
        let _ = guard::call(move || drop(factory));
        // SAFETY: the bundle's own exit function, by the name every VST3 binary exports it under.
        let ended = guard::call(|| unsafe {
            let name: &[u8] = if cfg!(windows) { b"ExitDll\0" } else { b"ModuleExit\0" };
            if let Ok(exit) = library.get::<unsafe extern "system" fn() -> bool>(name) {
                exit();
            }
        });
        if ended.is_err() {
            std::mem::forget(library);
        }
    }
}

/// The folders VST3 plugins are installed in, the user's first.
pub fn folders() -> Vec<PathBuf> {
    let mut v = Vec::new();
    let env = |name: &str| std::env::var_os(name).map(PathBuf::from);
    if cfg!(windows) {
        v.extend(env("LOCALAPPDATA").map(|dir| dir.join("Programs").join("Common").join("VST3")));
        v.extend(env("COMMONPROGRAMFILES").map(|dir| dir.join("VST3")));
    } else if cfg!(target_os = "macos") {
        v.extend(env("HOME").map(|home| home.join("Library/Audio/Plug-Ins/VST3")));
        v.push(PathBuf::from("/Library/Audio/Plug-Ins/VST3"));
    } else {
        v.extend(env("HOME").map(|home| home.join(".vst3")));
        v.extend(["/usr/lib/vst3", "/usr/local/lib/vst3"].map(PathBuf::from));
    }
    v
}

/// The VST3 plugins in `folders` and the folders under them (a bundle is not looked inside).
pub fn files(folders: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut open: Vec<(PathBuf, usize)> = folders.iter().map(|dir| (dir.clone(), 0)).collect();
    while let Some((dir, depth)) = open.pop() {
        for item in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = item.path();
            if path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("vst3")) {
                out.push(path);
            } else if path.is_dir() && depth < 8 {
                open.push((path, depth + 1));
            }
        }
    }
    out.sort();
    out
}

thread_local! {
    /// The thread is rendering audio.
    static AUDIO: Cell<bool> = const { Cell::new(false) };
}

/// The host as the plugin sees it.
struct Host;

impl Class for Host {
    type Interfaces = (IHostApplication,);
}

impl IHostApplicationTrait for Host {
    unsafe fn getName(&self, name: *mut String128) -> tresult {
        // SAFETY: the plugin hands room for 128 UTF-16 units.
        let Some(name) = (unsafe { name.as_mut() }) else { return kInvalidArgument };
        name.fill(0);
        for (slot, unit) in name.iter_mut().zip("LoopCraft".encode_utf16()) {
            *slot = unit;
        }
        kResultOk
    }

    unsafe fn createInstance(&self, _cid: *mut TUID, _iid: *mut TUID, obj: *mut *mut c_void) -> tresult {
        // SAFETY: the plugin hands where to put the object.
        if let Some(obj) = unsafe { obj.as_mut() } {
            *obj = ptr::null_mut();
        }
        kNotImplemented
    }
}

/// What the editor changed, for the next block to hand the component: (parameter, value 0..1).
type Edits = Arc<Mutex<Vec<(ParamID, ParamValue)>>>;

/// The host's side of a controller: its editor's edits, on their way to the component.
struct Handler {
    edits: Edits,
}

impl Class for Handler {
    type Interfaces = (IComponentHandler,);
}

/// The most edits held for the next block; past it the oldest are dropped.
const MAX_EDITS: usize = 512;

impl IComponentHandlerTrait for Handler {
    unsafe fn beginEdit(&self, _id: ParamID) -> tresult {
        kResultOk
    }

    unsafe fn performEdit(&self, id: ParamID, value: ParamValue) -> tresult {
        let mut edits = self.edits.lock().unwrap_or_else(PoisonError::into_inner);
        match edits.iter().position(|(at, _)| *at == id) {
            Some(i) => {
                if let Some(edit) = edits.get_mut(i) {
                    edit.1 = value;
                }
            }
            None if edits.len() < MAX_EDITS => edits.push((id, value)),
            None => {}
        }
        kResultOk
    }

    unsafe fn endEdit(&self, _id: ParamID) -> tresult {
        kResultOk
    }

    unsafe fn restartComponent(&self, _flags: int32) -> tresult {
        kResultOk
    }
}

/// A stream over bytes in memory, for states.
struct Stream {
    bytes: RefCell<Vec<u8>>,
    at: Cell<usize>,
}

impl Class for Stream {
    type Interfaces = (IBStream,);
}

impl Stream {
    fn of(bytes: Vec<u8>) -> ComWrapper<Stream> {
        ComWrapper::new(Stream { bytes: RefCell::new(bytes), at: Cell::new(0) })
    }
}

impl IBStreamTrait for Stream {
    unsafe fn read(&self, buffer: *mut c_void, count: int32, read: *mut int32) -> tresult {
        let bytes = self.bytes.borrow();
        let at = self.at.get().min(bytes.len());
        let n = usize::try_from(count).unwrap_or(0).min(bytes.len() - at);
        if buffer.is_null() && n > 0 {
            return kInvalidArgument;
        }
        // SAFETY: the plugin has room for `count` bytes at `buffer`.
        unsafe {
            if let Some(now) = bytes.get(at..at + n) {
                ptr::copy_nonoverlapping(now.as_ptr(), buffer.cast::<u8>(), n);
            }
            if let Some(read) = read.as_mut() {
                *read = n as int32;
            }
        }
        self.at.set(at + n);
        kResultOk
    }

    unsafe fn write(&self, buffer: *mut c_void, count: int32, written: *mut int32) -> tresult {
        let n = usize::try_from(count).unwrap_or(0);
        let mut bytes = self.bytes.borrow_mut();
        let at = self.at.get().min(bytes.len());
        if buffer.is_null() || at + n > loopcraft_project::hosted::MAX_STATE {
            return kInvalidArgument;
        }
        // SAFETY: the plugin hands `count` bytes at `buffer`.
        let new = unsafe { std::slice::from_raw_parts(buffer.cast::<u8>(), n) };
        if bytes.len() < at + n {
            bytes.resize(at + n, 0);
        }
        if let Some(room) = bytes.get_mut(at..at + n) {
            room.copy_from_slice(new);
        }
        self.at.set(at + n);
        // SAFETY: where the plugin wants the count, if anywhere.
        if let Some(written) = unsafe { written.as_mut() } {
            *written = n as int32;
        }
        kResultOk
    }

    unsafe fn seek(&self, pos: int64, mode: int32, result: *mut int64) -> tresult {
        let len = self.bytes.borrow().len() as int64;
        #[allow(clippy::unnecessary_cast)] // C enum is u32 on Unix, i32 on Windows MSVC.
        let base = match mode as u32 {
            m if m == IBStream_::IStreamSeekMode_::kIBSeekSet as u32 => 0,
            m if m == IBStream_::IStreamSeekMode_::kIBSeekCur as u32 => self.at.get() as int64,
            m if m == IBStream_::IStreamSeekMode_::kIBSeekEnd as u32 => len,
            _ => return kInvalidArgument,
        };
        let to = base.saturating_add(pos).clamp(0, len);
        self.at.set(to as usize);
        // SAFETY: where the plugin wants the place, if anywhere.
        if let Some(result) = unsafe { result.as_mut() } {
            *result = to;
        }
        kResultOk
    }

    unsafe fn tell(&self, pos: *mut int64) -> tresult {
        // SAFETY: as above.
        match unsafe { pos.as_mut() } {
            Some(pos) => {
                *pos = self.at.get() as int64;
                kResultOk
            }
            None => kInvalidArgument,
        }
    }
}

/// The notes of one block.
struct Events {
    list: RefCell<Vec<Event>>,
}

impl Class for Events {
    type Interfaces = (IEventList,);
}

impl IEventListTrait for Events {
    unsafe fn getEventCount(&self) -> int32 {
        self.list.borrow().len() as int32
    }

    unsafe fn getEvent(&self, index: int32, e: *mut Event) -> tresult {
        let list = self.list.borrow();
        // SAFETY: the plugin hands room for one event.
        match (usize::try_from(index).ok().and_then(|i| list.get(i)), unsafe { e.as_mut() }) {
            (Some(found), Some(e)) => {
                *e = *found;
                kResultOk
            }
            _ => kInvalidArgument,
        }
    }

    unsafe fn addEvent(&self, _e: *mut Event) -> tresult {
        kResultFalse
    }
}

/// One parameter's change for a block: one point, at its start.
struct Queue {
    point: Cell<(ParamID, ParamValue)>,
}

impl Class for Queue {
    type Interfaces = (IParamValueQueue,);
}

impl IParamValueQueueTrait for Queue {
    unsafe fn getParameterId(&self) -> ParamID {
        self.point.get().0
    }

    unsafe fn getPointCount(&self) -> int32 {
        1
    }

    unsafe fn getPoint(&self, index: int32, offset: *mut int32, value: *mut ParamValue) -> tresult {
        // SAFETY: the plugin hands where to put the point.
        match (index, unsafe { offset.as_mut() }, unsafe { value.as_mut() }) {
            (0, Some(offset), Some(value)) => {
                (*offset, *value) = (0, self.point.get().1);
                kResultOk
            }
            _ => kInvalidArgument,
        }
    }

    unsafe fn addPoint(&self, _offset: int32, _value: ParamValue, _index: *mut int32) -> tresult {
        kResultFalse
    }
}

/// The parameter changes of one block: as many of `queues` as `count` says, each made once.
struct Changes {
    queues: Vec<ComWrapper<Queue>>,
    count: Cell<usize>,
}

impl Class for Changes {
    type Interfaces = (IParameterChanges,);
}

impl IParameterChangesTrait for Changes {
    unsafe fn getParameterCount(&self) -> int32 {
        self.count.get() as int32
    }

    unsafe fn getParameterData(&self, index: int32) -> *mut IParamValueQueue {
        let found = usize::try_from(index).ok().filter(|i| *i < self.count.get()).and_then(|i| self.queues.get(i));
        found.and_then(|queue| queue.as_com_ref::<IParamValueQueue>()).map_or(ptr::null_mut(), |queue| queue.as_ptr())
    }

    unsafe fn addParameterData(&self, _id: *const ParamID, _index: *mut int32) -> *mut IParamValueQueue {
        ptr::null_mut()
    }
}

/// The host's side of an editor's window: a resize the editor asks for.
struct Frame {
    window: *mut c_void,
}

impl Class for Frame {
    type Interfaces = (IPlugFrame,);
}

impl IPlugFrameTrait for Frame {
    unsafe fn resizeView(&self, view: *mut IPlugView, size: *mut ViewRect) -> tresult {
        // SAFETY: the editor hands its view and the size it wants.
        let (Some(rect), Some(view)) = (
            unsafe { size.as_mut() },
            unsafe { ComPtr::from_raw(view) }.map(|v| {
                let kept = v.clone();
                std::mem::forget(v);
                kept
            }),
        ) else {
            return kInvalidArgument;
        };
        crate::editor::resize_handle(self.window, (rect.right - rect.left).max(1) as u32, (rect.bottom - rect.top).max(1) as u32);
        // SAFETY: the view the editor named, told the size it now has.
        unsafe { view.onSize(rect) };
        kResultTrue
    }
}

/// An editor showing: its view, the frame it talks to and the window it is in.
pub(crate) struct Editor {
    view: ComPtr<IPlugView>,
    _frame: ComWrapper<Frame>,
    window: crate::editor::Window,
}

/// One copy of a plugin, set up to play at one rate.
pub struct Instance {
    component: ComPtr<IComponent>,
    processor: ComPtr<IAudioProcessor>,
    /// Its edit controller: a class of its own, or the component itself.
    controller: Option<ComPtr<IEditController>>,
    separate: bool,
    /// The two ends of the component's connection to its controller, while they are connected.
    connected: Option<(ComPtr<IConnectionPoint>, ComPtr<IConnectionPoint>)>,
    _host: ComWrapper<Host>,
    _handler: ComWrapper<Handler>,
    edits: Edits,
    pub name: String,
    /// Channels of each audio input and output bus; the first of each is the one played.
    ins: Vec<i32>,
    outs: Vec<i32>,
    events: bool,
    active: AtomicBool,
    crashed: AtomicU32,
    latency: AtomicU32,
    editor: Mutex<Option<Editor>>,
    /// The bundle it came from, last: fields drop in order, and every reference into the
    /// bundle's code above is released before the last copy lets the bundle go.
    module: Arc<Module>,
}

// SAFETY: VST3 has a copy called from the main thread and the audio thread; which call is made on
// which is kept to here (main thread through `main_thread`, audio through `Vst3`).
unsafe impl Send for Instance {}
// SAFETY: as above.
unsafe impl Sync for Instance {}

static INSTANCES: Mutex<Vec<(u64, Weak<Instance>)>> = Mutex::new(Vec::new());
/// Handles are shared with the CLAP copies' (odd here, even there would clash): from the top half.
static NEXT: AtomicU64 = AtomicU64::new(1 << 62);

pub(crate) fn instance(handle: u64) -> Option<Arc<Instance>> {
    INSTANCES.lock().unwrap_or_else(PoisonError::into_inner).iter().find(|(h, _)| *h == handle).and_then(|(_, i)| i.upgrade())
}

pub(crate) fn instances() -> Vec<Arc<Instance>> {
    let mut all = INSTANCES.lock().unwrap_or_else(PoisonError::into_inner);
    all.retain(|(_, i)| i.strong_count() > 0);
    all.iter().filter_map(|(_, i)| i.upgrade()).collect()
}

/// A saved state: the component's, then the controller's own (a plugin with a separate one).
const MAGIC: &[u8; 4] = b"LCV3";

impl Instance {
    /// Makes a copy of class `id` of `module`, in `state`, set up to play at `rate` in blocks of
    /// at most `max_block`. Main thread.
    pub fn new(module: &Arc<Module>, id: &str, state: &[u8], rate: f32, max_block: usize, instrument: bool) -> Result<Instance, String> {
        let name = module.plugins.iter().find(|d| d.id == id).map_or_else(|| id.to_string(), |d| d.name.clone());
        let cid = from_hex(id).ok_or_else(|| format!("{id} is no VST3 class id"))?;
        let host = ComWrapper::new(Host);
        let edits: Edits = Arc::default();
        let handler = ComWrapper::new(Handler { edits: edits.clone() });
        let context = host.as_com_ref::<IHostApplication>().map_or(ptr::null_mut(), |h| h.as_ptr().cast::<FUnknown>());
        let component = module.create::<IComponent>(&cid).ok_or_else(|| format!("{} has no plugin {name}", module.path.display()))?;
        let stopped = |code| {
            module.crashed.store(code, Ordering::Release);
            format!("{name} crashed as it started: {}", guard::describe(code))
        };
        // SAFETY: a component the factory made, started as VST3 says, with our host as its context.
        let started = guard::call(|| unsafe { component.initialize(context) }).map_err(stopped)?;
        if started != kResultOk {
            return Err(format!("{name} would not start"));
        }
        let processor = component.cast::<IAudioProcessor>().ok_or_else(|| format!("{name} processes no audio"))?;
        // Its controller: a class of its own, or the component itself.
        let mut controller_cid: TUID = [0; 16];
        // SAFETY: the component's own answer, into a plain id.
        let named = guard::call(|| unsafe { component.getControllerClassId(&mut controller_cid) }).map_err(stopped)? == kResultOk;
        let (controller, separate) = match named.then(|| module.create::<IEditController>(&controller_cid)).flatten() {
            Some(controller) => {
                // SAFETY: as for the component.
                let ok = guard::call(|| unsafe { controller.initialize(context) }).map_err(stopped)? == kResultOk;
                (ok.then_some(controller), true)
            }
            None => (component.cast::<IEditController>(), false),
        };
        let mut made = Instance {
            module: module.clone(),
            component,
            processor,
            controller,
            separate,
            connected: None,
            _host: host,
            _handler: handler,
            edits,
            name,
            ins: Vec::new(),
            outs: Vec::new(),
            events: false,
            active: AtomicBool::new(false),
            crashed: AtomicU32::new(0),
            latency: AtomicU32::new(0),
            editor: Mutex::new(None),
        };
        made.connect();
        if let Some(controller) = made.controller.clone() {
            let handler = made._handler.as_com_ref::<IComponentHandler>().map_or(ptr::null_mut(), |h| h.as_ptr());
            // SAFETY: the controller is told where its edits go.
            made.call(|| unsafe { controller.setComponentHandler(handler) })?;
        }
        if !state.is_empty() && !made.load(state) {
            log::warn!("{} did not take its saved state: it starts from its defaults", made.name);
        } else if state.is_empty() {
            made.sync_controller();
        }
        made.set_up(rate, max_block, instrument)?;
        Ok(made)
    }

    /// Calls into the plugin under the guard; once it crashed, never again.
    fn call<R>(&self, f: impl FnOnce() -> R) -> Result<R, String> {
        if let Some(code) = self.crash() {
            return Err(format!("{} was stopped after {}", self.name, guard::describe(code)));
        }
        guard::call(f).map_err(|code| {
            self.crashed.store(code, Ordering::Release);
            self.module.crashed.store(code, Ordering::Release);
            log::error!("{} was stopped after {}", self.name, guard::describe(code));
            format!("{} was stopped after {}", self.name, guard::describe(code))
        })
    }

    pub fn crash(&self) -> Option<u32> {
        Some(self.crashed.load(Ordering::Acquire)).filter(|code| *code != 0)
    }

    /// Connects a separate controller to its component, both ways.
    fn connect(&mut self) {
        let Some(controller) = self.controller.as_ref().filter(|_| self.separate) else { return };
        let (Some(a), Some(b)) = (self.component.cast::<IConnectionPoint>(), controller.cast::<IConnectionPoint>()) else { return };
        // SAFETY: the two ends of the plugin's own connection, connected as VST3 says.
        if self.call(|| unsafe { (a.connect(b.as_ptr()), b.connect(a.as_ptr())) }).is_ok() {
            self.connected = Some((a, b));
        }
    }

    /// Hands a separate controller the component's state, so that the two agree.
    fn sync_controller(&self) {
        let Some(controller) = self.controller.as_ref().filter(|_| self.separate) else { return };
        let stream = Stream::of(Vec::new());
        let Some(s) = stream.as_com_ref::<IBStream>() else { return };
        let component = &self.component;
        // SAFETY: the component writes its state into our stream, which the controller then reads.
        let _ = self.call(|| unsafe {
            if component.getState(s.as_ptr()) == kResultOk {
                stream.at.set(0);
                controller.setComponentState(s.as_ptr());
            }
        });
    }

    /// Picks its buses (stereo where it can be), starts the ones played and makes it active at `rate`. Main thread.
    fn set_up(&mut self, rate: f32, max_block: usize, instrument: bool) -> Result<(), String> {
        let (component, processor) = (self.component.clone(), self.processor.clone());
        let buses = |kind: i32, direction: i32| {
            // SAFETY: the component's own answers, into plain structs.
            unsafe {
                let count = component.getBusCount(kind, direction).clamp(0, 16);
                (0..count)
                    .map(|i| {
                        let mut info: BusInfo = std::mem::zeroed();
                        if component.getBusInfo(kind, direction, i, &mut info) == kResultOk { info.channelCount.clamp(0, 64) } else { 0 }
                    })
                    .collect::<Vec<i32>>()
            }
        };
        let (audio, events) = (MediaTypes_::kAudio as i32, MediaTypes_::kEvent as i32);
        let (input, output) = (BusDirections_::kInput as i32, BusDirections_::kOutput as i32);
        let (mut ins, mut outs) = self.call(|| (buses(audio, input), buses(audio, output)))?;
        // Stereo on the buses played, as each bus has it elsewhere.
        let arrangement = |direction: i32, count: usize| -> Vec<SpeakerArrangement> {
            (0..count)
                .map(|i| {
                    let mut kept: SpeakerArrangement = 0;
                    // SAFETY: the processor's own answer, into a plain number.
                    unsafe { processor.getBusArrangement(direction, i as i32, &mut kept) };
                    if i == 0 { SpeakerArr::kStereo } else { kept }
                })
                .collect()
        };
        let (mut want_in, mut want_out) = (arrangement(input, ins.len()), arrangement(output, outs.len()));
        // SAFETY: arrangements for every bus there is, as VST3 asks.
        let arranged =
            self.call(|| unsafe { processor.setBusArrangements(want_in.as_mut_ptr(), want_in.len() as i32, want_out.as_mut_ptr(), want_out.len() as i32) })?;
        if arranged != kResultOk {
            log::info!("{} kept its own bus layout", self.name);
        }
        (ins, outs) = self.call(|| (buses(audio, input), buses(audio, output)))?;
        let has_events = self.call(|| !buses(events, input).is_empty())?;
        // SAFETY: the buses played are switched on, the rest left off; then the setup and activation, as VST3 orders them.
        let active = self.call(|| unsafe {
            if !ins.is_empty() && !instrument {
                component.activateBus(audio, input, 0, 1);
            }
            if !outs.is_empty() {
                component.activateBus(audio, output, 0, 1);
            }
            if has_events {
                component.activateBus(events, input, 0, 1);
            }
            let mut setup = ProcessSetup {
                processMode: ProcessModes_::kRealtime as i32,
                symbolicSampleSize: SymbolicSampleSizes_::kSample32 as i32,
                maxSamplesPerBlock: max_block.min(i32::MAX as usize) as i32,
                sampleRate: f64::from(rate),
            };
            processor.setupProcessing(&mut setup) == kResultOk && component.setActive(1) == kResultOk
        })?;
        if !active {
            return Err(format!("{} would not play at {rate} Hz", self.name));
        }
        self.active.store(true, Ordering::Release);
        // SAFETY: the processor's own answer.
        let late = self.call(|| unsafe { processor.getLatencySamples() }).unwrap_or(0);
        self.latency.store(late, Ordering::Release);
        (self.ins, self.outs, self.events) = (if instrument { Vec::new() } else { ins }, outs, has_events);
        Ok(())
    }

    /// Its state as it saves it: the component's, then a separate controller's. Main thread.
    pub fn save(&self) -> Option<Vec<u8>> {
        let state = |save: &dyn Fn(*mut IBStream) -> tresult| -> Option<Vec<u8>> {
            let stream = Stream::of(Vec::new());
            let s = stream.as_com_ref::<IBStream>()?;
            (self.call(|| save(s.as_ptr())).ok()? == kResultOk).then(|| stream.bytes.take())
        };
        let component = &self.component;
        // SAFETY: the component's own state call, into our stream.
        let own = state(&|s| unsafe { component.getState(s) })?;
        let controller = self.controller.as_ref().filter(|_| self.separate);
        // SAFETY: as above, for the controller.
        let theirs = controller.and_then(|controller| state(&|s| unsafe { controller.getState(s) })).unwrap_or_default();
        let mut out = MAGIC.to_vec();
        out.extend_from_slice(&(own.len() as u32).to_le_bytes());
        out.extend(own);
        out.extend(theirs);
        Some(out)
    }

    /// Sets its state to `bytes`, as [`Instance::save`] made them. Main thread.
    fn load(&self, bytes: &[u8]) -> bool {
        let Some(rest) = bytes.strip_prefix(MAGIC) else { return false };
        let Some((len, rest)) = rest.split_first_chunk::<4>() else { return false };
        let len = u32::from_le_bytes(*len) as usize;
        let (Some(own), Some(theirs)) = (rest.get(..len), rest.get(len..)) else { return false };
        let read = |bytes: &[u8], load: &dyn Fn(*mut IBStream) -> tresult| {
            let stream = Stream::of(bytes.to_vec());
            stream.as_com_ref::<IBStream>().is_some_and(|s| self.call(|| load(s.as_ptr())).is_ok_and(|r| r == kResultOk))
        };
        let component = &self.component;
        // SAFETY: the component reads its state from our stream.
        let ok = read(own, &|s| unsafe { component.setState(s) });
        if let Some(controller) = self.controller.as_ref() {
            // SAFETY: the controller is told the component's state, then its own.
            read(own, &|s| unsafe { controller.setComponentState(s) });
            if self.separate && !theirs.is_empty() {
                read(theirs, &|s| unsafe { controller.setState(s) });
            }
        }
        ok
    }

    pub fn has_editor(&self) -> bool {
        crate::editor::EMBEDS && self.controller.is_some()
    }

    /// Shows its editor in a window of ours. Main thread.
    pub fn open_editor(&self, title: &str) -> Result<(), String> {
        let showing = self.editor.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(editor) = showing.as_ref().filter(|e| !e.window.closed()) {
            editor.window.raise();
            return Ok(());
        }
        drop(showing);
        self.close_editor();
        let controller = self.controller.clone().ok_or_else(|| format!("{} has no editor", self.name))?;
        // SAFETY: the controller makes its editor's view; `ComPtr` takes the reference.
        let view =
            self.call(|| unsafe { ComPtr::from_raw(controller.createView(ViewType::kEditor)) })?.ok_or_else(|| format!("{} has no editor", self.name))?;
        // SAFETY: the view's own answers, into plain data.
        let (supported, rect, resizable) = self.call(|| unsafe {
            let mut rect = ViewRect { left: 0, top: 0, right: 640, bottom: 480 };
            view.getSize(&mut rect);
            (view.isPlatformTypeSupported(kPlatformTypeHWND) == kResultTrue, rect, view.canResize() == kResultTrue)
        })?;
        if !supported {
            return Err(format!("{} cannot show its editor in a window of ours", self.name));
        }
        let (width, height) = (((rect.right - rect.left).clamp(16, 8192)) as u32, ((rect.bottom - rect.top).clamp(16, 8192)) as u32);
        let window = crate::editor::Window::open(title, width, height, resizable)?;
        let frame = ComWrapper::new(Frame { window: window.handle() });
        let frame_ptr = frame.as_com_ref::<IPlugFrame>().map_or(ptr::null_mut(), |f| f.as_ptr());
        // SAFETY: the view is given its frame and embedded in our window, as VST3 orders it.
        let attached = self.call(|| unsafe {
            view.setFrame(frame_ptr);
            view.attached(window.handle(), kPlatformTypeHWND)
        })?;
        if attached != kResultOk {
            // SAFETY: as above.
            let _ = self.call(|| unsafe { view.setFrame(ptr::null_mut()) });
            return Err(format!("{} would not show its editor in a window of ours", self.name));
        }
        window.show();
        *self.editor.lock().unwrap_or_else(PoisonError::into_inner) = Some(Editor { view, _frame: frame, window });
        Ok(())
    }

    pub fn editor_open(&self) -> bool {
        self.editor.lock().unwrap_or_else(PoisonError::into_inner).as_ref().is_some_and(|e| !e.window.closed())
    }

    /// Takes its editor down, and the window it was in. Main thread.
    pub fn close_editor(&self) {
        let Some(editor) = self.editor.lock().unwrap_or_else(PoisonError::into_inner).take() else { return };
        // SAFETY: the view is taken out of our window and let go of its frame, as VST3 orders it.
        let _ = self.call(|| unsafe {
            editor.view.removed();
            editor.view.setFrame(ptr::null_mut());
        });
        drop(editor);
    }

    /// An editor closed by the user goes. Main thread.
    pub(crate) fn idle(&self) {
        let closed = self.editor.lock().unwrap_or_else(PoisonError::into_inner).as_ref().is_some_and(|e| e.window.closed() || self.crash().is_some());
        if closed {
            self.close_editor();
        }
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        self.close_editor();
        let active = self.active.load(Ordering::Acquire);
        let (component, controller, connected, separate) = (&self.component, self.controller.as_ref(), self.connected.take(), self.separate);
        // SAFETY: the last use of the plugin, on the main thread ([`Vst3`] posts it there), taken
        // down as VST3 orders it. One that crashed is left as it is.
        let _ = self.call(|| unsafe {
            if active {
                component.setActive(0);
            }
            if let Some((a, b)) = &connected {
                a.disconnect(b.as_ptr());
                b.disconnect(a.as_ptr());
            }
            if let (Some(controller), true) = (controller, separate) {
                controller.setComponentHandler(ptr::null_mut());
                controller.terminate();
            }
            component.terminate();
        });
    }
}

/// A copy of a VST3 plugin as the render plays it.
pub struct Vst3 {
    instance: Option<Arc<Instance>>,
    handle: u64,
    instrument: bool,
    processing: bool,
    events: ComWrapper<Events>,
    changes: ComWrapper<Changes>,
    /// The sound handed to an effect, and room for output channels past the render's two.
    input: Vec<Vec<f32>>,
    extra: Vec<Vec<f32>>,
    in_ptrs: Vec<*mut f32>,
    out_ptrs: Vec<*mut f32>,
}

// SAFETY: the pointers it holds point into its own buffers, used only by the one thread that holds it.
unsafe impl Send for Vst3 {}

/// Makes a copy of class `id` of the bundle at `path` for the render. Any thread: the making
/// itself is done on the main thread.
pub fn load(path: &Path, id: &str, state: &[u8], rate: f32, max_block: usize) -> Result<Box<dyn Played>, String> {
    let (path, id, state) = (path.to_path_buf(), id.to_string(), state.to_vec());
    main_thread::run(move || {
        let module = Module::open(&path)?;
        let instrument = module.plugins.iter().find(|d| d.id == id).is_some_and(|d| d.instrument);
        let instance = Instance::new(&module, &id, &state, rate, max_block, instrument)?;
        Ok(Box::new(Vst3::new(instance, instrument, max_block)) as Box<dyn Played>)
    })?
}

impl Vst3 {
    fn new(instance: Instance, instrument: bool, max_block: usize) -> Vst3 {
        let ins = instance.ins.first().copied().unwrap_or(0).max(0) as usize;
        let outs = instance.outs.first().copied().unwrap_or(0).max(0) as usize;
        let handle = NEXT.fetch_add(1, Ordering::Relaxed);
        let instance = Arc::new(instance);
        INSTANCES.lock().unwrap_or_else(PoisonError::into_inner).push((handle, Arc::downgrade(&instance)));
        let room = |n: usize| (0..n).map(|_| vec![0.0; max_block]).collect::<Vec<_>>();
        let queues = (0..MAX_EDITS).map(|_| ComWrapper::new(Queue { point: Cell::new((0, 0.0)) })).collect();
        Vst3 {
            instance: Some(instance),
            handle,
            instrument,
            processing: false,
            events: ComWrapper::new(Events { list: RefCell::new(Vec::with_capacity(512)) }),
            changes: ComWrapper::new(Changes { queues, count: Cell::new(0) }),
            input: room(ins),
            extra: room(outs.saturating_sub(2)),
            in_ptrs: Vec::with_capacity(ins),
            out_ptrs: Vec::with_capacity(outs.max(2)),
        }
    }
}

impl Played for Vst3 {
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
        let processor = instance.processor.clone();
        if !self.processing {
            // SAFETY: an active plugin, on the thread that renders it.
            self.processing = instance.call(|| unsafe { processor.setProcessing(1) }).is_ok();
        }
        // The notes, as VST3 events on the event bus.
        {
            let mut list = self.events.list.borrow_mut();
            list.clear();
            // shortcut: channel pressure and the pitch wheel are not sent; they reach a VST3 plugin
            // only as the parameters its IMidiMapping names, which are not asked for yet.
            let sent = |n: &&Note| (n.at as usize) < frames && instance.events && matches!(n.touch, Touch::Key | Touch::Pressure);
            list.extend(notes.iter().filter(sent).map(|n| {
                let pitch = i16::from(n.key.min(127));
                let (kind, body) = if n.touch == Touch::Pressure {
                    let pressed = PolyPressureEvent { channel: 0, pitch, pressure: n.vel.clamp(0.0, 1.0), noteId: -1 };
                    (Event_::EventTypes_::kPolyPressureEvent, Event__type0 { polyPressure: pressed })
                } else if n.vel > 0.0 {
                    let on = NoteOnEvent { channel: 0, pitch, tuning: 0.0, velocity: n.vel.clamp(0.0, 1.0), length: 0, noteId: -1 };
                    (Event_::EventTypes_::kNoteOnEvent, Event__type0 { noteOn: on })
                } else {
                    let off = NoteOffEvent { channel: 0, pitch, velocity: 0.0, noteId: -1, tuning: 0.0 };
                    (Event_::EventTypes_::kNoteOffEvent, Event__type0 { noteOff: off })
                };
                Event {
                    busIndex: 0,
                    sampleOffset: n.at as i32,
                    ppqPosition: 0.0,
                    flags: Event_::EventFlags_::kIsLive as u16,
                    r#type: kind as u16,
                    __field0: body,
                }
            }));
        }
        // The edits its editor made since the last block, at its start.
        let mut count = 0;
        if let Ok(mut edits) = instance.edits.try_lock() {
            for ((id, value), queue) in edits.drain(..).zip(&self.changes.queues) {
                queue.point.set((id, value));
                count += 1;
            }
        }
        self.changes.count.set(count);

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
        let declared = instance.outs.first().copied().unwrap_or(0).max(0) as usize;
        self.out_ptrs.clear();
        self.out_ptrs.push(l.as_mut_ptr());
        if declared > 1 {
            self.out_ptrs.push(r.as_mut_ptr());
        }
        self.out_ptrs.extend(self.extra.iter_mut().map(|side| side.as_mut_ptr()));
        let bus = |ptrs: &mut Vec<*mut f32>, channels: usize| AudioBusBuffers {
            numChannels: channels as i32,
            silenceFlags: 0,
            __field0: AudioBusBuffers__type0 { channelBuffers32: if channels == 0 { ptr::null_mut() } else { ptrs.as_mut_ptr() } },
        };
        // Every bus there is gets its buffers; those not played have none.
        let mut inputs: [AudioBusBuffers; 16] = [bus(&mut Vec::new(), 0); 16];
        let mut outputs: [AudioBusBuffers; 16] = [bus(&mut Vec::new(), 0); 16];
        if let Some(first) = inputs.first_mut().filter(|_| ins > 0) {
            *first = bus(&mut self.in_ptrs, ins);
        }
        if let Some(first) = outputs.first_mut().filter(|_| declared > 0) {
            let channels = declared.min(self.out_ptrs.len());
            *first = bus(&mut self.out_ptrs, channels);
        }
        let (events, changes) = (self.events.as_com_ref::<IEventList>(), self.changes.as_com_ref::<IParameterChanges>());
        let mut data = ProcessData {
            processMode: ProcessModes_::kRealtime as i32,
            symbolicSampleSize: SymbolicSampleSizes_::kSample32 as i32,
            numSamples: frames as i32,
            numInputs: (instance.ins.len().min(16)) as i32,
            numOutputs: (instance.outs.len().min(16)) as i32,
            inputs: inputs.as_mut_ptr(),
            outputs: outputs.as_mut_ptr(),
            inputParameterChanges: changes.map_or(ptr::null_mut(), |c| c.as_ptr()),
            outputParameterChanges: ptr::null_mut(),
            inputEvents: events.map_or(ptr::null_mut(), |e| e.as_ptr()),
            outputEvents: ptr::null_mut(),
            processContext: ptr::null_mut(),
        };
        if self.instrument || declared == 0 {
            l[..frames].fill(0.0);
            r[..frames].fill(0.0);
        }
        // SAFETY: an active, processing plugin on the render's thread; every buffer and list named
        // in `data` lives until the call returns.
        let done = instance.call(|| unsafe { processor.process(&mut data) });
        AUDIO.with(|audio| audio.set(false));
        match done {
            Ok(_) if declared == 1 => r[..frames].copy_from_slice(&l[..frames]),
            Ok(_) => {}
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
            let processor = instance.processor.clone();
            // SAFETY: the render's thread; stopping lets the plugin drop what it holds.
            let _ = instance.call(|| unsafe { processor.setProcessing(0) });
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

impl Drop for Vst3 {
    fn drop(&mut self) {
        self.silence();
        if let Some(instance) = self.instance.take() {
            main_thread::post(move || drop(instance));
        }
    }
}

/// Keeps `module` among the bundles loaded now, by its path: a test's plugins, part of this program.
#[cfg(test)]
pub(crate) fn remember(module: &Arc<Module>) {
    MODULES.lock().unwrap_or_else(PoisonError::into_inner).push((module.path.clone(), Arc::downgrade(module)));
}
