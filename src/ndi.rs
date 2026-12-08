//! NDI receive and send, loaded at run time from the NDI runtime that NDI Tools installs
//! (Processing.NDI.Lib.x64.dll on Windows, libndi.so on Linux). Nothing from the NDI SDK is
//! linked at build time, so the app still starts on a PC without NDI; NDI cameras and NDI
//! outputs then report "NDI runtime not found".
//!
//! Struct layouts follow the public NDI SDK headers (Processing.NDI.structs.h).

use anyhow::{anyhow, Result};
use libloading::Library;
use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::OnceLock;

pub const FOURCC_UYVY: u32 = fourcc(b"UYVY");
pub const FOURCC_BGRA: u32 = fourcc(b"BGRA");
pub const FOURCC_BGRX: u32 = fourcc(b"BGRX");
pub const FOURCC_RGBA: u32 = fourcc(b"RGBA");
pub const FOURCC_RGBX: u32 = fourcc(b"RGBX");
pub const FOURCC_NV12: u32 = fourcc(b"NV12");

const fn fourcc(c: &[u8; 4]) -> u32 {
    (c[0] as u32) | ((c[1] as u32) << 8) | ((c[2] as u32) << 16) | ((c[3] as u32) << 24)
}

const FRAME_TYPE_VIDEO: i32 = 1;
const COLOR_UYVY_BGRA: i32 = 1;
const BANDWIDTH_HIGHEST: i32 = 100;
const FRAME_FORMAT_PROGRESSIVE: i32 = 1;
const TIMECODE_SYNTHESIZE: i64 = i64::MAX;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Source {
    pub p_ndi_name: *const c_char,
    pub p_url_address: *const c_char,
}

#[repr(C)]
struct FindCreate {
    show_local_sources: bool,
    p_groups: *const c_char,
    p_extra_ips: *const c_char,
}

#[repr(C)]
struct RecvCreateV3 {
    source_to_connect_to: Source,
    color_format: i32,
    bandwidth: i32,
    allow_video_fields: bool,
    p_ndi_recv_name: *const c_char,
}

#[repr(C)]
struct SendCreate {
    p_ndi_name: *const c_char,
    p_groups: *const c_char,
    clock_video: bool,
    clock_audio: bool,
}

#[repr(C)]
pub struct VideoFrameV2 {
    pub xres: i32,
    pub yres: i32,
    pub fourcc: u32,
    pub frame_rate_n: i32,
    pub frame_rate_d: i32,
    pub picture_aspect_ratio: f32,
    pub frame_format_type: i32,
    pub timecode: i64,
    pub p_data: *mut u8,
    pub line_stride_in_bytes: i32,
    pub p_metadata: *const c_char,
    pub timestamp: i64,
}

impl VideoFrameV2 {
    fn zeroed() -> Self {
        VideoFrameV2 {
            xres: 0,
            yres: 0,
            fourcc: 0,
            frame_rate_n: 0,
            frame_rate_d: 0,
            picture_aspect_ratio: 0.0,
            frame_format_type: 0,
            timecode: 0,
            p_data: std::ptr::null_mut(),
            line_stride_in_bytes: 0,
            p_metadata: std::ptr::null(),
            timestamp: 0,
        }
    }
}

type Inst = *mut c_void;

struct Api {
    _lib: Library,
    find_create_v2: unsafe extern "C" fn(*const FindCreate) -> Inst,
    find_destroy: unsafe extern "C" fn(Inst),
    find_wait_for_sources: unsafe extern "C" fn(Inst, u32) -> bool,
    find_get_current_sources: unsafe extern "C" fn(Inst, *mut u32) -> *const Source,
    recv_create_v3: unsafe extern "C" fn(*const RecvCreateV3) -> Inst,
    recv_destroy: unsafe extern "C" fn(Inst),
    recv_capture_v2: unsafe extern "C" fn(Inst, *mut VideoFrameV2, *mut c_void, *mut c_void, u32) -> i32,
    recv_free_video_v2: unsafe extern "C" fn(Inst, *const VideoFrameV2),
    send_create: unsafe extern "C" fn(*const SendCreate) -> Inst,
    send_destroy: unsafe extern "C" fn(Inst),
    send_send_video_v2: unsafe extern "C" fn(Inst, *const VideoFrameV2),
}

unsafe impl Send for Api {}
unsafe impl Sync for Api {}

static API: OnceLock<Result<Api, String>> = OnceLock::new();

