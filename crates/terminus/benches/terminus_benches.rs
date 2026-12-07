//! Consolidated benchmarks for `terminus`.
//!
//! Kept in one binary so fat-LTO benchmark builds link `terminus` once instead
//! of once per suite. Select a suite with
//! `cargo bench -p terminus -- <module>`.

mod accessibility;
mod animation;
mod container_units;
mod css;
mod culling;
mod custom_elements;
mod gpu;
mod hit_test;
mod lifecycle;
mod observe;
mod paint;
mod query_selector;
mod shadow;

fn main() {
    divan::main();
}
