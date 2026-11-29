//! Linux PipeWire/PulseAudio backend for WASAPI.
#![allow(non_snake_case, non_camel_case_types)]
use std::ffi::c_void;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Mutex, OnceLock};
use super::xgameruntime::{HRESULT, S_OK};
const E_NOINTERFACE: HRESULT = 0x8000_4002_u32 as i32;
const E_POINTER: HRESULT = 0x8000_4003_u32 as i32;
pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: u16 = 2;
pub const BUFFER_FRAMES: u32 = 4_800;
static AUDIO_TX: OnceLock<SyncSender<Vec<u8>>> = OnceLock::new();
static QUEUED_FRAMES: AtomicU64 = AtomicU64::new(0);
static PLAYED_FRAMES: AtomicU64 = AtomicU64::new(0);

fn audio_tx() -> &'static SyncSender<Vec<u8>> {
    AUDIO_TX.get_or_init(|| {
        let (tx, rx) = sync_channel::<Vec<u8>>(32);
        std::thread::Builder::new().name("victory-audio".into()).spawn(move || {
            let mut proc = match Command::new("pw-cat").args(["-p", "--raw", "--rate", "48000", "--channels", "2", "--format", "f32", "--latency", "20ms", "-"]).stdin(Stdio::piped()).stderr(Stdio::null()).spawn()
                .or_else(|_| Command::new("paplay").args(["--raw", "--rate=48000", "--channels=2", "--format=float32le", "-"]).stdin(Stdio::piped()).stderr(Stdio::null()).spawn()) {
                Ok(p) => p, Err(_) => return,
            };
            let Some(mut stdin) = proc.stdin.take() else { return; };
            while let Ok(bytes) = rx.recv() {
                let frames = (bytes.len() / 8) as u64;
                if stdin.write_all(&bytes).is_err() || stdin.flush().is_err() { break; }
                PLAYED_FRAMES.fetch_add(frames, Ordering::Relaxed);
            }
        }).expect("spawning victory-audio"); tx
    })
}
pub fn push_f32_frames(samples: &[f32]) {
    if samples.is_empty() { return; }
    let bytes = unsafe { std::slice::from_raw_parts(samples.as_ptr().cast::<u8>(), std::mem::size_of_val(samples)) }.to_vec();
    if audio_tx().try_send(bytes).is_ok() { QUEUED_FRAMES.fetch_add((samples.len() / 2) as u64, Ordering::Relaxed); }
}
pub fn padding_frames() -> u32 { QUEUED_FRAMES.load(Ordering::Relaxed).saturating_sub(PLAYED_FRAMES.load(Ordering::Relaxed)).min(BUFFER_FRAMES as u64) as u32 }
pub fn play_test_tone() {
    let pcm: Vec<f32> = (0..SAMPLE_RATE as usize).flat_map(|i| { let t = i as f32 / 48_000.0; let e = (1.0 - t).powf(1.5) * 0.25; [(t * 440.0 * std::f32::consts::TAU).sin() * e, (t * 659.25 * std::f32::consts::TAU).sin() * e] }).collect();
    push_f32_frames(&pcm); std::thread::sleep(std::time::Duration::from_millis(1100));
}

#[repr(C)]
pub struct WaveFormatEx { pub wFormatTag: u16, pub nChannels: u16, pub nSamplesPerSec: u32, pub nAvgBytesPerSec: u32, pub nBlockAlign: u16, pub wBitsPerSample: u16, pub cbSize: u16 }
#[repr(C)]
pub struct ComObj { pub vtbl: *const *const c_void }
unsafe impl Sync for ComObj {}
#[repr(transparent)] pub struct Vtbl<const N: usize>([*const c_void; N]);
unsafe impl<const N: usize> Sync for Vtbl<N> {}

unsafe extern "win64" fn qi(this: *mut ComObj, _iid: *const u8, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() { return E_POINTER; }
    unsafe { *out = this.cast(); } S_OK
}
unsafe extern "win64" fn add_ref(_this: *mut ComObj) -> u32 { 1 }
unsafe extern "win64" fn release(_this: *mut ComObj) -> u32 { 1 }

static RENDER_VTBL: Vtbl<5> = Vtbl([qi as _, add_ref as _, release as _, render_get_buffer as _, render_release_buffer as _]);
static RENDER_OBJ: ComObj = ComObj { vtbl: RENDER_VTBL.0.as_ptr() };
static RENDER_BUF: OnceLock<Mutex<Vec<f32>>> = OnceLock::new();
fn render_buf() -> &'static Mutex<Vec<f32>> { RENDER_BUF.get_or_init(|| Mutex::new(vec![0.0; (BUFFER_FRAMES as usize) * 2])) }

unsafe extern "win64" fn render_get_buffer(_this: *mut ComObj, frames: u32, out: *mut *mut u8) -> HRESULT {
    if out.is_null() { return E_POINTER; }
    let mut b = render_buf().lock().unwrap();
    let need = (frames as usize) * 2;
    if b.len() < need { b.resize(need, 0.0); }
    unsafe { *out = b.as_mut_ptr().cast(); } S_OK
}
unsafe extern "win64" fn render_release_buffer(_this: *mut ComObj, frames: u32, flags: u32) -> HRESULT {
    let b = render_buf().lock().unwrap();
    let count = (frames as usize) * 2;
    if flags & 2 != 0 { push_f32_frames(&vec![0.0; count]); } else if count <= b.len() { push_f32_frames(&b[..count]); }
    S_OK
}

