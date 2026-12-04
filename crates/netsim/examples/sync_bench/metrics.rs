use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;
use tokio::time::Instant;

#[derive(Clone, Copy, Default)]
pub struct KeyRec {
    pub sent: Option<Instant>,
    pub arrived: Option<Instant>,
    pub shown: Option<Instant>,
}

/// Everything runs in one process, so one clock times both ends.
#[derive(Default)]
pub struct Metrics {
    pub keys: Mutex<HashMap<u64, KeyRec>>,
}

impl Metrics {
    pub fn sent(&self, id: u64) {
        self.keys.lock().unwrap().entry(id).or_default().sent = Some(Instant::now());
    }
    pub fn arrived(&self, id: u64) {
        let mut k = self.keys.lock().unwrap();
        let r = k.entry(id).or_default();
        r.arrived.get_or_insert(Instant::now());
    }
    pub fn shown(&self, id: u64) {
        let mut k = self.keys.lock().unwrap();
        let r = k.entry(id).or_default();
        r.shown.get_or_insert(Instant::now());
    }
    pub fn get(&self, id: u64) -> KeyRec {
        self.keys
            .lock()
            .unwrap()
            .get(&id)
            .copied()
            .unwrap_or_default()
    }
}

/// Percentile over samples where None = never happened within the run
/// (treated as +infinity).
pub fn pct(xs: &[Option<Duration>], p: f64) -> Option<Duration> {
    if xs.is_empty() {
        return None;
    }
    let mut v: Vec<Duration> = xs.iter().map(|x| x.unwrap_or(Duration::MAX)).collect();
    v.sort();
    let i = (((v.len() as f64) * p).ceil() as usize).clamp(1, v.len()) - 1;
    if v[i] == Duration::MAX {
        None
    } else {
        Some(v[i])
    }
}

pub fn fmt(d: Option<Duration>, cap: Duration) -> String {
    match d {
        None => format!(">{:.0}s", cap.as_secs_f64()),
        Some(d) if d.as_secs_f64() >= 10.0 => format!("{:.1}s", d.as_secs_f64()),
        Some(d) => format!("{:.0}ms", d.as_secs_f64() * 1000.0),
    }
}
