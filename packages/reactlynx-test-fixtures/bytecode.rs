//! Native bundles whose scripts the encoder wrote as bytecode, for the tests
//! of `bobcat-source`'s script decoder hook. Run
//! `pnpm --filter reactlynx-test-fixtures build` before compiling tests;
//! `scripts/bytecode-bundles.ts` writes the registry.
#![allow(
    dead_code,
    reason = "each consumer uses a subset of the generated bundles"
)]

pub type Chunk = (&'static str, &'static [u8]);

pub struct Card {
    pub name: &'static str,
    pub page: &'static [u8],
    pub js_bytecode_page: &'static [u8],
    pub chunks: &'static [Chunk],
    pub sources: &'static [(&'static str, &'static str)],
    pub expected: &'static [&'static str],
    pub source: SourceCard,
}

impl std::fmt::Debug for Card {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Card")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

pub struct SourceCard {
    pub page: &'static [u8],
    pub entry: &'static str,
    pub lepus_chunks: &'static [(&'static str, &'static str)],
    pub chunks: &'static [Chunk],
}

pub fn card(name: &str) -> &'static Card {
    CARDS
        .iter()
        .find(|card| card.name == name)
        .unwrap_or_else(|| panic!("unknown bytecode card: {name}"))
}

include!("dist/bytecode/index.rs");
