//! A replay channel (A, B, ...): plays any camera from any moment at any speed, steps frames,
//! switches angle, and sends the result out over NDI plus a JPEG preview for the operator screen.
//!
//! Decoding: an ffmpeg process reads the camera's segments from the wanted moment and pipes raw
//! UYVY frames here. Decoded frames are kept in a cache so pausing, frame stepping and reverse
//! play come from memory; leaving the cache restarts the decoder at the new spot.

use crate::config::now_ms;
use crate::index::CamIndex;
use crate::ndi;
use crate::recorder::CamRuntime;
use parking_lot::{Mutex, RwLock};
use serde::Serialize;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub type Cams = Arc<RwLock<Vec<Arc<CamRuntime>>>>;

#[derive(Clone, Debug, Serialize)]
pub struct QueueItem {
    pub event_id: u32,
    pub cam: usize,
    pub in_ms: f64,
    pub out_ms: f64,
    pub speed: f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct ChState {
    pub name: String,
    pub cam: usize,
    /// Wall-clock ms of the frame on the output; None before anything was shown.
    pub pos_ms: Option<f64>,
    /// Percent; negative plays in reverse.
    pub speed: f64,
    pub playing: bool,
    /// Shows the camera a moment behind live while nothing is cued.
    pub follow_live: bool,
    pub in_ms: Option<f64>,
    pub out_ms: Option<f64>,
    pub event_id: Option<u32>,
    pub playlist: Option<u32>,
    pub queue: Vec<QueueItem>,
    pub on_air: bool,
    pub message: String,
}

pub struct Channel {
    pub state: Mutex<ChState>,
    pub preview: Mutex<Option<Arc<Vec<u8>>>>,
    stop: AtomicBool,
}

#[derive(Clone)]
pub struct PlaySettings {
    pub ffmpeg: PathBuf,
    pub width: usize,
    pub height: usize,
    pub fps: u32,
    pub cache_frames: usize,
    pub tmp_dir: PathBuf,
}

struct Frame {
    t: f64,
    data: Arc<Vec<u8>>,
}

struct Decoder {
    cam: usize,
    rx: Receiver<Frame>,
    child: Child,
}

impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Channel {
    pub fn new(name: &str, cam: usize) -> Arc<Self> {
        Arc::new(Channel {
            state: Mutex::new(ChState {
                name: name.to_string(),
                cam,
                pos_ms: None,
                speed: 100.0,
                playing: false,
                follow_live: true,
                in_ms: None,
                out_ms: None,
                event_id: None,
                playlist: None,
                queue: vec![],
                on_air: false,
                message: String::new(),
            }),
            preview: Mutex::new(None),
            stop: AtomicBool::new(false),
        })
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    /// Cue a span on this channel, paused at its In point.
    pub fn cue(&self, cam: usize, in_ms: f64, out_ms: f64, speed: f64, event_id: Option<u32>) {
        let mut s = self.state.lock();
        s.cam = cam;
        s.in_ms = Some(in_ms);
        s.out_ms = Some(out_ms);
        s.pos_ms = Some(in_ms);
        s.speed = speed;
        s.playing = false;
        s.follow_live = false;
        s.event_id = event_id;
        s.playlist = None;
        s.queue.clear();
    }

    pub fn go_live(&self) {
        let mut s = self.state.lock();
        s.follow_live = true;
        s.playing = false;
        s.in_ms = None;
        s.out_ms = None;
        s.event_id = None;
        s.playlist = None;
        s.queue.clear();
    }

    pub fn start(self: &Arc<Self>, cams: Cams, set: PlaySettings) {
        let ch = self.clone();
        std::thread::Builder::new().name(format!("ch{}", self.state.lock().name)).spawn(move || ch.run(cams, set)).expect("spawn channel");
    }

    fn run(self: Arc<Self>, cams: Cams, set: PlaySettings) {
        let name = self.state.lock().name.clone();
        let sender = match ndi::Sender::new(&format!("SCC Replay {name}")) {
            Ok(s) => Some(s),
            Err(e) => {
                self.state.lock().message = format!("NDI output off: {e}");
                None
            }
        };
        let dur = 1000.0 / set.fps as f64;
        let black: Arc<Vec<u8>> = Arc::new([0x80u8, 0x10].repeat(set.width * set.height));
        let mut cache: VecDeque<Frame> = VecDeque::new();
        let mut dec: Option<Decoder> = None;
        let mut current = black.clone();
        let mut deadline = Instant::now();
        let mut tick: u64 = 0;
        while !self.stop.load(Ordering::SeqCst) {
            deadline += Duration::from_secs_f64(dur / 1000.0);
            let now = Instant::now();
            if deadline > now {
                std::thread::sleep(deadline - now);
            } else if now - deadline > Duration::from_millis(200) {
                deadline = now;
            }
            tick += 1;

            let cam_rt = {
                let cams = cams.read();
                let c = self.state.lock().cam;
                cams.get(c).cloned()
            };
            let Some(cam_rt) = cam_rt else {
                self.out(&sender, &black, &set, tick);
                continue;
            };
            let idx = cam_rt.index.lock().clone();
            let latest = idx.latest();

            // Advance the play head.
            let (cam, pos, speed) = {
                let mut s = self.state.lock();
                if s.follow_live {
                    s.pos_ms = latest.map(|l| l - 300.0);
                } else if s.playing {
                    if let Some(p) = s.pos_ms {
                        let mut np = p + s.speed / 100.0 * dur;
                        if s.speed > 0.0 {
                            if let Some(o) = s.out_ms {
                                if np >= o {
                                    np = o;
                                    if let Some(next) = (!s.queue.is_empty()).then(|| s.queue.remove(0)) {
                                        s.cam = next.cam;
                                        s.in_ms = Some(next.in_ms);
                                        s.out_ms = Some(next.out_ms);
                                        s.speed = next.speed;
                                        s.event_id = Some(next.event_id);
                                        np = next.in_ms;
                                    } else {
                                        s.playing = false;
                                    }
                                }
                            }
                        } else if s.speed < 0.0 {
                            if let Some(i) = s.in_ms {
                                if np <= i {
                                    np = i;
                                    s.playing = false;
                                }
                            }
                        }
                        if let Some(l) = latest {
                            if np > l - 150.0 {
                                np = l - 150.0;
                            }
                        }
                        s.pos_ms = Some(np);
                    }
                }
                if let (Some(p), Some(c)) = (s.pos_ms, idx.clamp(s.pos_ms.unwrap_or(0.0))) {
                    if (p - c).abs() > 1.0 {
                        s.pos_ms = Some(c);
                    }
                }
                (s.cam, s.pos_ms, s.speed)
            };
            let Some(pos) = pos else {
                self.out(&sender, &current, &set, tick);
                continue;
            };
            match self.frame_at(&idx, cam, pos, speed, &mut cache, &mut dec, &set) {
                Ok(Some(f)) => current = f,
                Ok(None) => {}
                Err(e) => self.state.lock().message = e,
            }
            self.out(&sender, &current, &set, tick);
        }
    }

    fn out(&self, sender: &Option<ndi::Sender>, frame: &Arc<Vec<u8>>, set: &PlaySettings, tick: u64) {
        if let Some(s) = sender {
            s.send_uyvy(frame, set.width, set.height, set.fps as i32, 1);
        }
        if tick % 6 == 0 {
            if let Some(j) = uyvy_to_jpeg(frame, set.width, set.height, 384) {
                *self.preview.lock() = Some(Arc::new(j));
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn frame_at(
        &self,
        idx: &CamIndex,
        cam: usize,
        pos: f64,
        speed: f64,
        cache: &mut VecDeque<Frame>,
        dec: &mut Option<Decoder>,
        set: &PlaySettings,
    ) -> Result<Option<Arc<Vec<u8>>>, String> {
        let dur = 1000.0 / set.fps as f64;
        if dec.as_ref().map(|d| d.cam != cam).unwrap_or(false) {
            *dec = None;
            cache.clear();
        }
        let in_cache = |c: &VecDeque<Frame>| match (c.front(), c.back()) {
            (Some(a), Some(b)) => pos >= a.t - dur / 2.0 && pos <= b.t + dur / 2.0,
            _ => false,
        };
        if in_cache(cache) {
            return Ok(nearest(cache, pos));
        }
        let ahead_ok = cache.back().map(|b| pos > b.t && pos - b.t < 3000.0).unwrap_or(false) && dec.is_some();
        if !ahead_ok {
            // Jumped, switched angle, or reversed out of the cache: restart decoding.
            *dec = None;
            cache.clear();
            let start = if speed < 0.0 { pos - 1500.0 } else { pos };
            let start = idx.clamp(start).unwrap_or(start);
            *dec = Some(spawn_decoder(idx, cam, start, set, &self.state.lock().name)?);
        }
        let budget = if ahead_ok { Duration::from_millis(30) } else { Duration::from_millis(2000) };
        let t0 = Instant::now();
        while cache.back().map(|b| b.t < pos - dur / 2.0).unwrap_or(true) {
            let Some(d) = dec.as_ref() else { break };
            let left = budget.saturating_sub(t0.elapsed());
            match d.rx.recv_timeout(left.max(Duration::from_millis(1))) {
                Ok(f) => {
                    cache.push_back(f);
                    while cache.len() > set.cache_frames.max(30) {
                        cache.pop_front();
                    }
                }
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => {
                    *dec = None;
                    break;
                }
            }
            if t0.elapsed() >= budget {
                break;
            }
        }
        Ok(nearest(cache, pos))
    }
}

fn nearest(cache: &VecDeque<Frame>, pos: f64) -> Option<Arc<Vec<u8>>> {
    if cache.is_empty() {
        return None;
    }
    let i = cache.partition_point(|f| f.t < pos);
    let pick = if i == 0 {
        0
    } else if i >= cache.len() {
        cache.len() - 1
    } else if (cache[i].t - pos).abs() < (pos - cache[i - 1].t).abs() {
        i
    } else {
        i - 1
    };
    Some(cache[pick].data.clone())
}

fn spawn_decoder(idx: &CamIndex, cam: usize, t: f64, set: &PlaySettings, ch: &str) -> Result<Decoder, String> {
    let i = idx.find(t).ok_or("Nothing recorded at that moment yet")?;
    let seg = &idx.segs[i];
    let off = ((t - seg.start_ms) / 1000.0).max(0.0);
    let first_t = seg.start_ms + off * 1000.0;
    let list = set.tmp_dir.join(format!("play-{ch}.ffconcat"));
    std::fs::create_dir_all(&set.tmp_dir).map_err(|e| e.to_string())?;
    std::fs::File::create(&list).and_then(|mut f| f.write_all(idx.concat_list(i, 600).as_bytes())).map_err(|e| e.to_string())?;
    let mut c = Command::new(&set.ffmpeg);
    c.args(["-hide_banner", "-loglevel", "error", "-f", "concat", "-safe", "0", "-ss", &format!("{off:.3}"), "-i"])
        .arg(&list)
        .args(["-vf", &format!("scale={}:{},fps={}", set.width, set.height, set.fps), "-pix_fmt", "uyvy422", "-an", "-f", "rawvideo", "pipe:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000);
    }
    let mut child = c.spawn().map_err(|e| format!("ffmpeg could not start: {e}"))?;
    let mut out = child.stdout.take().unwrap();
    let (tx, rx) = sync_channel::<Frame>(6);
    let size = set.width * set.height * 2;
    let dur = 1000.0 / set.fps as f64;
    std::thread::spawn(move || {
        let mut n = 0f64;
        loop {
            let mut buf = vec![0u8; size];
            if out.read_exact(&mut buf).is_err() {
                break;
            }
            if tx.send(Frame { t: first_t + n * dur, data: Arc::new(buf) }).is_err() {
                break;
            }
            n += 1.0;
        }
    });
    Ok(Decoder { cam, rx, child })
}

/// Small RGB JPEG from a UYVY frame (BT.709 limited range), `out_w` pixels wide.
pub fn uyvy_to_jpeg(data: &[u8], w: usize, h: usize, out_w: usize) -> Option<Vec<u8>> {
    if data.len() < w * h * 2 || w == 0 {
        return None;
    }
    let step = (w / out_w).max(1);
    let (ow, oh) = (w / step, h / step);
    let mut rgb = Vec::with_capacity(ow * oh * 3);
    for oy in 0..oh {
        let row = oy * step * w * 2;
        for ox in 0..ow {
            let x = ox * step;
            let m = row + (x / 2) * 4;
            let (u, v) = (data[m] as f32 - 128.0, data[m + 2] as f32 - 128.0);
            let y = (data[m + if x % 2 == 0 { 1 } else { 3 }] as f32 - 16.0) * 1.164;
            let r = y + 1.793 * v;
            let g = y - 0.213 * u - 0.533 * v;
            let b = y + 2.112 * u;
            rgb.extend([r, g, b].map(|c| c.clamp(0.0, 255.0) as u8));
        }
    }
    let mut buf = Vec::new();
    jpeg_encoder::Encoder::new(&mut buf, 70).encode(&rgb, ow as u16, oh as u16, jpeg_encoder::ColorType::Rgb).ok()?;
    Some(buf)
}

pub fn live_now() -> f64 {
    now_ms() as f64
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn black_frame_jpeg() {
        let f = [0x80u8, 0x10].repeat(64 * 36);
        let j = uyvy_to_jpeg(&f, 64, 36, 32).unwrap();
        assert_eq!(&j[..2], &[0xFF, 0xD8]);
    }
    #[test]
    fn nearest_frame() {
        let mut c = VecDeque::new();
        for i in 0..5 {
            c.push_back(Frame { t: i as f64 * 10.0, data: Arc::new(vec![i as u8]) });
        }
        assert_eq!(nearest(&c, 21.0).unwrap()[0], 2);
        assert_eq!(nearest(&c, 26.0).unwrap()[0], 3);
        assert_eq!(nearest(&c, -5.0).unwrap()[0], 0);
        assert_eq!(nearest(&c, 99.0).unwrap()[0], 4);
    }
}
