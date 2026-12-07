//! Consolidated benchmarks for `bobcat-core`.
//!
//! Kept in one binary so fat-LTO benchmark builds link `bobcat-core` once
//! instead of once per suite. Select a suite with
//! `cargo bench -p bobcat-core -- <module>`.

mod canvas_pixels;
mod script_boundary;
mod scroll_events;
mod steps;

fn main() {
    divan::main();
}
