//! Readings for a measured run: the reading an embedder's probe returns, the
//! one-line `key=value` formats the run prints, and the frame-time summary of
//! the `frames` command.
//!
//! A headed run reads its first frames from the view's own `paint` entries,
//! not from the turn of the event loop that delivers them, so a reading's
//! elapsed time ends where the painter's present returned. Its stage lines
//! are written from the entry's own Lynx key table
//! (`PerformanceEntry::lynx_fields`), each time moved from the view's Unix
//! timeline back onto the meter's clock, so the names are the engine's.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryReading {
    pub heap_live_bytes: usize,
    pub heap_peak_bytes: usize,
    pub allocations: u64,
    pub footprint_bytes: Option<u64>,
    pub footprint_peak_bytes: Option<u64>,
    pub cpu_time: Option<Duration>,
    pub instructions: Option<u64>,
    pub cycles: Option<u64>,
}

pub type MemoryProbe = fn() -> MemoryReading;

pub(crate) const NO_PROBE_MESSAGE: &str = "memory: this binary has no memory probe; the \
     `measure` example of bobcat-cli has one (cargo run --release -p bobcat-cli --example \
     measure -- -i URL --headless)";

#[derive(Clone, Copy, Debug)]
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
    let cpu_us = reading
        .cpu_time
        .map(|time| u64::try_from(time.as_micros()).unwrap_or(u64::MAX));
    for (key, value) in [
        ("footprint", reading.footprint_bytes),
        ("footprint_peak", reading.footprint_peak_bytes),
        ("cpu_us", cpu_us),
        ("instructions", reading.instructions),
        ("cycles", reading.cycles),
    ] {
        if let Some(value) = value {
            let _ = write!(line, " {key}={value}");
        }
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

#[cfg(target_os = "macos")]
mod window {
    use std::time::Instant;

    use bobcat_core::ClockInstant;
    use bobcat_core::performance::{LynxValue, PerformanceEntry, TimeOrigin};

    use super::{Meter, memory_line};

    impl Meter {
        pub(crate) fn window_occluded(&self, occluded: bool) {
            println!(
                "window occluded={occluded} elapsed_ms={}",
                self.start.elapsed().as_millis()
            );
        }

        pub(crate) fn report_entry(
            &self,
            entry: &PerformanceEntry,
            origin: &TimeOrigin,
            pipeline_staged: &mut bool,
        ) {
            match entry {
                PerformanceEntry::Paint(paint) => {
                    self.report_at(paint.name.as_str(), paint.start.instant());
                }
                PerformanceEntry::LoadBundle(_) => self.print_stages(entry, origin),
                PerformanceEntry::Pipeline(_) if !*pipeline_staged => {
                    *pipeline_staged = true;
                    self.print_stages(entry, origin);
                }
                _ => {}
            }
        }

        fn report_at(&self, label: &str, at: ClockInstant) {
            let reading = (self.probe)();
            let elapsed = at.into_std().saturating_duration_since(self.start);
            println!("{}", memory_line(label, elapsed, &reading));
        }

        fn print_stages(&self, entry: &PerformanceEntry, origin: &TimeOrigin) {
            let origin_us = signed_micros(origin.instant().instant().into_std(), self.start);
            let marks = entry
                .lynx_fields(origin)
                .filter_map(|(key, value)| match value {
                    LynxValue::Number(at) if !key.ends_with(".duration") => Some((key, at)),
                    _ => None,
                });
            for line in stage_lines(entry.name(), marks, origin.unix_millis(), origin_us) {
                println!("{line}");
            }
        }
    }

    fn stage_lines<K: AsRef<str>>(
        entry: &str,
        marks: impl Iterator<Item = (K, f64)>,
        origin_unix_millis: f64,
        origin_us: i64,
    ) -> Vec<String> {
        #[allow(
            clippy::cast_possible_truncation,
            reason = "a mark is milliseconds from the view's time origin, far inside i64 \
                      microseconds"
        )]
        let mut stages: Vec<(i64, K)> = marks
            .map(|(key, at)| {
                let offset = ((at - origin_unix_millis) * 1000.0).round() as i64;
                (origin_us.saturating_add(offset), key)
            })
            .collect();
        stages.sort_by_key(|(elapsed, _)| *elapsed);
        stages
            .into_iter()
            .map(|(elapsed, key)| {
                format!(
                    "stage entry={entry} name={} elapsed_us={elapsed}",
                    key.as_ref()
                )
            })
            .collect()
    }

    fn signed_micros(at: Instant, start: Instant) -> i64 {
        match at.checked_duration_since(start) {
            Some(after) => i64::try_from(after.as_micros()).unwrap_or(i64::MAX),
            None => i64::try_from(start.duration_since(at).as_micros()).map_or(i64::MIN, |us| -us),
        }
    }

    #[cfg(test)]
    mod tests {
        use std::time::{Duration, Instant};

        use super::{signed_micros, stage_lines};

        #[test]
        fn stage_lines_move_unix_marks_onto_the_meter_clock_in_time_order() {
            let origin = 1_765_000_000_123.456;
            let marks = [
                ("paintEnd", 1_765_000_000_140.001),
                ("loadBundleStart", 1_765_000_000_123.457),
                ("loadBundleEnd", 1_765_000_000_125.789),
            ];
            assert_eq!(
                stage_lines("loadBundle", marks.into_iter(), origin, 40_000),
                [
                    "stage entry=loadBundle name=loadBundleStart elapsed_us=40001",
                    "stage entry=loadBundle name=loadBundleEnd elapsed_us=42333",
                    "stage entry=loadBundle name=paintEnd elapsed_us=56545",
                ]
            );
            let before = [("createLynxStart", origin - 0.5)];
            assert_eq!(
                stage_lines("loadBundle", before.into_iter(), origin, 100),
                ["stage entry=loadBundle name=createLynxStart elapsed_us=-400"]
            );
        }

        #[test]
        fn signed_micros_counts_back_from_the_start() {
            let start = Instant::now();
            let later = start + Duration::from_micros(1500);
            assert_eq!(signed_micros(later, start), 1500);
            assert_eq!(signed_micros(start, later), -1500);
        }
    }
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
            ..MemoryReading::default()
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
    fn the_process_counters_follow_the_footprint_and_cpu_time_is_in_microseconds() {
        let reading = MemoryReading {
            heap_live_bytes: 1,
            heap_peak_bytes: 2,
            allocations: 3,
            footprint_bytes: Some(4),
            footprint_peak_bytes: Some(5),
            cpu_time: Some(Duration::from_nanos(6_789_999)),
            instructions: Some(7),
            cycles: Some(8),
        };
        assert_eq!(
            memory_line(
                "first-contentful-paint",
                Duration::from_micros(2500),
                &reading
            ),
            "memory label=first-contentful-paint elapsed_ms=2 heap_live=1 heap_peak=2 \
             allocations=3 footprint=4 footprint_peak=5 cpu_us=6789 instructions=7 cycles=8"
        );
        let reading = MemoryReading {
            footprint_bytes: None,
            instructions: None,
            ..reading
        };
        assert!(
            memory_line("x", Duration::ZERO, &reading)
                .ends_with("allocations=3 footprint_peak=5 cpu_us=6789 cycles=8")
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
