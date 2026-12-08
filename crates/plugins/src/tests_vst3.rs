//! The VST3 host against stand-in plugins compiled into the tests: an instrument that holds each
//! note's velocity as a level and keeps a gain as its state, and an effect that halves its input
//! and reports a delay. Each is a component and processor in one, with no controller of its own.

use std::cell::Cell;
use std::ffi::c_void;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use loopcraft_audio::hosted::{Note, Plugin as Played, Touch};
use vst3::Steinberg::Vst::{
    AudioBusBuffers, BusDirection, BusDirections_, BusInfo, Event, Event_, IAudioProcessor, IAudioProcessorTrait, IComponent, IComponentTrait, IEventListTrait,
    IoMode, MediaType, MediaTypes_, ProcessData, ProcessSetup, RoutingInfo, SpeakerArr, SpeakerArrangement,
};
use vst3::Steinberg::{
    FIDString, FUnknown, IBStream, IBStreamTrait, IPluginBase, IPluginBaseTrait, IPluginFactory, IPluginFactoryTrait, PClassInfo, PFactoryInfo, TBool, TUID,
    int32, kInvalidArgument, kResultFalse, kResultOk, tresult, uint32,
};
use vst3::{Class, ComPtr, ComRef, ComWrapper, Interface};

use crate::vst3::{Instance, Module, hex, load, remember};

const SYNTH: TUID = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
const HALF: TUID = [16, 15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1];
const LATE: u32 = 64;

struct Stand {
    /// What it tells of the order the host lets go in, when a test asks.
    order: Option<Arc<Order>>,
    instrument: bool,
    held: std::cell::RefCell<Vec<(i16, f32)>>,
    gain: Cell<f32>,
}

/// The order a copy and its bundle are let go in: the factory went, and a copy went after it.
#[derive(Default)]
struct Order {
    factory_gone: AtomicBool,
    copy_after_factory: AtomicBool,
}

impl Drop for Stand {
    fn drop(&mut self) {
        if let Some(order) = &self.order
            && order.factory_gone.load(Ordering::SeqCst)
        {
            order.copy_after_factory.store(true, Ordering::SeqCst);
        }
    }
}

impl Class for Stand {
    type Interfaces = (IComponent, IAudioProcessor);
}

impl IPluginBaseTrait for Stand {
    unsafe fn initialize(&self, _context: *mut FUnknown) -> tresult {
        kResultOk
    }
    unsafe fn terminate(&self) -> tresult {
        kResultOk
    }
}

impl IComponentTrait for Stand {
    unsafe fn getControllerClassId(&self, _class_id: *mut TUID) -> tresult {
        kResultFalse
    }
    unsafe fn setIoMode(&self, _mode: IoMode) -> tresult {
        kResultOk
    }
    unsafe fn getBusCount(&self, kind: MediaType, dir: BusDirection) -> int32 {
        match (kind as u32, dir as u32) {
            (MediaTypes_::kAudio, BusDirections_::kOutput) => 1,
            (MediaTypes_::kAudio, BusDirections_::kInput) => i32::from(!self.instrument),
            (MediaTypes_::kEvent, BusDirections_::kInput) => i32::from(self.instrument),
            _ => 0,
        }
    }
    unsafe fn getBusInfo(&self, kind: MediaType, dir: BusDirection, _index: int32, bus: *mut BusInfo) -> tresult {
        let Some(bus) = (unsafe { bus.as_mut() }) else { return kInvalidArgument };
        bus.mediaType = kind;
        bus.direction = dir;
        bus.channelCount = if kind == MediaTypes_::kAudio as i32 { 2 } else { 16 };
        kResultOk
    }
    unsafe fn getRoutingInfo(&self, _in: *mut RoutingInfo, _out: *mut RoutingInfo) -> tresult {
        kResultFalse
    }
    unsafe fn activateBus(&self, _kind: MediaType, _dir: BusDirection, _index: int32, _state: TBool) -> tresult {
        kResultOk
    }
    unsafe fn setActive(&self, _state: TBool) -> tresult {
        kResultOk
    }
    unsafe fn setState(&self, state: *mut IBStream) -> tresult {
        let Some(stream) = (unsafe { ComRef::from_raw(state) }) else { return kInvalidArgument };
        let mut bytes = [0u8; 4];
        let mut read = 0;
        unsafe { stream.read(bytes.as_mut_ptr().cast(), 4, &mut read) };
        self.gain.set(f32::from_le_bytes(bytes));
        if read == 4 { kResultOk } else { kResultFalse }
    }
    unsafe fn getState(&self, state: *mut IBStream) -> tresult {
        let Some(stream) = (unsafe { ComRef::from_raw(state) }) else { return kInvalidArgument };
        let mut bytes = self.gain.get().to_le_bytes();
        let mut written = 0;
        unsafe { stream.write(bytes.as_mut_ptr().cast(), 4, &mut written) };
        kResultOk
    }
}

