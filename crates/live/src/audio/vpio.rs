//! Apple's VoiceProcessingIO audio unit: one unit for microphone and speaker,
//! with echo cancellation, noise suppression and gain control. It converts
//! between the device rates and our 24 kHz mono format itself.

use super::SAMPLE_RATE;
use super::buffers::{Capture, Playback};
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use t3voice_core::{active_locale, t, tf};

type OSStatus = i32;
type AudioUnit = *mut c_void;

const fn fourcc(code: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*code)
}

#[repr(C)]
struct ComponentDescription {
    kind: u32,
    subtype: u32,
    manufacturer: u32,
    flags: u32,
    flags_mask: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct StreamFormat {
    sample_rate: f64,
    format_id: u32,
    format_flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels: u32,
    bits_per_channel: u32,
    reserved: u32,
}

#[repr(C)]
struct AudioBuffer {
    channels: u32,
    byte_size: u32,
    data: *mut c_void,
}

#[repr(C)]
struct AudioBufferList {
    count: u32,
    buffers: [AudioBuffer; 1],
}

type RenderProc = unsafe extern "C" fn(
    context: *mut c_void,
    flags: *mut u32,
    timestamp: *const c_void,
    bus: u32,
    frames: u32,
    data: *mut AudioBufferList,
) -> OSStatus;

#[repr(C)]
struct RenderCallback {
    proc: RenderProc,
    context: *mut c_void,
}

#[repr(C)]
struct DuckingConfiguration {
    advanced: u8,
    level: u32,
}

#[repr(C)]
struct PropertyAddress {
    selector: u32,
    scope: u32,
    element: u32,
}

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AudioComponentFindNext(
        after: *mut c_void,
        description: *const ComponentDescription,
    ) -> *mut c_void;
    fn AudioComponentInstanceNew(component: *mut c_void, out: *mut AudioUnit) -> OSStatus;
    fn AudioComponentInstanceDispose(unit: AudioUnit) -> OSStatus;
    fn AudioUnitInitialize(unit: AudioUnit) -> OSStatus;
    fn AudioUnitUninitialize(unit: AudioUnit) -> OSStatus;
    fn AudioUnitSetProperty(
        unit: AudioUnit,
        property: u32,
        scope: u32,
        element: u32,
        data: *const c_void,
        size: u32,
    ) -> OSStatus;
    fn AudioUnitRender(
        unit: AudioUnit,
        flags: *mut u32,
        timestamp: *const c_void,
        bus: u32,
        frames: u32,
        data: *mut AudioBufferList,
    ) -> OSStatus;
    fn AudioOutputUnitStart(unit: AudioUnit) -> OSStatus;
    fn AudioOutputUnitStop(unit: AudioUnit) -> OSStatus;
}

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectGetPropertyData(
        object: u32,
        address: *const PropertyAddress,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: *mut u32,
        data: *mut c_void,
    ) -> OSStatus;
}

const SCOPE_GLOBAL: u32 = 0;
const SCOPE_INPUT: u32 = 1;
const SCOPE_OUTPUT: u32 = 2;
/// Bus 0 faces the speaker, bus 1 the microphone.
const BUS_OUTPUT: u32 = 0;
const BUS_INPUT: u32 = 1;

const PROP_STREAM_FORMAT: u32 = 8;
const PROP_MAX_FRAMES: u32 = 14;
const PROP_RENDER_CALLBACK: u32 = 23;
const PROP_ENABLE_IO: u32 = 2003;
const PROP_INPUT_CALLBACK: u32 = 2005;
const PROP_DUCKING: u32 = 2108;
const DUCKING_MIN: u32 = 10;

const MAX_FRAMES: u32 = 4096;

/// Default input and output device, used to notice a device change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Devices {
    pub input: Option<u32>,
    pub output: Option<u32>,
}

fn object_property<T: Default>(object: u32, selector: &[u8; 4]) -> Option<T> {
    let address = PropertyAddress {
        selector: fourcc(selector),
        scope: fourcc(b"glob"),
        element: 0,
    };
    let mut value = T::default();
    let mut size = size_of::<T>() as u32;
    // SAFETY: `value` has `size` writable bytes; T is a plain number here.
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            &address,
            0,
            null(),
            &mut size,
            (&raw mut value).cast(),
        )
    };
    (status == 0).then_some(value)
}

