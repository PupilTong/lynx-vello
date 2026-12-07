//! The view's accessibility tree on the embedder side: the copy the prompt's
//! `show accessibility` prints, kept with `accesskit_consumer`, and, in headed
//! mode, the `accesskit_winit` adapter that hands the tree to the platform.

use std::fmt::Write as _;

use accesskit_consumer::{FilterResult, NodeRef, Tree, common_filter};
use bobcat_core::accesskit::{Action, TreeUpdate};
use bobcat_core::{EngineError, LynxView};
use bobcat_resources::ViewResources;

const LISTED_ACTIONS: [(Action, &str); 3] = [
    (Action::Click, "click"),
    (Action::Focus, "focus"),
    (Action::ScrollIntoView, "scroll-into-view"),
];

pub(crate) fn parse_action(name: &str) -> Option<Action> {
    LISTED_ACTIONS
        .iter()
        .find(|(_, listed)| *listed == name)
        .map(|(action, _)| *action)
}

#[derive(Debug, Default)]
pub(crate) struct AccessibilityTree {
    active: bool,
    tree: Option<Tree>,
}

impl AccessibilityTree {
    pub(crate) fn turn_on(&mut self, view: &LynxView<ViewResources>) -> Result<(), EngineError> {
        if !self.active {
            view.set_accessibility_active(true)?;
            self.active = true;
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn restart(&mut self, view: &LynxView<ViewResources>) -> Result<(), EngineError> {
        view.set_accessibility_active(false)?;
        self.active = false;
        self.turn_on(view)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn turn_off(&mut self, view: &LynxView<ViewResources>) -> Result<(), EngineError> {
        self.tree = None;
        self.active = false;
        view.set_accessibility_active(false)
    }

    pub(crate) fn apply(&mut self, update: TreeUpdate) {
        if update.tree.is_some() {
            self.tree = Some(Tree::new(update, true));
        } else if let Some(tree) = &mut self.tree {
            tree.update_and_process_changes(update, &mut IgnoreChanges);
        }
    }

    pub(crate) const fn is_ready(&self) -> bool {
        self.tree.is_some()
    }

    pub(crate) fn describe(&self) -> String {
        let Some(tree) = &self.tree else {
            return "accessibility: none".to_owned();
        };
        let mut lines = Vec::new();
        let root = tree.state().root();
        if common_filter(&root) == FilterResult::Include {
            describe_node(&root, 0, &mut lines);
        } else {
            for child in root.filtered_children(common_filter) {
                describe_node(&child, 0, &mut lines);
            }
        }
        let mut out = format!("accessibility: {} nodes", lines.len());
        for line in lines {
            out.push('\n');
            out.push_str(&line);
        }
        out
    }
}

fn describe_node(node: &NodeRef<'_>, depth: usize, lines: &mut Vec<String>) {
    let mut line = format!(
        "{:indent$}{} {:?}",
        "",
        node.locate().0.0,
        node.role(),
        indent = depth * 2
    );
    if let Some(label) = node.label() {
        let _ = write!(line, " label={label:?}");
    }
    if let Some(value) = node.value() {
        let _ = write!(line, " value={value:?}");
    }
    let actions: Vec<&str> = LISTED_ACTIONS
        .iter()
        .filter(|(action, _)| node.supports_action(*action, &common_filter))
        .map(|(_, name)| *name)
        .collect();
    if !actions.is_empty() {
        let _ = write!(line, " actions={}", actions.join(","));
    }
    if let Some(bounds) = node.bounding_box() {
        let _ = write!(
            line,
            " at {},{} {}x{}",
            bounds.x0,
            bounds.y0,
            bounds.width(),
            bounds.height()
        );
    }
    lines.push(line);
    for child in node.filtered_children(common_filter) {
        describe_node(&child, depth + 1, lines);
    }
}

struct IgnoreChanges;

impl accesskit_consumer::TreeChangeHandler for IgnoreChanges {
    fn node_added(&mut self, _: &NodeRef<'_>) {}
    fn node_updated(&mut self, _: &NodeRef<'_>, _: &NodeRef<'_>) {}
    fn focus_moved(&mut self, _: Option<&NodeRef<'_>>, _: Option<&NodeRef<'_>>) {}
    fn node_removed(&mut self, _: &NodeRef<'_>) {}
}

#[cfg(target_os = "macos")]
pub(crate) use platform::PlatformAdapter;

#[cfg(target_os = "macos")]
mod platform {
    use accesskit_winit::{Adapter, Event};
    use bobcat_core::accesskit::TreeUpdate;
    use winit::event::WindowEvent;
    use winit::event_loop::{ActiveEventLoop, EventLoopProxy};
    use winit::window::Window;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Forwarding {
        Off,
        AwaitingTree,
        On,
    }

    pub(crate) struct PlatformAdapter {
        adapter: Adapter,
        forwarding: Forwarding,
    }

    impl std::fmt::Debug for PlatformAdapter {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter
                .debug_struct("PlatformAdapter")
                .field("forwarding", &self.forwarding)
                .finish_non_exhaustive()
        }
    }

    impl PlatformAdapter {
        pub(crate) fn new<T: From<Event> + Send + 'static>(
            event_loop: &ActiveEventLoop,
            window: &Window,
            proxy: EventLoopProxy<T>,
        ) -> Self {
            Self {
                adapter: Adapter::with_event_loop_proxy(event_loop, window, proxy),
                forwarding: Forwarding::Off,
            }
        }

        pub(crate) fn process_event(&mut self, window: &Window, event: &WindowEvent) {
            self.adapter.process_event(window, event);
        }

        pub(crate) fn tree_requested(&mut self) {
            self.forwarding = Forwarding::AwaitingTree;
        }

        pub(crate) fn deactivated(&mut self) {
            self.forwarding = Forwarding::Off;
        }

        pub(crate) fn forward(&mut self, update: &TreeUpdate) {
            match self.forwarding {
                Forwarding::Off => return,
                Forwarding::AwaitingTree if update.tree.is_none() => return,
                Forwarding::AwaitingTree => self.forwarding = Forwarding::On,
                Forwarding::On => {}
            }
            self.adapter.update_if_active(|| update.clone());
        }
    }
}
