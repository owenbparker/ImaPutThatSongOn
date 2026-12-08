//! Per-camera index of recorded 1-second segments, in wall-clock milliseconds.

use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct Segment {
    pub file: PathBuf,
    pub start_ms: f64,
    pub end_ms: f64,
}

#[derive(Default, Clone, Debug)]
pub struct CamIndex {
    pub segs: Vec<Segment>,
}

impl CamIndex {
    pub fn push(&mut self, s: Segment) {
        // Segments arrive in order per recorder run; a new run may start later (gap) but never earlier.
        if let Some(last) = self.segs.last() {
            if s.start_ms < last.start_ms {
                return;
            }
        }
        self.segs.push(s);
    }

    pub fn earliest(&self) -> Option<f64> {
        self.segs.first().map(|s| s.start_ms)
    }
    pub fn latest(&self) -> Option<f64> {
        self.segs.last().map(|s| s.end_ms)
    }

    /// Index of the segment holding time `t`, or the first segment after `t` when `t` falls in a gap.
    pub fn find(&self, t: f64) -> Option<usize> {
        if self.segs.is_empty() {
            return None;
        }
        let i = self.segs.partition_point(|s| s.end_ms <= t);
        if i >= self.segs.len() {
            None
        } else {
            Some(i)
        }
    }

    /// Clamp a time into what is on disk.
    pub fn clamp(&self, t: f64) -> Option<f64> {
        let (a, b) = (self.earliest()?, self.latest()?);
        Some(t.max(a).min(b - 1.0))
    }

    /// Drop segments that end before `keep_from`; returns their files for deletion.
    pub fn prune_before(&mut self, keep_from: f64) -> Vec<PathBuf> {
        let n = self.segs.partition_point(|s| s.end_ms <= keep_from);
        self.segs.drain(..n).map(|s| s.file).collect()
    }

    /// Lines for ffmpeg's concat demuxer starting at segment `i`, at most `max` segments.
    /// Durations are written out so ffmpeg's timeline matches the index exactly. The list stops
    /// at a gap (recorder restart) so frame times stay right; playback restarts after the gap.
    pub fn concat_list(&self, i: usize, max: usize) -> String {
        let mut out = String::from("ffconcat version 1.0\n");
        let mut prev_end: Option<f64> = None;
        for s in self.segs.iter().skip(i).take(max) {
            if prev_end.is_some_and(|e| s.start_ms - e > 500.0) {
                break;
            }
            prev_end = Some(s.end_ms);
            let p = s.file.to_string_lossy().replace('\\', "/").replace('\'', "'\\''");
            out.push_str(&format!("file '{}'\nduration {:.6}\n", p, (s.end_ms - s.start_ms) / 1000.0));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn idx() -> CamIndex {
        let mut c = CamIndex::default();
        for i in 0..5 {
            c.push(Segment { file: format!("s{i}.ts").into(), start_ms: 1000.0 * i as f64, end_ms: 1000.0 * (i + 1) as f64 });
        }
        // gap from 5000 to 8000 (recorder restarted)
        c.push(Segment { file: "s5.ts".into(), start_ms: 8000.0, end_ms: 9000.0 });
        c
    }
    #[test]
    fn find_and_gap() {
        let c = idx();
        assert_eq!(c.find(0.0), Some(0));
        assert_eq!(c.find(2500.0), Some(2));
        assert_eq!(c.find(6000.0), Some(5), "gap -> next segment");
        assert_eq!(c.find(9500.0), None);
        assert_eq!(c.clamp(99999.0), Some(8999.0));
    }
    #[test]
    fn prune() {
        let mut c = idx();
        let gone = c.prune_before(2000.0);
        assert_eq!(gone.len(), 2);
        assert_eq!(c.earliest(), Some(2000.0));
    }
    #[test]
    fn concat() {
        let c = idx();
        let l = c.concat_list(3, 2);
        assert!(l.contains("file 's3.ts'\nduration 1.000000\nfile 's4.ts'"));
        assert!(!c.concat_list(4, 5).contains("s5.ts"), "stops at the gap");
    }
}