fn candidates() -> Vec<String> {
    let mut v = Vec::new();
    if cfg!(windows) {
        for var in ["NDI_RUNTIME_DIR_V6", "NDI_RUNTIME_DIR_V5", "NDI_RUNTIME_DIR_V4"] {
            if let Ok(dir) = std::env::var(var) {
                v.push(format!("{}\\Processing.NDI.Lib.x64.dll", dir.trim_end_matches('\\')));
            }
        }
        v.push("Processing.NDI.Lib.x64.dll".into());
    } else if cfg!(target_os = "macos") {
        v.push("/usr/local/lib/libndi.dylib".into());
        v.push("libndi.dylib".into());
    } else {
        v.extend(["libndi.so.6", "libndi.so.5", "libndi.so"].map(String::from));
    }
    v
}

fn load() -> Result<Api, String> {
    let mut last = String::from("NDI runtime not found (install NDI Tools)");
    for path in candidates() {
        let lib = match unsafe { Library::new(&path) } {
            Ok(l) => l,
            Err(e) => {
                last = format!("NDI runtime not found ({path}: {e})");
                continue;
            }
        };
        unsafe {
            macro_rules! sym {
                ($n:literal) => {
                    *lib.get($n).map_err(|e| format!("NDI runtime is missing {}: {e}", String::from_utf8_lossy($n)))?
                };
            }
            let init: unsafe extern "C" fn() -> bool = sym!(b"NDIlib_initialize\0");
            if !init() {
                return Err("NDI could not start on this CPU".into());
            }
            let api = Api {
                find_create_v2: sym!(b"NDIlib_find_create_v2\0"),
                find_destroy: sym!(b"NDIlib_find_destroy\0"),
                find_wait_for_sources: sym!(b"NDIlib_find_wait_for_sources\0"),
                find_get_current_sources: sym!(b"NDIlib_find_get_current_sources\0"),
                recv_create_v3: sym!(b"NDIlib_recv_create_v3\0"),
                recv_destroy: sym!(b"NDIlib_recv_destroy\0"),
                recv_capture_v2: sym!(b"NDIlib_recv_capture_v2\0"),
                recv_free_video_v2: sym!(b"NDIlib_recv_free_video_v2\0"),
                send_create: sym!(b"NDIlib_send_create\0"),
                send_destroy: sym!(b"NDIlib_send_destroy\0"),
                send_send_video_v2: sym!(b"NDIlib_send_send_video_v2\0"),
                _lib: lib,
            };
            return Ok(api);
        }
    }
    Err(last)
}

fn api() -> Result<&'static Api> {
    API.get_or_init(load).as_ref().map_err(|e| anyhow!(e.clone()))
}

pub fn available() -> Result<(), String> {
    api().map(|_| ()).map_err(|e| e.to_string())
}

/// Names of the NDI sources visible on the network, e.g. "OBS-PC (SCC Replay - Observer)".
pub fn list_sources(wait_ms: u32) -> Result<Vec<String>> {
    let api = api()?;
    unsafe {
        let fc = FindCreate { show_local_sources: true, p_groups: std::ptr::null(), p_extra_ips: std::ptr::null() };
        let f = (api.find_create_v2)(&fc);
        if f.is_null() {
            return Err(anyhow!("NDI find failed"));
        }
        (api.find_wait_for_sources)(f, wait_ms);
        let mut n: u32 = 0;
        let p = (api.find_get_current_sources)(f, &mut n);
        let mut out = Vec::new();
        for i in 0..n as usize {
            let s = *p.add(i);
            if !s.p_ndi_name.is_null() {
                out.push(CStr::from_ptr(s.p_ndi_name).to_string_lossy().into_owned());
            }
        }
        (api.find_destroy)(f);
        Ok(out)
    }
}

/// Pick the full NDI name that matches what the user typed: an exact full name, or the part
/// in brackets ("SCC Replay - Observer"), case-insensitive.
pub fn match_source(sources: &[String], wanted: &str) -> Option<String> {
    let w = wanted.trim().to_lowercase();
    sources
        .iter()
        .find(|s| s.to_lowercase() == w)
        .or_else(|| {
            sources.iter().find(|s| {
                let l = s.to_lowercase();
                l.rfind('(').map(|i| l[i + 1..].trim_end_matches(')').trim() == w).unwrap_or(false)
            })
        })
        .or_else(|| sources.iter().find(|s| s.to_lowercase().contains(&w)))
        .cloned()
}

pub struct Frame<'a> {
    pub width: usize,
    pub height: usize,
    pub fourcc: u32,
    pub stride: usize,
    pub data: &'a [u8],
}

pub struct Receiver {
    inst: Inst,
    _name: CString,
}
unsafe impl Send for Receiver {}

