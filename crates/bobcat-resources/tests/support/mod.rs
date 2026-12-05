//! A group, a resource system and a view over its `ViewResources`, shared by
//! the integration targets that boot a card through the shipped fetcher.

use std::sync::Arc;

use bobcat_core::{
    DrawTarget, EventRequester, LynxGroup, LynxView, Painter, StyleThreads, ViewSources,
};
use bobcat_resources::{Resources, ResourcesConfig, ViewResources};

pub const SCREEN: bobcat_core::ScreenMetrics =
    bobcat_core::ScreenMetrics::for_viewport(32.0, 24.0, 1.0);
pub const DEVICE: bobcat_core::DeviceSize = bobcat_core::DeviceSize::new(32.0, 24.0);

struct Wake(flume::Sender<()>);
impl EventRequester for Wake {
    fn request_event(&self) {
        let _ = self.0.send(());
    }
}

pub async fn setup() -> (LynxGroup, Resources, flume::Receiver<()>) {
    let (wake, receiver) = flume::unbounded();
    let group = LynxGroup::new(Arc::new(Wake(wake)), StyleThreads::Sequential)
        .await
        .unwrap();
    let resources = Resources::new(
        ResourcesConfig {
            base_url: Some("app:///".parse().unwrap()),
            log_to_stderr: false,
            ..ResourcesConfig::default()
        },
        || panic!("source completions must not use the image/host wakeup"),
    );
    (group, resources, receiver)
}

pub async fn view(
    group: &LynxGroup,
    resources: &Resources,
    sources: ViewSources,
) -> (LynxView<ViewResources>, Painter) {
    let view = group
        .create_lynx_view(32.0, 24.0, 1.0, resources.builder(), Vec::new(), sources)
        .unwrap();
    let mut painter = Painter::new(DrawTarget::Offscreen, 32.0, 24.0, 1.0)
        .await
        .unwrap();
    painter.attach(&view).unwrap();
    (view, painter)
}
