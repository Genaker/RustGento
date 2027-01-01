//! Where the time of one request goes: every query to the database, and what
//! other crates add (the search engine, Magento), with its time.

use std::future::Future;
use std::sync::Mutex;
use std::time::{Duration, Instant};

tokio::task_local! {
    static METER: Mutex<Vec<Part>>;
}

/// One thing that the request waited for.
#[derive(Debug, Clone)]
pub struct Part {
    /// `sql`, `search`, `magento`
    pub kind: &'static str,
    /// The beginning of the query, on one line.
    pub what: String,
    pub time: Duration,
}

pub struct Meter;

impl Meter {
    /// Runs the work of a request and gives what it waited for, in order.
    pub async fn of<F: Future>(work: F) -> (F::Output, Vec<Part>) {
        METER
            .scope(Mutex::new(Vec::new()), async {
                let done = work.await;
                let parts = METER.with(|parts| std::mem::take(&mut *parts.lock().unwrap()));
                (done, parts)
            })
            .await
    }

    /// Notes what began at `started` and has just ended. Outside [`Meter::of`] nothing is noted.
    pub fn add(kind: &'static str, what: &str, started: Instant) {
        let time = started.elapsed();
        let _ = METER.try_with(|parts| {
            let what: String = what.split_whitespace().collect::<Vec<_>>().join(" ");
            let what = what.chars().take(160).collect();
            parts.lock().unwrap().push(Part { kind, what, time });
        });
    }
}

/// The `Server-Timing` header of a request that took `total`: the database, the
/// search engine, Magento, and `rust` for the rest, each in milliseconds.
pub fn server_timing(parts: &[Part], total: Duration) -> String {
    let ms = |time: Duration| time.as_secs_f64() * 1000.0;
    let mut waited = Duration::ZERO;
    let mut header = Vec::new();
    for kind in ["sql", "search", "cache", "magento"] {
        let own: Vec<&Part> = parts.iter().filter(|part| part.kind == kind).collect();
        if own.is_empty() {
            continue;
        }
        let time: Duration = own.iter().map(|part| part.time).sum();
        waited += time;
        header.push(format!("{kind};dur={:.1};desc=\"{}\"", ms(time), own.len()));
    }
    header.push(format!("rust;dur={:.1}", ms(total.saturating_sub(waited))));
    header.push(format!("total;dur={:.1}", ms(total)));
    header.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_parts_of_a_request_are_noted() {
        Meter::add("sql", "outside of a request", Instant::now());
        let (done, parts) = Meter::of(async {
            Meter::add("sql", "SELECT 1\n   FROM  dual", Instant::now());
            Meter::add(
                "search",
                "products",
                Instant::now() - Duration::from_millis(5),
            );
            7
        })
        .await;
        assert_eq!(done, 7);
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].what, "SELECT 1 FROM dual");
        let header = server_timing(&parts, Duration::from_millis(20));
        assert!(
            header.starts_with("sql;dur=0.0;desc=\"1\", search;dur=5."),
            "{header}"
        );
        assert!(header.ends_with("total;dur=20.0"), "{header}");
    }
}
