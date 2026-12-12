//! Dot stores: in-memory and append-only JSONL with a SHA-256 hash chain
//! (blueprint B3/B9). `verify()` makes tampering evident — it does not make
//! it impossible for a writer with store access; see blueprint §9.

use std::{
    fs::OpenOptions,
    io::Write as _,
    path::{Path, PathBuf},
};

use crate::dot::{Dot, hash_dot};

pub trait Store: Send {
    fn append(&mut self, dot: &Dot) -> Result<(), String>;
    fn append_tap(&mut self, dot: &Dot) -> Result<(), String> {
        let _ = dot;
        Ok(())
    }
    fn recent(&self, n: usize) -> Vec<Dot>;
    fn all(&self) -> Vec<Dot>;
    fn chain_head(&self) -> String;
    fn len(&self) -> usize;
    fn tap_len(&self) -> usize {
        0
    }
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn verify(&self) -> Result<usize, String>;
}

pub const GENESIS: &str = "dotdna-genesis-v1";

pub fn verify_slice(dots: &[Dot]) -> Result<usize, String> {
    let mut prev = GENESIS.to_owned();
    for (i, dot) in dots.iter().enumerate() {
        if dot.seq != i as u64 + 1 {
            return Err(format!(
                "seq gap at index {i}: expected {}, got {}",
                i + 1,
                dot.seq
            ));
        }
        if dot.prev_hash != prev {
            return Err(format!(
                "chain break at seq {}: prev_hash mismatch",
                dot.seq
            ));
        }
        if hash_dot(dot) != dot.hash {
            return Err(format!("hash mismatch at seq {}: log was altered", dot.seq));
        }
        prev = dot.hash.clone();
    }
    Ok(dots.len())
}

#[derive(Default)]
pub struct MemStore {
    dots: Vec<Dot>,
    tap: Vec<Dot>,
}

impl MemStore {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn tap(&self) -> &[Dot] {
        &self.tap
    }
}

impl Store for MemStore {
    fn append(&mut self, dot: &Dot) -> Result<(), String> {
        self.dots.push(dot.clone());
        Ok(())
    }
    fn append_tap(&mut self, dot: &Dot) -> Result<(), String> {
        self.tap.push(dot.clone());
        Ok(())
    }
    fn recent(&self, n: usize) -> Vec<Dot> {
        let skip = self.dots.len().saturating_sub(n);
        self.dots[skip..].to_vec()
    }
    fn all(&self) -> Vec<Dot> {
        self.dots.clone()
    }
    fn chain_head(&self) -> String {
        self.dots
            .last()
            .map(|d| d.hash.clone())
            .unwrap_or_else(|| GENESIS.into())
    }
    fn len(&self) -> usize {
        self.dots.len()
    }
    fn tap_len(&self) -> usize {
        self.tap.len()
    }
    fn verify(&self) -> Result<usize, String> {
        verify_slice(&self.dots)
    }
}

/// Append-only JSONL file. On open, existing dots are loaded and the chain
/// verified — a tampered file fails loudly instead of being silently reset.
pub struct JsonlStore {
    path: PathBuf,
    tap_path: PathBuf,
    dots: Vec<Dot>,
}

impl JsonlStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref().to_path_buf();
        let tap_path = path.with_extension("tap.jsonl");
        let mut dots = Vec::new();
        if path.exists() {
            let text = std::fs::read_to_string(&path)
                .map_err(|e| format!("cannot read dot store {}: {e}", path.display()))?;
            for (line_no, line) in text.lines().enumerate() {
                if line.trim().is_empty() {
                    continue;
                }
                let dot: Dot = serde_json::from_str(line)
                    .map_err(|e| format!("dot store line {} is corrupt: {e}", line_no + 1))?;
                dots.push(dot);
            }
            verify_slice(&dots)?;
        }
        Ok(Self {
            path,
            tap_path,
            dots,
        })
    }

    fn append_line(path: &Path, dot: &Dot) -> Result<(), String> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            let mut f = OpenOptions::new()
                .append(true)
                .create(true)
                .mode(0o600)
                .open(path)
                .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
            writeln!(f, "{}", serde_json::to_string(dot).expect("dot serializes"))
                .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
            f.sync_all()
                .map_err(|e| format!("cannot sync {}: {e}", path.display()))
        }
        #[cfg(not(unix))]
        {
            let mut f = OpenOptions::new()
                .append(true)
                .create(true)
                .open(path)
                .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
            writeln!(f, "{}", serde_json::to_string(dot).expect("dot serializes"))
                .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
            f.sync_all()
                .map_err(|e| format!("cannot sync {}: {e}", path.display()))
        }
    }
}

impl Store for JsonlStore {
    fn append(&mut self, dot: &Dot) -> Result<(), String> {
        Self::append_line(&self.path, dot)?;
        self.dots.push(dot.clone());
        Ok(())
    }
    fn append_tap(&mut self, dot: &Dot) -> Result<(), String> {
        Self::append_line(&self.tap_path, dot)
    }
    fn recent(&self, n: usize) -> Vec<Dot> {
        let skip = self.dots.len().saturating_sub(n);
        self.dots[skip..].to_vec()
    }
    fn all(&self) -> Vec<Dot> {
        self.dots.clone()
    }
    fn chain_head(&self) -> String {
        self.dots
            .last()
            .map(|d| d.hash.clone())
            .unwrap_or_else(|| GENESIS.into())
    }
    fn len(&self) -> usize {
        self.dots.len()
    }
    fn verify(&self) -> Result<usize, String> {
        verify_slice(&self.dots)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dot::{hash_dot, now_ms};
    use serde_json::json;

    fn sealed(seq: u64, prev: &str, event: &str) -> Dot {
        let mut d = Dot {
            seq,
            trace_id: "t".into(),
            span_id: format!("s{seq}"),
            parent_span: None,
            ts_ms: now_ms(),
            event: event.into(),
            actor: "a".into(),
            cap: None,
            cpu: None,
            fields: serde_json::Map::new(),
            prev_hash: prev.into(),
            hash: String::new(),
        };
        d.hash = hash_dot(&d);
        d
    }

    #[test]
    fn tamper_is_detected() {
        let d1 = sealed(1, GENESIS, "e1");
        let d2 = sealed(2, &d1.hash, "e2");
        assert_eq!(verify_slice(&[d1.clone(), d2.clone()]).unwrap(), 2);
        let mut evil = d2;
        evil.fields.insert("injected".into(), json!(true));
        assert!(verify_slice(&[d1, evil]).is_err());
    }

    #[test]
    fn jsonl_round_trip_and_reopen() {
        let dir = tempfile_dir();
        let path = dir.join("dots.jsonl");
        let d1 = sealed(1, GENESIS, "e1");
        let mut s = JsonlStore::open(&path).unwrap();
        s.append(&d1).unwrap();
        drop(s);
        let s2 = JsonlStore::open(&path).unwrap();
        assert_eq!(s2.len(), 1);
        assert_eq!(s2.verify().unwrap(), 1);
        assert_eq!(s2.chain_head(), d1.hash);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn tempfile_dir() -> PathBuf {
        let p = std::env::temp_dir().join(format!("dotdna-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }
}
