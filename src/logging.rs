//! tracing setup + in-memory ring buffer exposed in the admin panel.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer};

#[derive(Debug, Clone, Serialize)]
pub struct LogLine {
    pub ts: i64,
    pub level: String,
    pub target: String,
    pub message: String,
}

pub struct LogRing {
    lines: Mutex<VecDeque<LogLine>>,
    cap: AtomicUsize,
}

impl LogRing {
    pub fn new(cap: usize) -> Arc<Self> {
        Arc::new(LogRing {
            lines: Mutex::new(VecDeque::with_capacity(cap)),
            cap: AtomicUsize::new(cap.max(100)),
        })
    }
    pub fn set_cap(&self, cap: usize) {
        self.cap.store(cap.clamp(100, 100_000), Ordering::Relaxed);
    }
    pub fn push(&self, l: LogLine) {
        let cap = self.cap.load(Ordering::Relaxed);
        let mut g = self.lines.lock().unwrap();
        g.push_back(l);
        while g.len() > cap {
            g.pop_front();
        }
    }
    pub fn tail(&self, n: usize, min_level: Option<&str>, q: Option<&str>) -> Vec<LogLine> {
        let rank = |l: &str| match l {
            "ERROR" => 5,
            "WARN" => 4,
            "INFO" => 3,
            "DEBUG" => 2,
            _ => 1,
        };
        let min = min_level.map(rank).unwrap_or(0);
        let q = q.map(|s| s.to_lowercase());
        let g = self.lines.lock().unwrap();
        let mut out: Vec<LogLine> = g
            .iter()
            .rev()
            .filter(|l| rank(&l.level) >= min)
            .filter(|l| {
                q.as_ref()
                    .map(|q| l.message.to_lowercase().contains(q) || l.target.contains(q))
                    .unwrap_or(true)
            })
            .take(n)
            .cloned()
            .collect();
        out.reverse();
        out
    }
}

struct RingLayer {
    ring: Arc<LogRing>,
}

struct MsgVisitor(String);

impl Visit for MsgVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.0, "{value:?}");
        } else {
            let _ = write!(self.0, " {}={:?}", field.name(), value);
        }
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.0.push_str(value);
        } else {
            let _ = write!(self.0, " {}={}", field.name(), value);
        }
    }
}

impl<S: Subscriber> Layer<S> for RingLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let meta = event.metadata();
        if *meta.level() > Level::INFO && !meta.target().starts_with("active_push") {
            return;
        }
        let mut v = MsgVisitor(String::new());
        event.record(&mut v);
        self.ring.push(LogLine {
            ts: chrono::Utc::now().timestamp(),
            level: meta.level().to_string(),
            target: meta.target().to_string(),
            message: v.0,
        });
    }
}

pub fn init(ring: Arc<LogRing>, json: bool) {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("active_push=info,warn"));
    let ring_layer = RingLayer { ring }.with_filter(EnvFilter::new(
        std::env::var("ACTIVE_PUSH_PANEL_LOG").unwrap_or_else(|_| "active_push=info,warn".into()),
    ));
    let registry = tracing_subscriber::registry().with(ring_layer);
    if json {
        registry
            .with(tracing_subscriber::fmt::layer().json().with_filter(filter))
            .init();
    } else {
        registry
            .with(
                tracing_subscriber::fmt::layer()
                    .with_target(false)
                    // colour codes only for people: journald and fail2ban want plain text
                    .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()))
                    .with_filter(filter),
            )
            .init();
    }
}
