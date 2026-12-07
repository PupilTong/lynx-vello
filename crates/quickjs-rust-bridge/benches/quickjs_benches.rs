//! Consolidated benchmarks for `quickjs-rust-bridge`.
//!
//! Kept in one binary so fat-LTO benchmark builds link `quickjs-rust-bridge`
//! once instead of once per suite. Select a suite with
//! `cargo bench -p quickjs-rust-bridge -- <module>`.

mod host_calls;
mod js_execution;

fn main() {
    divan::main();
}