pub fn default_devices() -> Devices {
    const SYSTEM_OBJECT: u32 = 1;
    let device = |selector| object_property::<u32>(SYSTEM_OBJECT, selector).filter(|id| *id != 0);
    Devices {
        input: device(b"dIn "),
        output: device(b"dOut"),
    }
}

pub fn nominal_sample_rate(device: u32) -> Option<f64> {
    object_property(device, b"nsrt")
}

struct Context {
    unit: AudioUnit,
    playback: Arc<Playback>,
    capture: Arc<Capture>,
    scratch: Box<[i16; MAX_FRAMES as usize]>,
    captured: Arc<AtomicU64>,
}

/// A running unit. Dropping it stops and releases the devices.
pub struct VoiceUnit {
    unit: AudioUnit,
    running: bool,
    /// Owned by this struct, borrowed by the callbacks until disposal.
    context: *mut Context,
    captured: Arc<AtomicU64>,
}

fn check(step_key: &'static str, status: OSStatus) -> Result<(), String> {
    if status == 0 {
        Ok(())
    } else {
        let locale = active_locale();
        let status_s = status.to_string();
        Err(tf(
            locale,
            "audio.error.step_failed",
            &[("step", t(locale, step_key)), ("status", &status_s)],
        ))
    }
}

impl VoiceUnit {
    pub fn start(playback: Arc<Playback>, capture: Arc<Capture>) -> Result<Self, String> {
        let locale = active_locale();
        let devices = default_devices();
        if devices.input.is_none() {
            return Err(t(locale, "audio.error.no_mic").into());
        }
        if devices.output.is_none() {
            return Err(t(locale, "audio.error.no_speaker").into());
        }
        let description = ComponentDescription {
            kind: fourcc(b"auou"),
            subtype: fourcc(b"vpio"),
            manufacturer: fourcc(b"appl"),
            flags: 0,
            flags_mask: 0,
        };
        let mut unit: AudioUnit = null_mut();
        // SAFETY: plain C calls with valid pointers.
        unsafe {
            let component = AudioComponentFindNext(null_mut(), &description);
            if component.is_null() {
                return Err(t(locale, "audio.error.vpio_missing").into());
            }
            check(
                "audio.step.create_unit",
                AudioComponentInstanceNew(component, &mut unit),
            )?;
        }
        let captured = Arc::new(AtomicU64::new(0));
        let context = Box::into_raw(Box::new(Context {
            unit,
            playback,
            capture,
            scratch: Box::new([0; MAX_FRAMES as usize]),
            captured: captured.clone(),
        }));
        // From here on `Drop` releases the unit and the context on any error.
        let mut this = Self {
            unit,
            running: false,
            context,
            captured,
        };
        this.configure()?;
        // SAFETY: the unit is fully configured.
        unsafe {
            check("audio.step.init_unit", AudioUnitInitialize(unit))?;
            check("audio.step.start_audio", AudioOutputUnitStart(unit))?;
        }
        this.running = true;
        Ok(this)
    }

    fn set<T>(&self, property: u32, scope: u32, bus: u32, value: &T) -> OSStatus {
        // SAFETY: `value` is a `repr(C)` struct or integer of the size passed.
        unsafe {
            AudioUnitSetProperty(
                self.unit,
                property,
                scope,
                bus,
                (value as *const T).cast(),
                size_of::<T>() as u32,
            )
        }
    }