impl Receiver {
    pub fn connect(full_name: &str, recv_name: &str) -> Result<Self> {
        let api = api()?;
        let name = CString::new(full_name)?;
        let rname = CString::new(recv_name)?;
        let rc = RecvCreateV3 {
            source_to_connect_to: Source { p_ndi_name: name.as_ptr(), p_url_address: std::ptr::null() },
            color_format: COLOR_UYVY_BGRA,
            bandwidth: BANDWIDTH_HIGHEST,
            allow_video_fields: false,
            p_ndi_recv_name: rname.as_ptr(),
        };
        let inst = unsafe { (api.recv_create_v3)(&rc) };
        if inst.is_null() {
            return Err(anyhow!("NDI receiver could not be created"));
        }
        Ok(Receiver { inst, _name: name })
    }

    /// Waits up to `timeout_ms` for a video frame and hands it to `f`. Returns false on timeout.
    pub fn capture<F: FnOnce(Frame)>(&self, timeout_ms: u32, f: F) -> Result<bool> {
        let api = api()?;
        let mut v = VideoFrameV2::zeroed();
        let t = unsafe {
            (api.recv_capture_v2)(self.inst, &mut v, std::ptr::null_mut(), std::ptr::null_mut(), timeout_ms)
        };
        if t != FRAME_TYPE_VIDEO {
            return Ok(false);
        }
        let stride = v.line_stride_in_bytes.max(0) as usize;
        let len = stride * v.yres.max(0) as usize;
        if !v.p_data.is_null() && len > 0 {
            let data = unsafe { std::slice::from_raw_parts(v.p_data, len) };
            f(Frame { width: v.xres as usize, height: v.yres as usize, fourcc: v.fourcc, stride, data });
        }
        unsafe { (api.recv_free_video_v2)(self.inst, &v) };
        Ok(true)
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        if let Ok(api) = api() {
            unsafe { (api.recv_destroy)(self.inst) };
        }
    }
}

pub struct Sender {
    inst: Inst,
    _name: CString,
}
unsafe impl Send for Sender {}

impl Sender {
    pub fn new(name: &str) -> Result<Self> {
        let api = api()?;
        let cname = CString::new(name)?;
        let sc = SendCreate { p_ndi_name: cname.as_ptr(), p_groups: std::ptr::null(), clock_video: false, clock_audio: false };
        let inst = unsafe { (api.send_create)(&sc) };
        if inst.is_null() {
            return Err(anyhow!("NDI output could not be created"));
        }
        Ok(Sender { inst, _name: cname })
    }

    /// Sends one UYVY frame (synchronous send: NDI copies before returning).
    /// NV12 frame: Y plane (width x height) followed by interleaved UV (width x height/2).
    pub fn send_nv12(&self, data: &[u8], width: usize, height: usize, fps_n: i32, fps_d: i32) {
        self.send(data, FOURCC_NV12, width, width, height, fps_n, fps_d)
    }
    #[allow(dead_code)]
    pub fn send_uyvy(&self, data: &[u8], width: usize, height: usize, fps_n: i32, fps_d: i32) {
        self.send(data, FOURCC_UYVY, width * 2, width, height, fps_n, fps_d)
    }
    #[allow(clippy::too_many_arguments)]
    fn send(&self, data: &[u8], fourcc: u32, stride: usize, width: usize, height: usize, fps_n: i32, fps_d: i32) {
        let Ok(api) = api() else { return };
        let v = VideoFrameV2 {
            xres: width as i32,
            yres: height as i32,
            fourcc,
            frame_rate_n: fps_n,
            frame_rate_d: fps_d,
            picture_aspect_ratio: width as f32 / height as f32,
            frame_format_type: FRAME_FORMAT_PROGRESSIVE,
            timecode: TIMECODE_SYNTHESIZE,
            p_data: data.as_ptr() as *mut u8,
            line_stride_in_bytes: stride as i32,
            p_metadata: std::ptr::null(),
            timestamp: 0,
        };
        unsafe { (api.send_send_video_v2)(self.inst, &v) };
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        if let Ok(api) = api() {
            unsafe { (api.send_destroy)(self.inst) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn matches_by_stream_name() {
        let s = vec!["OBS-PC (SCC Replay - Observer)".to_string(), "OBS-PC (SCC Replay - Ball cam)".to_string()];
        assert_eq!(match_source(&s, "scc replay - ball cam").as_deref(), Some("OBS-PC (SCC Replay - Ball cam)"));
        assert_eq!(match_source(&s, "OBS-PC (SCC Replay - Observer)").as_deref(), Some("OBS-PC (SCC Replay - Observer)"));
        assert!(match_source(&s, "Nope").is_none());
    }
    #[test]
    fn fourcc_values() {
        assert_eq!(FOURCC_UYVY, 0x5956_5955);
    }
}
