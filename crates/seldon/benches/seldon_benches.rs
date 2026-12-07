//! Consolidated layout benchmarks for `seldon`.
//!
//! Kept in one binary so fat-LTO benchmark builds link `seldon` once instead of
//! once per suite. Select a suite with `cargo bench -p seldon -- <module>`.

mod support;
#[path = "../tests/support/mod.rs"]
mod test_support;

mod containment;
mod deep_nesting;
mod flexbox;
mod grid;
mod grid_lanes;
mod linear;
mod relative;
mod relayout;
mod seldon_flex;
mod text_block;

fn main() {
    divan::main();
}
