//! The embedder's hook for container script sections that are not source
//! text: the engine finds each one, names the URL and the module shape it
//! needs, and a `ScriptDecoder` answers with source text or module bytecode.

use std::fmt;

use bobcat_core::ModuleBytecode;

pub trait ScriptDecoder: fmt::Debug + Send + Sync + 'static {
    fn decode(&self, script: &EncodedScript<'_>) -> Result<DecodedScript, String>;
}

#[derive(Debug)]
pub enum DecodedScript {
    Source(String),
    Module(ModuleBytecode),
}

#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct EncodedScript<'a> {
    pub section: SectionKind,
    pub name: &'a str,
    pub bytes: &'a [u8],
    pub module: ModuleShape<'a>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct ModuleShape<'a> {
    pub name: &'a str,
    pub imports: &'a [(&'a str, &'a [&'a str])],
    pub undefined_names: &'a [&'a str],
    pub completion: Completion,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SectionKind {
    RootLepus,
    LepusChunk,
    JsBytecode,
    CustomSection,
}

impl fmt::Display for SectionKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::RootLepus => "ROOT_LEPUS",
            Self::LepusChunk => "LEPUS_CHUNK",
            Self::JsBytecode => "JS_BYTECODE",
            Self::CustomSection => "JsBytecode custom",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Completion {
    Discard,
    DefaultExport,
    ExportScript,
}
