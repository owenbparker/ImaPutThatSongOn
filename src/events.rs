//! Events (marked In/Out moments with their camera angles), clip pages and playlists.
//! Saved to <session>/events.json after every change (atomic write + .bak).

use crate::config::{bak, write_atomic};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Event {
    pub id: u32,
    pub name: String,
    pub in_ms: f64,
    pub out_ms: f64,
    /// Playback speed in percent (100 = real time).
    pub speed: f64,
    /// Camera indexes ticked for this event; the first one plays on A, the second on B.
    pub angles: Vec<usize>,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Clip page number (like 3Play's clip pages).
    #[serde(default)]
    pub page: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct PlaylistItem {
    pub event_id: u32,
    /// Camera index to play; None = the event's first angle.
    #[serde(default)]
    pub cam: Option<usize>,
    #[serde(default = "hundred")]
    pub speed: f64,
    /// "cut", "mix" or "stinger".
    #[serde(default = "cut")]
    pub transition: String,
}
fn hundred() -> f64 {
    100.0
}
fn cut() -> String {
    "cut".into()
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Playlist {
    pub id: u32,
    pub name: String,
    pub items: Vec<PlaylistItem>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct Store {
    pub next_id: u32,
    pub events: Vec<Event>,
    pub playlists: Vec<Playlist>,
    #[serde(default)]
    pub pages: Vec<String>,
    #[serde(skip)]
    path: PathBuf,
}

impl Store {
    pub fn open(path: &Path) -> Store {
        let mut s = [path.to_path_buf(), bak(path)]
            .iter()
            .find_map(|p| std::fs::read_to_string(p).ok().and_then(|t| serde_json::from_str::<Store>(&t).ok()))
            .unwrap_or_default();
        s.path = path.to_path_buf();
        if s.pages.is_empty() {
            s.pages = (0..10).map(|i| if i == 0 { "Map 1".to_string() } else { String::new() }).collect();
        }
        if s.playlists.is_empty() {
            s.playlists.push(Playlist { id: 0, name: "Highlights".into(), items: vec![] });
        }
        s
    }

    pub fn save(&self) {
        if let Err(e) = write_atomic(&self.path, serde_json::to_string_pretty(self).unwrap().as_bytes()) {
            eprintln!("events: save failed: {e}");
        }
    }

    pub fn add(&mut self, name: String, in_ms: f64, out_ms: f64, angles: Vec<usize>, page: u32, tags: Vec<String>) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        let (a, b) = if out_ms >= in_ms { (in_ms, out_ms) } else { (out_ms, in_ms) };
        self.events.push(Event { id, name, in_ms: a, out_ms: b, speed: 100.0, angles, tags, page });
        self.save();
        id
    }

    pub fn get(&self, id: u32) -> Option<&Event> {
        self.events.iter().find(|e| e.id == id)
    }
    pub fn get_mut(&mut self, id: u32) -> Option<&mut Event> {
        self.events.iter_mut().find(|e| e.id == id)
    }

    pub fn delete(&mut self, id: u32) {
        self.events.retain(|e| e.id != id);
        for p in &mut self.playlists {
            p.items.retain(|i| i.event_id != id);
        }
        self.save();
    }

    pub fn playlist_mut(&mut self, id: u32) -> Option<&mut Playlist> {
        self.playlists.iter_mut().find(|p| p.id == id)
    }

    pub fn new_playlist(&mut self, name: String) -> u32 {
        let id = self.playlists.iter().map(|p| p.id + 1).max().unwrap_or(0);
        self.playlists.push(Playlist { id, name, items: vec![] });
        self.save();
        id
    }
}

/// Event ids show as four digits, like vMix.
#[allow(dead_code)]
pub fn id_label(id: u32) -> String {
    format!("{id:04}")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn add_delete_persist() {
        let dir = std::env::temp_dir().join(format!("sccr-ev-{}", crate::config::now_ms()));
        let p = dir.join("events.json");
        let mut s = Store::open(&p);
        let a = s.add("Goal".into(), 5000.0, 1000.0, vec![0, 1], 0, vec![]);
        let b = s.add("Save".into(), 6000.0, 9000.0, vec![2], 0, vec![]);
        s.playlist_mut(0).unwrap().items.push(PlaylistItem { event_id: a, cam: None, speed: 50.0, transition: "cut".into() });
        s.save();
        let s2 = Store::open(&p);
        assert_eq!(s2.get(a).unwrap().in_ms, 1000.0, "in/out are put in order");
        assert_eq!(s2.playlists[0].items.len(), 1);
        let mut s3 = s2;
        s3.delete(a);
        assert!(s3.playlists[0].items.is_empty(), "deleting an event removes it from playlists");
        assert!(s3.get(b).is_some());
        assert_eq!(id_label(7), "0007");
        let _ = std::fs::remove_dir_all(dir);
    }
}