    fn configure(&self) -> Result<(), String> {
        let format = StreamFormat {
            sample_rate: f64::from(SAMPLE_RATE),
            format_id: fourcc(b"lpcm"),
            format_flags: 4 | 8, // signed integer, packed
            bytes_per_packet: 2,
            frames_per_packet: 1,
            bytes_per_frame: 2,
            channels: 1,
            bits_per_channel: 16,
            reserved: 0,
        };
        check(
            "audio.step.enable_mic",
            self.set(PROP_ENABLE_IO, SCOPE_INPUT, BUS_INPUT, &1u32),
        )?;
        check(
            "audio.step.enable_speaker",
            self.set(PROP_ENABLE_IO, SCOPE_OUTPUT, BUS_OUTPUT, &1u32),
        )?;
        check(
            "audio.step.capture_format",
            self.set(PROP_STREAM_FORMAT, SCOPE_OUTPUT, BUS_INPUT, &format),
        )?;
        check(
            "audio.step.playback_format",
            self.set(PROP_STREAM_FORMAT, SCOPE_INPUT, BUS_OUTPUT, &format),
        )?;
        check(
            "audio.step.buffer_length",
            self.set(PROP_MAX_FRAMES, SCOPE_GLOBAL, 0, &MAX_FRAMES),
        )?;
        check(
            "audio.step.capture_callback",
            self.set(
                PROP_INPUT_CALLBACK,
                SCOPE_GLOBAL,
                BUS_OUTPUT,
                &RenderCallback {
                    proc: on_input,
                    context: self.context.cast(),
                },
            ),
        )?;
        check(
            "audio.step.playback_callback",
            self.set(
                PROP_RENDER_CALLBACK,
                SCOPE_INPUT,
                BUS_OUTPUT,
                &RenderCallback {
                    proc: on_output,
                    context: self.context.cast(),
                },
            ),
        )?;
        // Optional (macOS 14+): keep music and other apps as loud as possible.
        let _ = self.set(
            PROP_DUCKING,
            SCOPE_GLOBAL,
            0,
            &DuckingConfiguration {
                advanced: 0,
                level: DUCKING_MIN,
            },
        );
        Ok(())
    }

    /// Total microphone samples delivered so far.
    pub fn captured_samples(&self) -> u64 {
        self.captured.load(Ordering::Relaxed)
    }
}

impl Drop for VoiceUnit {
    fn drop(&mut self) {
        // SAFETY: after disposal no callback can run, so the context is ours.
        unsafe {
            if self.running {
                AudioOutputUnitStop(self.unit);
            }
            AudioUnitUninitialize(self.unit);
            AudioComponentInstanceDispose(self.unit);
            drop(Box::from_raw(self.context));
        }
    }
}

unsafe extern "C" fn on_input(
    context: *mut c_void,
    flags: *mut u32,
    timestamp: *const c_void,
    _bus: u32,
    frames: u32,
    _data: *mut AudioBufferList,
) -> OSStatus {
    if frames > MAX_FRAMES {
        return 0;
    }
    // Only this callback touches `scratch`. The other fields are shared with
    // `on_output`, which may run at the same time, and are only read.
    let context = context.cast::<Context>();
    unsafe {
        let scratch: *mut i16 = (*context).scratch.as_mut_ptr();
        let mut list = AudioBufferList {
            count: 1,
            buffers: [AudioBuffer {
                channels: 1,
                byte_size: frames * 2,
                data: scratch.cast(),
            }],
        };
        let status = AudioUnitRender(
            (*context).unit,
            flags,
            timestamp,
            BUS_INPUT,
            frames,
            &mut list,
        );
        if status != 0 {
            return status;
        }
        let count = (list.buffers[0].byte_size / 2).min(frames) as usize;
        (*context)
            .capture
            .push(std::slice::from_raw_parts(scratch, count));
        (*context)
            .captured
            .fetch_add(count as u64, Ordering::Relaxed);
    }
    0
}

unsafe extern "C" fn on_output(
    context: *mut c_void,
    _flags: *mut u32,
    _timestamp: *const c_void,
    _bus: u32,
    _frames: u32,
    data: *mut AudioBufferList,
) -> OSStatus {
    unsafe {
        let context = context.cast::<Context>();
        let buffer = &mut (*data).buffers[0];
        if !buffer.data.is_null() {
            let out = std::slice::from_raw_parts_mut(
                buffer.data.cast::<i16>(),
                buffer.byte_size as usize / 2,
            );
            (*context).playback.pull(out);
        }
    }
    0
}
