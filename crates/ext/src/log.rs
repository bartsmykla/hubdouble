use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use hubdouble_model::Timestamp;
use parking_lot::Mutex;
use serde::Serialize;
use tokio::sync::Notify;

pub const LOG_CAPACITY: usize = 50_000;

/// Summary record forwarded from an extension to the unified server request log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtLogRecord<'a> {
    pub service: &'static str,
    pub method: &'a str,
    pub path: &'a str,
    pub operation_id: &'a str,
    pub actor: Option<&'a str>,
    pub status: u16,
}

/// Callback that forwards extension requests into the unified `/_hubdouble/log` stream.
pub type ExtLogSink = Arc<dyn Fn(&ExtLogRecord<'_>) + Send + Sync>;

/// One request recorded in an extension's ring buffer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExtLogged {
    pub cursor: u64,
    pub timestamp: Timestamp,
    pub method: String,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    pub operation_id: &'static str,
    pub actor: Option<String>,
    pub status: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fault_id: Option<u64>,
}

impl ExtLogged {
    fn line(&self) -> String {
        format!(
            "{} {} {} {} {} {}",
            self.method,
            self.path,
            self.query.as_deref().unwrap_or(""),
            self.operation_id,
            self.status,
            self.actor.as_deref().unwrap_or("")
        )
    }

    fn matches(&self, patterns: &[String]) -> bool {
        if patterns.is_empty() {
            return true;
        }
        let line = self.line();
        patterns.iter().all(|p| line.contains(p.as_str()))
    }
}

/// Cursor older than the ring buffer window or invalidated by a reset (`410`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogGone;

struct Ring {
    entries: VecDeque<ExtLogged>,
    last: u64,
    floor: u64,
}

/// Bounded ring buffer of requests served by one extension, with `Notify`-backed long polling.
pub struct ExtLog {
    ring: Mutex<Ring>,
    added: Notify,
    capacity: usize,
}

impl Default for ExtLog {
    fn default() -> ExtLog {
        ExtLog::with_capacity(LOG_CAPACITY)
    }
}

impl ExtLog {
    #[must_use]
    pub fn with_capacity(capacity: usize) -> ExtLog {
        ExtLog {
            ring: Mutex::new(Ring {
                entries: VecDeque::new(),
                last: 0,
                floor: 0,
            }),
            added: Notify::new(),
            capacity,
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "records each request field directly without an extra allocation wrapper"
    )]
    pub fn record(
        &self,
        timestamp: Timestamp,
        method: &str,
        path: &str,
        query: Option<&str>,
        operation_id: &'static str,
        actor: Option<&str>,
        status: u16,
        fault_id: Option<u64>,
    ) {
        self.record_owned(
            timestamp,
            method.to_owned(),
            path.to_owned(),
            query.map(str::to_owned),
            operation_id,
            actor.map(str::to_owned),
            status,
            fault_id,
        );
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "moves already-owned request fields into the log outside the ring mutex"
    )]
    pub fn record_owned(
        &self,
        timestamp: Timestamp,
        method: String,
        path: String,
        query: Option<String>,
        operation_id: &'static str,
        actor: Option<String>,
        status: u16,
        fault_id: Option<u64>,
    ) {
        let mut entry = ExtLogged {
            cursor: 0,
            timestamp,
            method,
            path,
            query,
            operation_id,
            actor,
            status,
            fault_id,
        };
        let mut ring = self.ring.lock();
        ring.last += 1;
        entry.cursor = ring.last;
        ring.entries.push_back(entry);
        if ring.entries.len() > self.capacity
            && let Some(dropped) = ring.entries.pop_front()
        {
            ring.floor = dropped.cursor;
        }
        drop(ring);
        self.added.notify_waiters();
    }

    pub fn reset(&self) {
        let mut ring = self.ring.lock();
        ring.entries.clear();
        ring.last += 1;
        ring.floor = ring.last;
        drop(ring);
        self.added.notify_waiters();
    }

    /// Returns all entries with `cursor > after` along with the latest cursor.
    ///
    /// # Errors
    ///
    /// [`LogGone`] if `after` falls before the current ring floor.
    pub fn since(&self, after: Option<u64>) -> Result<(Vec<ExtLogged>, u64), LogGone> {
        let ring = self.ring.lock();
        let after = check_floor(&ring, after)?;
        let entries = ring
            .entries
            .iter()
            .filter(|e| e.cursor > after)
            .cloned()
            .collect();
        Ok((entries, ring.last))
    }

    /// Waits for the first entry with `cursor > after` matching every substring in `patterns`.
    ///
    /// # Errors
    ///
    /// [`LogGone`] if `after` is behind the ring floor or a reset invalidates the cursor.
    pub async fn wait(
        &self,
        after: Option<u64>,
        patterns: &[String],
    ) -> Result<ExtLogged, LogGone> {
        let after = check_floor(&self.ring.lock(), after)?;
        let mut scanned = after;
        loop {
            let added = self.added.notified();
            tokio::pin!(added);
            added.as_mut().enable();
            {
                let ring = self.ring.lock();
                if after < ring.floor || scanned < ring.floor {
                    return Err(LogGone);
                }
                if let Some(entry) = ring
                    .entries
                    .iter()
                    .find(|e| e.cursor > scanned && e.matches(patterns))
                {
                    return Ok(entry.clone());
                }
                scanned = scanned.max(ring.last);
            }
            added.await;
        }
    }
}

fn check_floor(ring: &Ring, after: Option<u64>) -> Result<u64, LogGone> {
    match after {
        None => Ok(ring.floor),
        Some(a) if a < ring.floor => Err(LogGone),
        Some(a) => Ok(a),
    }
}

/// Lightweight atomic request counters for an extension's admin status view.
#[derive(Default)]
pub struct ExtMetrics {
    requests: AtomicU64,
    faults_injected: AtomicU64,
    status_4xx: AtomicU64,
    status_5xx: AtomicU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct MetricsSnapshot {
    pub requests_total: u64,
    pub faults_injected_total: u64,
    pub status_4xx_total: u64,
    pub status_5xx_total: u64,
}

impl ExtMetrics {
    pub fn record(&self, status: u16, faulted: bool) {
        self.requests.fetch_add(1, Ordering::Relaxed);
        if faulted {
            self.faults_injected.fetch_add(1, Ordering::Relaxed);
        }
        if (400..500).contains(&status) {
            self.status_4xx.fetch_add(1, Ordering::Relaxed);
        } else if status >= 500 {
            self.status_5xx.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[must_use]
    pub fn snapshot(&self) -> MetricsSnapshot {
        MetricsSnapshot {
            requests_total: self.requests.load(Ordering::Relaxed),
            faults_injected_total: self.faults_injected.load(Ordering::Relaxed),
            status_4xx_total: self.status_4xx.load(Ordering::Relaxed),
            status_5xx_total: self.status_5xx.load(Ordering::Relaxed),
        }
    }
}
