//! Local-file adaptation around [`bobcat_source::PageSource`].
//!
//! `bobcat-source` owns container sniffing, decoding and `StyleInfo` lowering.
//! This CLI remains the embedder: it reads the file, configures the shared
//! reference resource system, registers the decoded in-memory sources, and
//! chooses the cache and wakeup policy for the view it owns.
//!
//! A `.web.bundle` is decoded while its view boots: loading reads only its
//! section table ([`BundleDecoder::defer`]), and the decode and registration run
//! on the resource system's blocking pool from [`Program::resources`] on,
//! while the group, the view and the painter are built.

use bobcat_core::{DeviceSize, ScreenMetrics, ViewSources};
use bobcat_resources::{DiskCacheConfig, NativePlatform, Resources, ResourcesConfig};
use bobcat_source::{BundleDecoder, DeferredPage};
use url::Url;

use crate::cli::CliError;

const DISK_CACHE_BUDGET: u64 = 256 * 1024 * 1024;

#[derive(Debug)]
pub(crate) struct Program {
    pub(crate) input: String,
    source: DeferredPage,
    bundles: BundleDecoder,
}

impl Program {
    pub(crate) fn load(input: &Url) -> Result<Self, CliError> {
        let path = input
            .to_file_path()
            .map_err(|()| CliError::InputUrl(input.to_string()))?;
        let bytes = std::fs::read(&path).map_err(|source| CliError::ReadInput {
            path: path.clone(),
            source,
        })?;
        Self::from_bytes(input, bytes)
    }

    fn from_bytes(input: &Url, bytes: Vec<u8>) -> Result<Self, CliError> {
        let bundles = BundleDecoder::new();
        let source = bundles.defer(input, bytes)?;
        Ok(Self {
            input: source.input_url().to_string(),
            source,
            bundles,
        })
    }

    pub(crate) fn sources(
        &self,
        screen: ScreenMetrics,
        device: DeviceSize,
        locale: &str,
    ) -> ViewSources {
        self.source.view_sources(screen, device, locale)
    }

    pub(crate) fn resources(&self, wakeup: impl Fn() + Send + Sync + 'static) -> Resources {
        self.resources_with(
            DiskCacheConfig::at_default_location(DISK_CACHE_BUDGET).as_ref(),
            wakeup,
        )
    }

    fn resources_with(
        &self,
        disk_cache: Option<&DiskCacheConfig>,
        wakeup: impl Fn() + Send + Sync + 'static,
    ) -> Resources {
        let (platform, notes) = NativePlatform::new(disk_cache);
        let resources = Resources::with_platform(
            ResourcesConfig {
                base_url: Some(self.source.input_url().clone()),
                container_installer: Some(std::sync::Arc::new(self.bundles.clone())),
                ..ResourcesConfig::default()
            },
            platform,
            notes,
            wakeup,
        );
        self.source.register_in_background(&resources);
        for note in resources.take_notes() {
            eprintln!("bobcat: warning: {note}");
        }
        resources
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input_url() -> Url {
        Url::parse("file:///tmp/card.lynx.xml").expect("test URL")
    }

    #[test]
    fn the_program_registers_its_sources_with_the_resource_system() {
        let program = Program::from_bytes(
            &input_url(),
            b"<lynx engine-version=\"4.2\"><style>a{}</style><script thread=\"main\">main</script></lynx>"
                .to_vec(),
        )
        .expect("valid XML program");
        let resources = program.resources_with(None, || {});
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
