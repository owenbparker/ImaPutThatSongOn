//! A replay channel (A, B, ...): plays any camera from any moment at any speed, steps frames,
//! switches angle, and sends the result out over NDI plus a JPEG preview for the operator screen.
//!
//! Decoding: an ffmpeg process (NVIDIA/D3D11 hardware decode when available) is fed the camera's
//! segment files one after another through its stdin, so it keeps decoding as new segments are
//! recorded, and pipes raw NV12 frames here (NDI takes NV12 as is, no conversion). Decoded frames
//! are kept in a cache so pausing, frame stepping and reverse play come from memory; leaving the
//! cache restarts the decoder at the new spot. The playback loop never waits on the decoder for
//! more than one frame, so the output keeps its frame rate.

use crate::config::now_ms;
use crate::ndi;
use crate::recorder::CamRuntime;
use parking_lot::{Mutex, RwLock};
use serde::Serialize;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub type Cams = Arc<RwLock<Vec<Arc<CamRuntime>>>>;

/// How far behind the newest recorded frame a channel shows when following live. Segments land
/// once a second, so anything less than that would stall every second.
const LIVE_DELAY_MS: f64 = 1100.0;

#[derive(Clone, Debug, Serialize)]
pub struct QueueItem {
    pub event_id: u32,
    pub cam: usize,
    pub in_ms: f64,
    pub out_ms: f64,
    pub speed: f64,
}

/// Numbers for the on-screen performance readout, refreshed every second.
#[derive(Clone, Debug, Serialize, Default)]
pub struct ChStats {
    /// Frames sent out per second (should equal the project frame rate).
    pub out_fps: f64,
    /// Different pictures per second on the output (60 at 100% speed on 60p footage).
    pub new_fps: f64,
    /// Frames the decoder delivered per second.
    pub decode_fps: f64,
    /// Ticks that came more than one frame late (playback thread starved) in the last second.
    pub late: u64,
    /// Ticks where the wanted frame had not been decoded yet (repeat of the previous picture).
    pub waits: u64,
    /// Decoder restarts in the last second (jumps, angle changes, reverse past the cache).
    pub restarts: u64,
    pub decoder: String,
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
    pub stats: ChStats,
}

pub struct Channel {
    pub state: Mutex<ChState>,
    pub preview: Mutex<Option<Arc<Vec<u8>>>>,
    /// Bumped on every new preview picture (the operator screen streams on change).
    pub preview_seq: AtomicU64,
    /// Output listeners (OBS source feeds): every output frame is offered to each, dropped if busy.
    pub taps: Mutex<Vec<SyncSender<Arc<Vec<u8>>>>>,
    stop: AtomicBool,
}

#[derive(Clone)]
pub struct PlaySettings {
    pub ffmpeg: PathBuf,
    pub width: usize,
    pub height: usize,
    pub fps: u32,
    pub cache_frames: usize,
    /// ffmpeg -hwaccel value ("cuda", "d3d11va", "auto"; "" = software).
    pub hwaccel: String,
    /// Width of the operator-screen preview of this channel.
    pub preview_width: usize,
    /// Preview pictures per second.
    pub preview_fps: u32,
}

struct Frame {
    t: f64,
    data: Arc<Vec<u8>>,
}

/// Reverse play: the 2 s before the cache, decoded ahead of time and put in front of the cache.
struct BackFill {
    dec: Decoder,
    frames: Vec<Frame>,
    until: f64,
}

struct Decoder {
    cam: usize,
    rx: Receiver<Frame>,
    child: Child,
    stop: Arc<AtomicBool>,
    decoded: Arc<AtomicU64>,
}