impl IAudioProcessorTrait for Stand {
    unsafe fn setBusArrangements(&self, _inputs: *mut SpeakerArrangement, _ins: int32, _outputs: *mut SpeakerArrangement, _outs: int32) -> tresult {
        kResultOk
    }
    unsafe fn getBusArrangement(&self, _dir: BusDirection, _index: int32, arr: *mut SpeakerArrangement) -> tresult {
        if let Some(arr) = unsafe { arr.as_mut() } {
            *arr = SpeakerArr::kStereo;
        }
        kResultOk
    }
    unsafe fn canProcessSampleSize(&self, _size: int32) -> tresult {
        kResultOk
    }
    unsafe fn getLatencySamples(&self) -> uint32 {
        if self.instrument { 0 } else { LATE }
    }
    unsafe fn setupProcessing(&self, _setup: *mut ProcessSetup) -> tresult {
        kResultOk
    }
    unsafe fn setProcessing(&self, _state: TBool) -> tresult {
        kResultOk
    }
    unsafe fn process(&self, data: *mut ProcessData) -> tresult {
        unsafe {
            let data = &*data;
            let frames = data.numSamples as usize;
            let out: &AudioBusBuffers = &*data.outputs;
            let (l, r) = (*out.__field0.channelBuffers32, *out.__field0.channelBuffers32.add(1));
            if !self.instrument {
                let input: &AudioBusBuffers = &*data.inputs;
                let (a, b) = (*input.__field0.channelBuffers32, *input.__field0.channelBuffers32.add(1));
                for i in 0..frames {
                    *l.add(i) = *a.add(i) * 0.5;
                    *r.add(i) = *b.add(i) * 0.5;
                }
                return kResultOk;
            }
            let events = ComRef::from_raw(data.inputEvents);
            let count = events.as_ref().map_or(0, |e| e.getEventCount());
            let mut next = 0;
            for i in 0..frames {
                while next < count {
                    let mut e: Event = std::mem::zeroed();
                    if events.as_ref().map_or(kResultFalse, |list| list.getEvent(next, &mut e)) != kResultOk || e.sampleOffset as usize > i {
                        break;
                    }
                    let mut held = self.held.borrow_mut();
                    #[allow(clippy::unnecessary_cast)] // C enum is u32 on Unix, i32 on Windows MSVC.
                    if u32::from(e.r#type) == Event_::EventTypes_::kNoteOnEvent as u32 {
                        held.retain(|(k, _)| *k != e.__field0.noteOn.pitch);
                        held.push((e.__field0.noteOn.pitch, e.__field0.noteOn.velocity));
                    } else {
                        held.retain(|(k, _)| *k != e.__field0.noteOff.pitch);
                    }
                    next += 1;
                }
                let level: f32 = self.held.borrow().iter().map(|(_, v)| v * self.gain.get()).sum();
                *l.add(i) = level;
                *r.add(i) = level;
            }
            kResultOk
        }
    }
    unsafe fn getTailSamples(&self) -> uint32 {
        0
    }
}

#[derive(Default)]
struct Factory {
    order: Option<Arc<Order>>,
}

impl Drop for Factory {
    fn drop(&mut self) {
        if let Some(order) = &self.order {
            order.factory_gone.store(true, Ordering::SeqCst);
        }
    }
}

impl Class for Factory {
    type Interfaces = (IPluginFactory,);
}

fn name(text: &str, into: &mut [std::ffi::c_char]) {
    for (slot, b) in into.iter_mut().zip(text.bytes().chain(std::iter::once(0))) {
        *slot = b as std::ffi::c_char;
    }
}

