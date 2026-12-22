use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub const DEFAULT_RING_CAPACITY: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TraceKind {
    HidTx,
    HidRx,
    StateTransition,
    Lock,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceEvent {
    pub seq: u64,
    pub ts_ms: u64,
    pub kind: TraceKind,
    pub cmd: Option<u8>,
    pub hex: String,
    pub note: String,
}

/// Bounded in-memory ring buffer (`~256` events, zero steady-state allocations after warmup).
pub struct FlightRecorder {
    cap: usize,
    next_seq: u64,
    events: VecDeque<TraceEvent>,
}

impl FlightRecorder {
    pub fn new(cap: usize) -> Self {
        let cap = cap.max(1);
        Self {
            cap,
            next_seq: 1,
            events: VecDeque::with_capacity(cap),
        }
    }

    pub fn record(
        &mut self,
        kind: TraceKind,
        cmd: Option<u8>,
        bytes: &[u8],
        note: impl Into<String>,
    ) {
        if self.events.len() == self.cap {
            self.events.pop_front();
        }
        let ts_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let hex = encode_trimmed_hex(bytes);
        let ev = TraceEvent {
            seq: self.next_seq,
            ts_ms,
            kind,
            cmd,
            hex,
            note: note.into(),
        };
        self.next_seq += 1;
        self.events.push_back(ev);
    }

    pub fn events(&self) -> &VecDeque<TraceEvent> {
        &self.events
    }

    pub fn dump_jsonl(&self, path: &Path) -> io::Result<()> {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)?;
        for ev in &self.events {
            let line = serde_json::to_string(ev)?;
            writeln!(f, "{line}")?;
        }
        Ok(())
    }
}

impl Default for FlightRecorder {
    fn default() -> Self {
        Self::new(DEFAULT_RING_CAPACITY)
    }
}

pub fn load_trace_jsonl(path: &Path) -> io::Result<Vec<TraceEvent>> {
    let f = fs::File::open(path)?;
    let reader = BufReader::new(f);
    let mut out = Vec::new();
    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let ev: TraceEvent = serde_json::from_str(&line)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        out.push(ev);
    }
    Ok(out)
}

fn encode_trimmed_hex(bytes: &[u8]) -> String {
    let end = bytes.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    let slice = &bytes[..end];
    if slice.is_empty() {
        return "00".to_string();
    }
    let mut out = String::with_capacity(slice.len() * 3);
    for (i, b) in slice.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(&format!("{b:02x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_buffer_bounds_capacity_and_roundtrips_jsonl() {
        let mut rec = FlightRecorder::new(3);
        for i in 0u8..5 {
            rec.record(
                TraceKind::HidTx,
                Some(148),
                &[0x01, 0x77, 148, i, 0, 0],
                format!("ev-{i}"),
            );
        }
        assert_eq!(rec.events().len(), 3);
        assert_eq!(rec.events()[0].seq, 3);
        assert_eq!(rec.events()[0].hex, "01 77 94 02");

        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("trace.jsonl");
        rec.dump_jsonl(&p).unwrap();
        let loaded = load_trace_jsonl(&p).unwrap();
        assert_eq!(loaded.len(), 3);
        assert_eq!(loaded[2].note, "ev-4");
    }
}