static CLIENT_VTBL: Vtbl<15> = Vtbl([qi as _, add_ref as _, release as _, client_init as _, client_buf_size as _, client_latency as _, client_padding as _, client_is_fmt as _, client_mix_fmt as _, client_period as _, client_start as _, client_stop as _, client_reset as _, client_event as _, client_service as _]);
static CLIENT_OBJ: ComObj = ComObj { vtbl: CLIENT_VTBL.0.as_ptr() };
unsafe extern "win64" fn client_init(_: *mut ComObj, _: i32, _: u32, _: i64, _: i64, _: *const WaveFormatEx, _: *const u8) -> HRESULT { S_OK }
unsafe extern "win64" fn client_buf_size(_: *mut ComObj, out: *mut u32) -> HRESULT { if !out.is_null() { unsafe { *out = BUFFER_FRAMES; } } S_OK }
unsafe extern "win64" fn client_latency(_: *mut ComObj, out: *mut i64) -> HRESULT { if !out.is_null() { unsafe { *out = 100_000; } } S_OK }
unsafe extern "win64" fn client_padding(_: *mut ComObj, out: *mut u32) -> HRESULT { if !out.is_null() { unsafe { *out = padding_frames(); } } S_OK }
unsafe extern "win64" fn client_is_fmt(_: *mut ComObj, _: i32, _: *const WaveFormatEx, close: *mut *mut WaveFormatEx) -> HRESULT { if !close.is_null() { unsafe { *close = std::ptr::null_mut(); } } S_OK }
unsafe extern "win64" fn client_mix_fmt(_: *mut ComObj, out: *mut *mut WaveFormatEx) -> HRESULT {
    if out.is_null() { return E_POINTER; }
    let fmt = Box::new(WaveFormatEx { wFormatTag: 3, nChannels: CHANNELS, nSamplesPerSec: SAMPLE_RATE, nAvgBytesPerSec: SAMPLE_RATE * 8, nBlockAlign: 8, wBitsPerSample: 32, cbSize: 0 });
    unsafe { *out = Box::into_raw(fmt); } S_OK
}
unsafe extern "win64" fn client_period(_: *mut ComObj, def: *mut i64, min: *mut i64) -> HRESULT { if !def.is_null() { unsafe { *def = 100_000; } } if !min.is_null() { unsafe { *min = 100_000; } } S_OK }
unsafe extern "win64" fn client_start(_: *mut ComObj) -> HRESULT { let _ = audio_tx(); S_OK }
unsafe extern "win64" fn client_stop(_: *mut ComObj) -> HRESULT { S_OK }
unsafe extern "win64" fn client_reset(_: *mut ComObj) -> HRESULT { S_OK }
unsafe extern "win64" fn client_event(_: *mut ComObj, _: *mut c_void) -> HRESULT { S_OK }
unsafe extern "win64" fn client_service(_: *mut ComObj, _iid: *const u8, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() { return E_POINTER; }
    unsafe { *out = std::ptr::addr_of!(RENDER_OBJ).cast_mut().cast(); } S_OK
}
static DEV_VTBL: Vtbl<7> = Vtbl([qi as _, add_ref as _, release as _, dev_activate as _, dev_props as _, dev_id as _, dev_state as _]);
static DEV_OBJ: ComObj = ComObj { vtbl: DEV_VTBL.0.as_ptr() };
unsafe extern "win64" fn dev_activate(_: *mut ComObj, _iid: *const u8, _: u32, _: *const c_void, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() { return E_POINTER; }
    unsafe { *out = std::ptr::addr_of!(CLIENT_OBJ).cast_mut().cast(); } S_OK
}
unsafe extern "win64" fn dev_props(_: *mut ComObj, _: u32, _: *mut *mut c_void) -> HRESULT { E_NOINTERFACE }
unsafe extern "win64" fn dev_id(_: *mut ComObj, _: *mut *mut u16) -> HRESULT { E_NOINTERFACE }
unsafe extern "win64" fn dev_state(_: *mut ComObj, st: *mut u32) -> HRESULT { if !st.is_null() { unsafe { *st = 1; } } S_OK }
static ENUM_VTBL: Vtbl<8> = Vtbl([qi as _, add_ref as _, release as _, enum_endpoints as _, enum_default as _, enum_get as _, enum_reg as _, enum_unreg as _]);
static ENUM_OBJ: ComObj = ComObj { vtbl: ENUM_VTBL.0.as_ptr() };
unsafe extern "win64" fn enum_endpoints(_: *mut ComObj, _: i32, _: u32, _: *mut *mut c_void) -> HRESULT { E_NOINTERFACE }
unsafe extern "win64" fn enum_default(_: *mut ComObj, _: i32, _: i32, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() { return E_POINTER; }
    unsafe { *out = std::ptr::addr_of!(DEV_OBJ).cast_mut().cast(); } S_OK
}
unsafe extern "win64" fn enum_get(_: *mut ComObj, _: *const u16, out: *mut *mut c_void) -> HRESULT { unsafe { enum_default(std::ptr::null_mut(), 0, 0, out) } }
unsafe extern "win64" fn enum_reg(_: *mut ComObj, _: *mut c_void) -> HRESULT { S_OK }
unsafe extern "win64" fn enum_unreg(_: *mut ComObj, _: *mut c_void) -> HRESULT { S_OK }
pub fn create_mmdevice_enumerator(out: *mut *mut c_void) -> HRESULT {
    if out.is_null() { return E_POINTER; }
    unsafe { *out = std::ptr::addr_of!(ENUM_OBJ).cast_mut().cast(); } S_OK
}