impl IPluginFactoryTrait for Factory {
    unsafe fn getFactoryInfo(&self, _info: *mut PFactoryInfo) -> tresult {
        kResultFalse
    }
    unsafe fn countClasses(&self) -> int32 {
        2
    }
    unsafe fn getClassInfo(&self, index: int32, info: *mut PClassInfo) -> tresult {
        let Some(info) = (unsafe { info.as_mut() }) else { return kInvalidArgument };
        let (cid, title) = match index {
            0 => (SYNTH, "Synth"),
            1 => (HALF, "Half"),
            _ => return kInvalidArgument,
        };
        info.cid = cid.map(|b| b as std::ffi::c_char);
        name("Audio Module Class", &mut info.category);
        name(title, &mut info.name);
        kResultOk
    }
    unsafe fn createInstance(&self, cid: FIDString, iid: FIDString, obj: *mut *mut c_void) -> tresult {
        let wanted = unsafe { std::slice::from_raw_parts(cid.cast::<u8>(), 16) };
        let instrument = match wanted {
            w if w == SYNTH.map(|b| b as u8) => true,
            w if w == HALF.map(|b| b as u8) => false,
            _ => return kInvalidArgument,
        };
        let iid = unsafe { std::slice::from_raw_parts(iid.cast::<u8>(), 16) };
        let stand = ComWrapper::new(Stand { order: self.order.clone(), instrument, held: Default::default(), gain: Cell::new(0.5) });
        let made: Option<*mut c_void> = if iid == IComponent::IID {
            stand.to_com_ptr::<IComponent>().map(|p| p.into_raw().cast())
        } else if iid == IPluginBase::IID {
            stand.to_com_ptr::<IPluginBase>().map(|p| p.into_raw().cast())
        } else {
            None
        };
        match made {
            Some(made) => {
                unsafe { *obj = made };
                kResultOk
            }
            None => kResultFalse,
        }
    }
}

/// The stand-ins as the bundle `stand.vst3`, kept loaded by the returned handle.
fn module() -> Arc<Module> {
    let factory: ComPtr<IPluginFactory> = ComWrapper::new(Factory::default()).to_com_ptr().unwrap();
    let module = Module::with_factory(factory, Path::new("stand.vst3"), None).unwrap();
    remember(&module);
    module
}

fn copy(cid: &TUID, state: &[u8]) -> Box<dyn Played> {
    load(Path::new("stand.vst3"), &hex(&cid.map(|b| b as std::ffi::c_char)), state, 48000.0, 512).unwrap()
}

#[test]
fn the_audio_classes_are_listed_by_their_ids() {
    let module = module();
    let ids: Vec<&str> = module.plugins.iter().map(|d| d.id.as_str()).collect();
    assert_eq!(ids, ["0102030405060708090A0B0C0D0E0F10", "100F0E0D0C0B0A090807060504030201"]);
}

#[test]
fn an_instrument_plays_its_notes_at_their_frames_and_keeps_its_state() {
    let _module = module();
    let mut gain = vec![b'L', b'C', b'V', b'3', 4, 0, 0, 0];
    gain.extend(0.25f32.to_le_bytes());
    let mut synth = copy(&SYNTH, &gain);
    let (mut l, mut r) = (vec![1.0; 64], vec![1.0; 64]);
    synth.process(&[Note { at: 10, key: 60, vel: 1.0, touch: Touch::Key }, Note { at: 30, key: 60, vel: 0.0, touch: Touch::Key }], &mut l, &mut r);
    assert_eq!((l[9], l[10], l[29], l[30]), (0.0, 0.25, 0.25, 0.0));
    assert_eq!(l, r);
    assert_eq!(synth.save(), Some(gain));
    assert!(synth.handle() >= 1 << 62);
}

#[test]
fn an_effect_works_on_what_it_is_handed_and_says_how_late_it_is() {
    let _module = module();
    let mut half = copy(&HALF, &[]);
    let (mut l, mut r) = (vec![0.8f32; 32], vec![-0.4f32; 32]);
    half.process(&[], &mut l, &mut r);
    assert!(l.iter().all(|x| (*x - 0.4).abs() < 1e-6) && r.iter().all(|x| (*x + 0.2).abs() < 1e-6));
    assert_eq!(half.latency(), LATE as usize);
}

#[test]
fn a_copy_lets_go_of_the_plugin_before_its_bundle_goes() {
    // A bridged plugin (yabridge) ends its other process as its bundle goes: a reference released
    // after that ended the app.
    let order = Arc::new(Order::default());
    let factory: ComPtr<IPluginFactory> = ComWrapper::new(Factory { order: Some(order.clone()) }).to_com_ptr().unwrap();
    let module = Module::with_factory(factory, Path::new("order.vst3"), None).unwrap();
    let copy = Instance::new(&module, &hex(&SYNTH.map(|b| b as std::ffi::c_char)), &[], 48000.0, 512, true).unwrap();
    drop(module);
    drop(copy);
    assert!(order.factory_gone.load(Ordering::SeqCst), "the bundle went with its last copy");
    assert!(!order.copy_after_factory.load(Ordering::SeqCst), "the copy went first");
}
