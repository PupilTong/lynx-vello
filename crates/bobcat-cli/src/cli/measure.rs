//! Readings for a measured headless run: the memory reading an embedder's
//! probe returns, the one-line `key=value` formats the run prints, and the
//! frame-time summary of the `frames` command.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryReading {
    pub heap_live_bytes: usize,
    pub heap_peak_bytes: usize,
    pub allocations: u64,
    pub footprint_bytes: Option<u64>,
}

pub type MemoryProbe = fn() -> MemoryReading;

pub(crate) const NO_PROBE_MESSAGE: &str = "memory: this binary has no memory probe; the \
     `measure` example of bobcat-cli has one (cargo run --release -p bobcat-cli --example \
     measure -- -i URL --headless)";

#[derive(Debug)]
pub(crate) struct Meter {
    probe: MemoryProbe,
    start: Instant,
}

impl Meter {
    pub(crate) fn start(probe: MemoryProbe) -> Self {
        let meter = Self {
            probe,
            start: Instant::now(),
        };
        meter.report("start");
        meter
    }

    pub(crate) fn report(&self, label: &str) {
        let reading = (self.probe)();
        println!("{}", memory_line(label, self.start.elapsed(), &reading));
    }
}

pub(crate) fn report(meter: Option<&Meter>, label: &str) {
    if let Some(meter) = meter {
        meter.report(label);
    }
}

pub(crate) fn memory_line(label: &str, elapsed: Duration, reading: &MemoryReading) -> String {
    let mut line = format!(
        "memory label={label} elapsed_ms={} heap_live={} heap_peak={} allocations={}",
        elapsed.as_millis(),
        reading.heap_live_bytes,
        reading.heap_peak_bytes,
        reading.allocations,
    );
    if let Some(footprint) = reading.footprint_bytes {
        let _ = write!(line, " footprint={footprint}");
    }
    line
}

pub(crate) fn frames_line(draws: &mut [Duration], turns: &mut [Duration]) -> String {
    let (draw_median, draw_min, draw_max) = spread(draws);
    let (turn_median, turn_min, turn_max) = spread(turns);
    format!(
        "frames count={} draw_us_median={draw_median} draw_us_min={draw_min} \
         draw_us_max={draw_max} turn_us_median={turn_median} turn_us_min={turn_min} \
         turn_us_max={turn_max}",
        draws.len()
    )
}

fn spread(samples: &mut [Duration]) -> (u128, u128, u128) {
    samples.sort_unstable();
    let micros = |index: usize| samples.get(index).map_or(0, Duration::as_micros);
    let count = samples.len();
    let median = if count % 2 == 0 && count > 0 {
        u128::midpoint(micros(count / 2 - 1), micros(count / 2))
    } else {
        micros(count / 2)
    };
    (median, micros(0), micros(count.saturating_sub(1)))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{MemoryReading, frames_line, memory_line};

    #[test]
    fn a_memory_line_is_key_value_pairs_and_omits_a_missing_footprint() {
        let reading = MemoryReading {
            heap_live_bytes: 1024,
            heap_peak_bytes: 4096,
            allocations: 7,
            footprint_bytes: None,
        };
        assert_eq!(
            memory_line("steady", Duration::from_millis(1500), &reading),
            "memory label=steady elapsed_ms=1500 heap_live=1024 heap_peak=4096 allocations=7"
        );
        let reading = MemoryReading {
            footprint_bytes: Some(65536),
            ..reading
        };
        assert!(
            memory_line("x", Duration::ZERO, &reading).ends_with("allocations=7 footprint=65536")
        );
    }

    #[test]
    fn a_frames_line_reports_median_minimum_and_maximum_in_microseconds() {
        let micros = |values: &[u64]| -> Vec<Duration> {
            values.iter().copied().map(Duration::from_micros).collect()
        };
        let mut draws = micros(&[30, 10, 20]);
        let mut turns = micros(&[400, 100, 300, 200]);
        assert_eq!(
            frames_line(&mut draws, &mut turns),
            "frames count=3 draw_us_median=20 draw_us_min=10 draw_us_max=30 \
             turn_us_median=250 turn_us_min=100 turn_us_max=400"
        );
    }
}
