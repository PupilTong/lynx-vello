//! `bobcat` command-line runner — an embedder of [`bobcat_core::LynxView`].
//!
//! The CLI owns exactly the embedder's share: argument parsing, local
//! `file:///` input bytes, OS initialization (the macOS window and its event
//! loop, the debugger-like command prompt), device metrics, input relay, the
//! draw target, and PNG output. The pipeline — tree, commits, style, layout,
//! paint, frame scheduling, the script and render threads — is the engine's;
//! every CLI event handler is a relay into it.
//!
//! It uses `bobcat-resources` for the decoded input and everything that input
//! names — files beside it, data URLs, HTTP resources, and images — including
//! the embedder-owned caches and image decoding that feed painter turns.

// The workspace-wide `unsafe_code = "warn"` says a block may exist; this says
// it must explain itself. Crate-local rather than workspace-wide because `terminus`
// and `quickjs-rust-bridge` are not at this bar yet.
#![warn(clippy::undocumented_unsafe_blocks)]

use std::ffi::OsString;
use std::path::PathBuf;

use bobcat_core::EngineEvent;
use bobcat_core::script::{ScriptError, ScriptErrorKind, ScriptErrorPhase};

mod args;
mod command;
mod headless;
#[cfg(target_os = "macos")]
mod ime;
#[cfg(target_os = "macos")]
mod keys;
#[cfg(target_os = "macos")]
mod macos;
mod measure;
mod page;
mod screenshot;
#[cfg(target_os = "macos")]
mod vsync;

pub use measure::{MemoryProbe, MemoryReading};
pub use screenshot::ScreenshotError;

pub const USAGE: &str = "\
Usage:
  bobcat -i <file:///absolute/path/to/input> [OPTIONS]

Options:
  -i, --input URL       local web bundle or Lynx XML URL (file:/// only)
      --headless        render without opening a window
      --glyph-atlas     enable the GPU glyph atlas cache
      --vsync FPS       headless frame-clock rate, 1..1000 (default: 60)
      --viewport WxH    initial CSS-pixel viewport (default: 393x727)
      --dpr RATIO       headless device-pixel ratio (default: 1)
      --locale TAG      BCP-47 language of the page's text, for font fallback
                        (default: the LC_ALL, LC_CTYPE or LANG environment,
                        else en-US)
      --preload-scripts CODES
                        ISO 15924 scripts (e.g. Hani,Latn) whose platform
                        font fallback is asked for in the locale's language
                        before the view is built (default: none)
  -h, --help            show this help
  -V, --version         show the version

bobcat accepts debugger-style commands on stdin. Use `screenshot [PATH]`
at the (bobcat) prompt to capture the live renderer, and enter `help` for
the full command list. Headed mode is currently available only on macOS.";

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CliError {
    #[error("{0}")]
    Arguments(String),
    #[error("the input URL cannot be represented as a local path: {0}")]
    InputUrl(String),
    #[error("could not read input `{path}`: {source}")]
    ReadInput {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error(transparent)]
    PageSource(#[from] bobcat_source::SourceError),
    #[error("could not run input `{input}`: {source}")]
    Script {
        input: String,
        #[source]
        source: bobcat_core::script::ScriptError,
    },
    #[error("could not start input `{input}`: {source}")]
    StartView {
        input: String,
        #[source]
        source: bobcat_core::LynxViewError,
    },
    #[error(transparent)]
    Engine(#[from] bobcat_core::EngineError),
    #[error("could not start the command console: {0}")]
    Console(#[source] std::io::Error),
    #[error("could not write screenshot `{path}`: {source}")]
    Screenshot {
        path: PathBuf,
        #[source]
        source: ScreenshotError,
    },
    #[error("could not run the macOS window: {0}")]
    Window(String),
    #[error("headed mode is currently supported only on macOS; use `--headless` on this platform")]
    UnsupportedHeadedPlatform,
}

impl CliError {
    pub(crate) fn arguments(message: impl Into<String>) -> Self {
        Self::Arguments(message.into())
    }

    fn from_fatal_event(input: &str, event: EngineEvent) -> Self {
        let input = input.to_owned();
        match event {
            EngineEvent::StartupFailed(source) => Self::StartView { input, source },
            EngineEvent::Panicked(source) => Self::Script { input, source },
            event => Self::Script {
                input,
                source: ScriptError {
                    kind: ScriptErrorKind::Other,
                    phase: ScriptErrorPhase::Execute,
                    message: format!("{event:?}").into(),
                    location: None,
                },
            },
        }
    }

    #[must_use]
    pub const fn is_argument_error(&self) -> bool {
        matches!(self, Self::Arguments(_))
    }

    #[must_use]
    pub const fn exit_code(&self) -> i32 {
        if self.is_argument_error() { 2 } else { 1 }
    }
}

pub fn run_from_env() -> Result<(), CliError> {
    run(std::env::args_os().skip(1))
}

pub fn run(arguments: impl IntoIterator<Item = OsString>) -> Result<(), CliError> {
    match args::parse(arguments)? {
        args::Invocation::Help => {
            println!("{USAGE}");
            Ok(())
        }
        args::Invocation::Version => {
            println!("bobcat {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        args::Invocation::Run(options) => {
            let _ = std::thread::Builder::new()
                .name("bobcat-fonts".to_owned())
                .spawn(bobcat_core::preload_system_fonts);
            let program = page::Program::load(&options.input)?;
            if options.headless {
                headless::run(&program, &options, None)
            } else {
                run_headed(program, &options)
            }
        }
    }
}

pub fn run_measured(
    arguments: impl IntoIterator<Item = OsString>,
    probe: MemoryProbe,
) -> Result<(), CliError> {
    let meter = measure::Meter::start(probe);
    let args::Invocation::Run(options) = args::parse(arguments)? else {
        return Err(CliError::arguments(
            "a measured run takes only a `--headless` run, not `--help` or `--version`",
        ));
    };
    if !options.headless {
        return Err(CliError::arguments("a measured run needs `--headless`"));
    }
    bobcat_core::preload_system_fonts();
    meter.report("fonts");
    let program = page::Program::load(&options.input)?;
    meter.report("loaded");
    headless::run(&program, &options, Some(&meter))
}

fn start_group<R: bobcat_core::EventRequester>(
    event_requester: std::sync::Arc<R>,
    locale: &str,
    scripts: &[String],
    input: &str,
) -> Result<bobcat_core::LynxGroup, CliError> {
    let start = || {
        let group = pollster::block_on(bobcat_core::LynxGroup::new(
            event_requester,
            bobcat_core::StyleThreads::Auto,
        ))?;
        if !scripts.is_empty() {
            let scripts: Vec<&str> = scripts.iter().map(String::as_str).collect();
            group.preload_text(locale, &scripts)?;
        }
        Ok(group)
    };
    start().map_err(|source| CliError::StartView {
        input: input.to_owned(),
        source,
    })
}

#[cfg(target_os = "macos")]
fn run_headed(program: page::Program, options: &args::Options) -> Result<(), CliError> {
    macos::run(program, options)
}

#[cfg(not(target_os = "macos"))]
fn run_headed(_program: page::Program, _options: &args::Options) -> Result<(), CliError> {
    Err(CliError::UnsupportedHeadedPlatform)
}