impl Drop for Decoder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn nv12_black(w: usize, h: usize) -> Vec<u8> {
    let mut v = vec![16u8; w * h];
    v.resize(w * h * 3 / 2, 128);
    v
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
                stats: ChStats::default(),
            }),
            preview: Mutex::new(None),
            preview_seq: AtomicU64::new(0),
            taps: Mutex::new(Vec::new()),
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
        let (ptx, prx) = sync_channel::<Arc<Vec<u8>>>(1);
        let pv = self.clone();
        let (w, h, pw) = (set.width, set.height, set.preview_width);
        std::thread::Builder::new()
            .name(format!("pv{}", self.state.lock().name))
            .spawn(move || {
                // JPEG for the operator screen, off the playback thread so it never costs output frames.
                for f in prx {
                    if let Some(j) = nv12_to_jpeg(&f, w, h, pw) {
                        *pv.preview.lock() = Some(Arc::new(j));
                        pv.preview_seq.fetch_add(1, Ordering::Relaxed);
                    }
                }
            })
            .expect("spawn preview");
        std::thread::Builder::new().name(format!("ch{}", self.state.lock().name)).spawn(move || ch.run(cams, set, ptx)).expect("spawn channel");
    }

    fn run(self: Arc<Self>, cams: Cams, set: PlaySettings, preview_tx: SyncSender<Arc<Vec<u8>>>) {
        let name = self.state.lock().name.clone();
        let sender = match ndi::Sender::new(&format!("SCC Replay {name}")) {
            Ok(s) => Some(s),
            Err(e) => {
                self.state.lock().message = format!("NDI output off: {e}");
                None
            }
        };
        let dur = 1000.0 / set.fps as f64;
        let black: Arc<Vec<u8>> = Arc::new(nv12_black(set.width, set.height));
        let mut cache: VecDeque<Frame> = VecDeque::new();
        let mut dec: Option<Decoder> = None;
        let mut current = black.clone();
        let frame_len = Duration::from_secs_f64(dur / 1000.0);
        let mut deadline = Instant::now();
        let mut tick: u64 = 0;
        let mut cache_cam: Option<usize> = None;
        let mut back: Option<BackFill> = None;
        let preview_every = (set.fps / set.preview_fps.max(1)).max(1) as u64;
        // stats
        let mut win = Instant::now();
        let (mut n_out, mut n_new, mut n_late, mut n_wait, mut n_restart) = (0u64, 0u64, 0u64, 0u64, 0u64);
        let mut decoded_base = 0u64;
        let mut decoded_total = 0u64;
        while !self.stop.load(Ordering::SeqCst) {
            deadline += frame_len;
            let now = Instant::now();
            if deadline > now {
                std::thread::sleep(deadline - now);
            } else if now - deadline > frame_len {
                n_late += 1;
                if now - deadline > Duration::from_millis(200) {
                    deadline = now;
                }
            }
            tick += 1;

            let (cam_no, rt) = {
                let c = self.state.lock().cam;
                (c, cams.read().get(c).cloned())
            };
            let Some(rt) = rt else {
                self.out(&sender, &black, &set, tick, preview_every, &preview_tx);
                n_out += 1;
                continue;
            };
            let (earliest, latest) = {
                let i = rt.index.lock();
                (i.earliest(), i.latest())
            };

            // Advance the play head.
            let (pos, speed) = {
                let mut s = self.state.lock();
                if s.follow_live {
                    s.pos_ms = latest.map(|l| match s.pos_ms {
                        // keep moving in real time while within a sensible distance of live
                        Some(p) if p > l - 3000.0 && p < l => (p + dur).min(l - 20.0),
                        _ => l - LIVE_DELAY_MS,
                    });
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
                            np = np.min(l - 20.0);
                        }
                        s.pos_ms = Some(np);
                    }
                }
                if let (Some(p), Some(a), Some(b)) = (s.pos_ms, earliest, latest) {
                    s.pos_ms = Some(p.max(a).min(b - 1.0));
                }
                (s.pos_ms, s.speed)
            };
            if self.state.lock().cam != cam_no {
                // a playlist moved to another camera this tick; pick it up next tick
                self.out(&sender, &current, &set, tick, preview_every, &preview_tx);
                n_out += 1;
                continue;
            }
            if cache_cam != Some(cam_no) {
                // Angle switch: the cached frames belong to the other camera.
                cache.clear();
                dec = None;
                back = None;
                cache_cam = Some(cam_no);
            }
            if let Some(pos) = pos {
                backfill(&rt, cam_no, pos, speed, earliest, &mut cache, &mut back, &set);
                match self.frame_at(&rt, cam_no, pos, speed, &mut cache, &mut dec, &set, &mut n_restart) {
                    Ok(Some(f)) => {
                        if !Arc::ptr_eq(&f, &current) {
                            n_new += 1;
                        }
                        current = f;
                    }
                    Ok(None) => n_wait += 1,
                    Err(e) => self.state.lock().message = e,
                }
                if let Some(back) = cache.back() {
                    if back.t < pos - dur {
                        n_wait += 1;
                    }
                }
            }
            self.out(&sender, &current, &set, tick, preview_every, &preview_tx);
            n_out += 1;

            if let Some(d) = &dec {
                let v = d.decoded.load(Ordering::Relaxed);
                decoded_total += v.saturating_sub(decoded_base);
                decoded_base = v;
            } else {
                decoded_base = 0;
            }
            let el = win.elapsed().as_secs_f64();
            if el >= 1.0 {
                let mut s = self.state.lock();
                s.stats = ChStats {
                    out_fps: (n_out as f64 / el * 10.0).round() / 10.0,
                    new_fps: (n_new as f64 / el * 10.0).round() / 10.0,
                    decode_fps: (decoded_total as f64 / el * 10.0).round() / 10.0,
                    late: n_late,
                    waits: n_wait,
                    restarts: n_restart,
                    decoder: if set.hwaccel.is_empty() { "CPU".into() } else { format!("hw: {}", set.hwaccel) },
                };
                if s.message.starts_with("Nothing recorded") && dec.is_some() {
                    s.message.clear();
                }
                win = Instant::now();
                (n_out, n_new, n_late, n_wait, n_restart, decoded_total) = (0, 0, 0, 0, 0, 0);
            }
        }
    }

    fn out(&self, sender: &Option<ndi::Sender>, frame: &Arc<Vec<u8>>, set: &PlaySettings, tick: u64, every: u64, ptx: &SyncSender<Arc<Vec<u8>>>) {
        if let Some(s) = sender {
            s.send_nv12(frame, set.width, set.height, set.fps as i32, 1);
        }
        {
            let mut taps = self.taps.lock();
            if !taps.is_empty() {
                taps.retain(|t| !matches!(t.try_send(frame.clone()), Err(std::sync::mpsc::TrySendError::Disconnected(_))));
            }
        }
        if tick % every == 0 {
            let _ = ptx.try_send(frame.clone()); // skipped if the previous one is still being encoded
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn frame_at(
        &self,
        rt: &Arc<CamRuntime>,
        cam: usize,
        pos: f64,
        speed: f64,
        cache: &mut VecDeque<Frame>,
        dec: &mut Option<Decoder>,
        set: &PlaySettings,
        restarts: &mut u64,
    ) -> Result<Option<Arc<Vec<u8>>>, String> {
        let dur = 1000.0 / set.fps as f64;
        if dec.as_ref().is_some_and(|d| d.cam != cam) {
            *dec = None;
            cache.clear();
        }
        let in_cache = match (cache.front(), cache.back()) {
            (Some(a), Some(b)) => pos >= a.t - dur / 2.0 && pos <= b.t + dur / 2.0,
            _ => false,
        };
        if in_cache {
            // Keep the decoder topped up a little ahead while playing forward.
            if speed > 0.0 {
                pull(cache, dec, pos + dur * 4.0, Duration::ZERO, set.cache_frames);
            }
            return Ok(nearest(cache, pos));
        }
        let ahead_ok = dec.is_some() && cache.back().map(|b| pos > b.t && pos - b.t < 3000.0).unwrap_or(true);
        if !ahead_ok || dec.is_none() {
            // Jumped, switched angle, or reversed out of the cache: restart decoding.
            *dec = None;
            cache.clear();
            let start = if speed < 0.0 { pos - 3000.0 } else { pos - dur };
            *dec = Some(spawn_decoder(rt, cam, start, set)?);
            *restarts += 1;
        }
        // Wait at most a little under one frame, so the output never stutters.
        pull(cache, dec, pos, Duration::from_secs_f64(dur * 0.7 / 1000.0), set.cache_frames);
        Ok(nearest_before(cache, pos, dur))
    }
}

/// Keeps reverse play smooth: when the play head gets within 1 s of the oldest cached frame,
/// decode the 2 s before it in the background and add them to the front of the cache.
#[allow(clippy::too_many_arguments)]
fn backfill(rt: &Arc<CamRuntime>, cam: usize, pos: f64, speed: f64, earliest: Option<f64>, cache: &mut VecDeque<Frame>, back: &mut Option<BackFill>, set: &PlaySettings) {
    let dur = 1000.0 / set.fps as f64;
    let Some(front) = cache.front().map(|f| f.t) else {
        *back = None;
        return;
    };
    if back.as_ref().is_some_and(|b| (b.until - front).abs() > dur / 2.0) {
        *back = None; // the cache moved on (jump / restart): that chunk is no longer next to it
    }
    if back.is_none() && speed < 0.0 && pos - front < 1000.0 && earliest.is_none_or(|e| front - dur > e) {
        if let Ok(d) = spawn_decoder(rt, cam, front - 2000.0, set) {
            *back = Some(BackFill { dec: d, frames: Vec::new(), until: front });
        }
    }
    let Some(b) = back.as_mut() else { return };
    let mut done = false;
    loop {
        match b.dec.rx.try_recv() {
            Ok(f) => {
                if f.t >= b.until - dur / 2.0 {
                    done = true;
                    break;
                }
                b.frames.push(f);
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => break,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                done = true;
                break;
            }
        }
    }
    if done {
        let b = back.take().unwrap();
        for f in b.frames.into_iter().rev() {
            cache.push_front(f);
        }
        while cache.len() > set.cache_frames.max(30) {
            cache.pop_back();
        }
    }
}

/// Take decoded frames until the cache reaches `until` or `budget` runs out.
fn pull(cache: &mut VecDeque<Frame>, dec: &mut Option<Decoder>, until: f64, budget: Duration, max: usize) {
    let t0 = Instant::now();
    while cache.back().map(|b| b.t < until).unwrap_or(true) {
        let Some(d) = dec.as_ref() else { break };
        let left = budget.saturating_sub(t0.elapsed());
        let r = if left.is_zero() { d.rx.try_recv().map_err(|e| matches!(e, std::sync::mpsc::TryRecvError::Disconnected)) } else { d.rx.recv_timeout(left).map_err(|e| matches!(e, RecvTimeoutError::Disconnected)) };
        match r {
            Ok(f) => {
                cache.push_back(f);
                while cache.len() > max.max(30) {
                    cache.pop_front();
                }
            }
            Err(true) => {
                *dec = None;
                break;
            }
            Err(false) => break,
        }
    }
}

/// Nearest cached frame, but only if the cache actually reaches `pos` (otherwise keep showing the
/// current picture rather than jumping back to an old frame).
fn nearest_before(cache: &VecDeque<Frame>, pos: f64, dur: f64) -> Option<Arc<Vec<u8>>> {
    match cache.back() {
        Some(b) if b.t >= pos - dur * 1.5 => nearest(cache, pos),
        Some(_) if cache.front().is_some_and(|f| pos < f.t) => None,
        _ => None,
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

fn spawn_decoder(rt: &Arc<CamRuntime>, cam: usize, t: f64, set: &PlaySettings) -> Result<Decoder, String> {
    let seg_start = {
        let idx = rt.index.lock();
        let i = idx.find(t).ok_or("Nothing recorded at that moment yet")?;
        idx.segs[i].start_ms
    };
    let skip_before = t.max(seg_start);
    let mut c = Command::new(&set.ffmpeg);
    c.args(["-hide_banner", "-loglevel", "error", "-nostdin"]);
    if !set.hwaccel.is_empty() {
        c.args(["-hwaccel", &set.hwaccel]);
    }
    c.args(["-probesize", "1000000", "-analyzeduration", "300000", "-f", "mpegts", "-i", "pipe:0"])
        .args(["-vf", &format!("scale={}:{}", set.width, set.height), "-pix_fmt", "nv12", "-fps_mode", "passthrough", "-an", "-f", "rawvideo", "pipe:1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000);
    }
    // -nostdin only stops ffmpeg reading keys; pipe:0 is still the input.
    let mut child = c.spawn().map_err(|e| format!("ffmpeg could not start: {e}"))?;
    let mut stdin = child.stdin.take().unwrap();
    let mut out = child.stdout.take().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let decoded = Arc::new(AtomicU64::new(0));

    // Feeder: segment files in order, waiting for new ones near live; stops at a gap.
    {
        let (rt, stop) = (rt.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut next = seg_start;
            let mut prev_end: Option<f64> = None;
            while !stop.load(Ordering::SeqCst) {
                let seg = {
                    let idx = rt.index.lock();
                    idx.find(next).map(|i| idx.segs[i].clone())
                };
                match seg {
                    Some(s) => {
                        if prev_end.is_some_and(|e| s.start_ms - e > 500.0) {
                            break;
                        }
                        let Ok(bytes) = std::fs::read(&s.file) else { break };
                        if stdin.write_all(&bytes).is_err() {
                            break;
                        }
                        prev_end = Some(s.end_ms);
                        next = s.end_ms;
                    }
                    None => std::thread::sleep(Duration::from_millis(30)),
                }
            }
        });
    }
    let (tx, rx) = sync_channel::<Frame>(16);
    let size = set.width * set.height * 3 / 2;
    let dur = 1000.0 / set.fps as f64;
    {
        let decoded = decoded.clone();
        std::thread::spawn(move || {
            let mut n = 0f64;
            loop {
                let mut buf = vec![0u8; size];
                if out.read_exact(&mut buf).is_err() {
                    break;
                }
                let t = seg_start + n * dur;
                n += 1.0;
                decoded.fetch_add(1, Ordering::Relaxed);
                if t < skip_before - dur / 2.0 {
                    continue;
                }
                if tx.send(Frame { t, data: Arc::new(buf) }).is_err() {
                    break;
                }
            }
        });
    }
    Ok(Decoder { cam, rx, child, stop, decoded })
}

/// RGB JPEG from an NV12 frame (BT.709 limited range), `out_w` pixels wide (whole-number steps).
pub fn nv12_to_jpeg(data: &[u8], w: usize, h: usize, out_w: usize) -> Option<Vec<u8>> {
    if data.len() < w * h * 3 / 2 || w == 0 || h == 0 {
        return None;
    }
    let step = (w / out_w.max(1)).max(1);
    let (ow, oh) = (w / step, h / step);
    let uv = &data[w * h..];
    let mut rgb = vec![0u8; ow * oh * 3];
    for oy in 0..oh {
        let y0 = oy * step;
        let yrow = &data[y0 * w..y0 * w + w];
        let uvrow = &uv[(y0 / 2) * w..(y0 / 2) * w + w];
        let o = &mut rgb[oy * ow * 3..(oy + 1) * ow * 3];
        for ox in 0..ow {
            let x = ox * step;
            let yy = (yrow[x] as i32 - 16) * 298;
            let u = uvrow[x & !1] as i32 - 128;
            let v = uvrow[(x & !1) + 1] as i32 - 128;
            // BT.709, fixed point (x256)
            let r = (yy + 459 * v + 128) >> 8;
            let g = (yy - 55 * u - 136 * v + 128) >> 8;
            let b = (yy + 541 * u + 128) >> 8;
            o[ox * 3] = r.clamp(0, 255) as u8;
            o[ox * 3 + 1] = g.clamp(0, 255) as u8;
            o[ox * 3 + 2] = b.clamp(0, 255) as u8;
        }
    }
    let mut buf = Vec::with_capacity(ow * oh / 4);
    jpeg_encoder::Encoder::new(&mut buf, 78).encode(&rgb, ow as u16, oh as u16, jpeg_encoder::ColorType::Rgb).ok()?;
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
        let f = nv12_black(64, 36);
        let j = nv12_to_jpeg(&f, 64, 36, 32).unwrap();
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
        assert!(nearest_before(&c, 99.0, 10.0).is_none(), "cache doesn't reach 99 yet");
    }
}
