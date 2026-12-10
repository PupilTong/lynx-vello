//! Local-file adaptation around [`bobcat_source::PageSource`].
//!
//! `bobcat-source` owns container sniffing, decoding and `StyleInfo` lowering.
//! This CLI remains the embedder: it reads the file and chooses the cache and
//! wakeup policy for the view it owns.
//!
//! A `.web.bundle` is decoded while its view boots, on the resource system's
//! blocking pool, while the group, the view and the painter are built.
//!
//! Reading the file, deferring its decode, opening the resource system with
//! its disk caches and registering the page with it are separate steps. A
//! measured run reads the file and opens the caches before its
//! `decode-start` reading and then takes the same decode and registration
//! `bobcat` takes.

use std::sync::Arc;

use bobcat_core::{DeviceSize, ScreenMetrics, ViewSources};
use bobcat_resources::{DiskCacheConfig, NativePlatform, Resources, ResourcesConfig};
use bobcat_source::{DeferredPage, PageSource};
use url::Url;

use crate::cli::CliError;

const DISK_CACHE_BUDGET: u64 = 256 * 1024 * 1024;

#[derive(Debug)]
pub(crate) struct Input {
    url: Url,
    bytes: Vec<u8>,
}

impl Input {
    pub(crate) fn read(url: &Url) -> Result<Self, CliError> {
        let path = url
            .to_file_path()
            .map_err(|()| CliError::InputUrl(url.to_string()))?;
        let bytes = std::fs::read(&path).map_err(|source| CliError::ReadInput { path, source })?;
        Ok(Self {
            url: url.clone(),
            bytes,
        })
    }

    pub(crate) const fn url(&self) -> &Url {
        &self.url
    }
}

#[derive(Debug)]
pub(crate) struct Program {
    pub(crate) input: String,
    source: DeferredPage,
}

impl Program {
    pub(crate) fn load(input: &Url) -> Result<Self, CliError> {
        Self::decode(Input::read(input)?)
    }

    pub(crate) fn decode(input: Input) -> Result<Self, CliError> {
        let source = PageSource::defer(&input.url, input.bytes)?;
        Ok(Self {
            input: source.input_url().to_string(),
            source,
        })
    }

    pub(crate) const fn url(&self) -> &Url {
        self.source.input_url()
    }

    pub(crate) fn sources(
        &self,
        screen: ScreenMetrics,
        device: DeviceSize,
        locale: &str,
    ) -> ViewSources {
        self.source.view_sources(screen, device, locale)
    }

    pub(crate) fn register(&self, resources: &Resources) {
        self.source.register_in_background(resources);
    }

    pub(crate) fn into_input(self) -> String {
        self.input
    }
}

pub(crate) fn open_resources(
    base_url: &Url,
    wakeup: impl Fn() + Send + Sync + 'static,
) -> Resources {
    open_resources_with(
        base_url,
        DiskCacheConfig::at_default_location(DISK_CACHE_BUDGET).as_ref(),
        wakeup,
    )
}

fn open_resources_with(
    base_url: &Url,
    disk_cache: Option<&DiskCacheConfig>,
    wakeup: impl Fn() + Send + Sync + 'static,
) -> Resources {
    let (platform, notes) = NativePlatform::new(disk_cache);
    let resources = Resources::with_platform(
        ResourcesConfig {
            base_url: Some(base_url.clone()),
            container_installer: Some(Arc::new(bobcat_source::BundleInstaller)),
            ..ResourcesConfig::default()
        },
        platform,
        notes,
        wakeup,
    );
    for note in resources.take_notes() {
        eprintln!("bobcat: warning: {note}");
    }
    resources
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input_url() -> Url {
        Url::parse("file:///tmp/card.lynx.xml").expect("test URL")
    }

    #[test]
    fn the_program_registers_its_sources_with_the_resource_system() {
        let program = Program::decode(Input {
            url: input_url(),
            bytes: b"<lynx engine-version=\"4.2\"><style>a{}</style><script thread=\"main\">main</script></lynx>"
                .to_vec(),
        })
        .expect("valid XML program");
        let resources = open_resources_with(program.url(), None, || {});
        program.register(&resources);
        assert_eq!(resources.base_url(), Some(input_url()));
        let screen = ScreenMetrics::for_viewport(32.0, 24.0, 1.0);
        assert_eq!(
            Some(
                program
                    .sources(screen, DeviceSize::new(32.0, 24.0), "en-US")
                    .base_url
            ),
            resources.base_url().map(String::from)
        );
        assert!(resources.unregister("bobcat-memory://lynx-xml/main-thread.js"));
        assert!(resources.unregister("bobcat-memory://lynx-xml/style.css"));
        assert!(!resources.unregister("bobcat-memory://lynx-xml/app-service.js"));
    }
}
