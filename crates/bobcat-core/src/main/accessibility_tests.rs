//! The accessibility tree through a real view. Every update is applied to an
//! `accesskit_consumer::Tree`, so an update that does not fit the tree
//! before it fails the test.
//!
//! Updates come from the observer thread. A test waits for them with a
//! round trip through the view's document thread and the observer (`sync`):
//! the document thread forwards it after the entries queued before it have
//! published, and the observer answers it after deriving from everything it
//! received before it, so the updates of every earlier command have been
//! posted when it returns.

use std::time::{Duration, Instant};

use accesskit_consumer::{NodeRef, Tree, TreeChangeHandler};
use terminus::link::accesskit::{Action, ActionRequest, NodeId, Role, TreeId, TreeUpdate};

use crate::EngineEvent;
use crate::test_support::{TestEngine, TestViewSpec, block_on, wait_for_boot};
use crate::view::{LynxGroup, NoWakeup, StyleThreads};

const AHEM: &[u8] = include_bytes!("../../../seldon/tests/fixtures/Ahem.ttf");

const PAGE: &str = r"
globalThis.renderPage = function () {
  const page = __CreatePage('card', 0);
  const text = (parent, words, style) => {
    const node = __CreateText(0);
    __AppendElement(node, __CreateRawText(words));
    if (style) __SetInlineStyles(node, style);
    __AppendElement(parent, node);
    return node;
  };
  const row = __CreateView(0);
  __SetInlineStyles(row, 'width:200px;height:20px');
  __AppendElement(page, row);
  text(row, 'Inside');
  __AddEventListener(row, 'tap', () => {
    __SetAttribute(row, 'aria-label', 'Tapped');
  }, {});
  text(page, 'Outside');
  const wifi = __CreateView(0);
  __SetAttribute(wifi, 'aria-label', 'Wi-Fi');
  __AppendElement(page, wifi);
  const picture = __CreateImage(0);
  __SetInlineStyles(picture, 'width:10px;height:10px');
  __AppendElement(page, picture);
  const send = __CreateView(0);
  __SetAttribute(send, 'role', 'button');
  text(send, 'Send');
  __AppendElement(page, send);
  const quiet = __CreateImage(0);
  __SetAttribute(quiet, 'role', 'none');
  __SetInlineStyles(quiet, 'width:10px;height:10px');
  __AppendElement(page, quiet);
  const legacy = __CreateView(0);
  __SetAttribute(legacy, 'accessibility-label', 'Legacy');
  __AppendElement(page, legacy);
  const title = __CreateView(0);
  __SetAttribute(title, 'role', 'heading');
  __SetAttribute(title, 'aria-label', 'Title');
  __AppendElement(page, title);
  const caption = __CreateView(0);
  __SetAttribute(caption, 'aria-label', 'Caption');
  __AppendElement(page, caption);
  const dial = __CreateView(0);
  __SetAttribute(dial, 'role', 'slider');
  __SetAttribute(dial, 'aria-selected', 'true');
  __SetAttribute(dial, 'aria-label', 'Volume');
  __SetAttribute(dial, 'aria-valuetext', '40%');
  __SetAttribute(dial, 'aria-roledescription', 'dial');
  __AppendElement(page, dial);
  const gone = __CreateView(0);
  __SetAttribute(gone, 'aria-hidden', 'true');
  text(gone, 'Gone');
  __AppendElement(page, gone);
  const scroller = __CreateScrollView(0);
  __SetAttribute(scroller, 'scroll-y', 'true');
  __SetInlineStyles(scroller, 'width:100px;height:50px');
  __AppendElement(page, scroller);
  for (let index = 0; index < 4; index++) {
    const item = __CreateView(0);
    __SetInlineStyles(item, 'height:40px;flex-shrink:0');
    text(item, 'Item ' + index);
    __AppendElement(scroller, item);
  }
  const field = __CreateElement('x-input', 0);
  __SetInlineStyles(field, 'width:100px;height:20px');
  __AppendElement(page, field);
  const labelled = (tag, label, style) => {
    const node = __CreateElement(tag, 0);
    __SetAttribute(node, 'aria-label', label);
    __SetInlineStyles(node, style || 'width:20px;height:10px');
    return node;
  };
  const vector = labelled('svg', 'Vector');
  __AppendElement(page, vector);
  const list = labelled('list', 'Feed', 'width:100px;height:30px');
  __AppendElement(page, list);
  const cell = labelled('list-item', 'Cell', 'width:100px;height:10px');
  __AppendElement(list, cell);
  const clip = labelled('video', 'Clip');
  __AppendElement(page, clip);
  const clipped = labelled('view', 'Clipped', 'overflow:hidden;width:20px;height:10px');
  __AppendElement(clipped, labelled('view', 'Tall', 'width:20px;height:40px;flex-shrink:0'));
  __AppendElement(page, clipped);
  const fixed = labelled('scroll-view', 'Fixed', 'width:20px;height:10px');
  __SetAttribute(fixed, 'scroll-y', 'true');
  __SetAttribute(fixed, 'enable-scroll', 'false');
  __AppendElement(fixed, labelled('view', 'Long', 'width:20px;height:40px;flex-shrink:0'));
  __AppendElement(page, fixed);
  const bubble = labelled('view', 'Bubble');
  __AddEvent(bubble, 'bindEvent', 'tap', 'onTap');
  __AppendElement(page, bubble);
  const captured = labelled('view', 'Captured');
  __AddEvent(captured, 'capture-bind', 'tap', 'onTap');
  __AppendElement(page, captured);
  const pressed = labelled('view', 'Pressed');
  __AddEvent(pressed, 'bindEvent', 'longpress', 'onPress');
  __AppendElement(page, pressed);
  globalThis.held = [page, row, wifi, picture, send, quiet, title, caption, dial, gone, scroller, field, legacy, vector, list, cell, clip, clipped, fixed, bubble, captured, pressed];
  __FlushElementTree();
};
globalThis.updatePage = function () {
  __SetAttribute(globalThis.held[2], 'aria-label', 'Reloaded');
  __FlushElementTree();
};
";

struct Ignore;

impl TreeChangeHandler for Ignore {
    fn node_added(&mut self, _: &NodeRef) {}
    fn node_updated(&mut self, _: &NodeRef, _: &NodeRef) {}
    fn focus_moved(&mut self, _: Option<&NodeRef>, _: Option<&NodeRef>) {}
    fn node_removed(&mut self, _: &NodeRef) {}
}

#[derive(Default)]
struct Accessibility {
    tree: Option<Tree>,
    updates: Vec<TreeUpdate>,
}

impl Accessibility {
    fn take(&mut self, engine: &mut TestEngine) -> usize {
        let mut taken = 0;
        for event in engine.pump() {
            if let EngineEvent::AccessibilityUpdate(update) = event {
                let update = *update;
                if let Some(tree) = &mut self.tree {
                    tree.update_and_process_changes(update.clone(), &mut Ignore);
                } else {
                    assert!(update.tree.is_some(), "the first update is a full tree");
                    self.tree = Some(Tree::new(update.clone(), true));
                }
                self.updates.push(update);
                taken += 1;
            }
        }
        taken
    }

    fn wait(&mut self, engine: &mut TestEngine, what: &str, until: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            sync(engine);
            self.take(engine);
            if self.tree.is_some() && until(self) {
                return;
            }
            assert!(Instant::now() < deadline, "no update {what}");
        }
    }

    fn tree(&self) -> &Tree {
        self.tree.as_ref().expect("a tree")
    }

    fn find(&self, matches: impl Fn(&NodeRef) -> bool) -> Option<NodeRef<'_>> {
        let mut pending = vec![self.tree().state().root()];
        while let Some(node) = pending.pop() {
            if matches(&node) {
                return Some(node);
            }
            pending.extend(node.children());
        }
        None
    }

    fn by_value(&self, value: &str) -> NodeRef<'_> {
        self.find(|node| node.data().value() == Some(value))
            .unwrap_or_else(|| panic!("a node with the value {value:?}"))
    }

    fn by_label(&self, label: &str) -> NodeRef<'_> {
        self.find(|node| node.data().label() == Some(label))
            .unwrap_or_else(|| panic!("a node labelled {label:?}"))
    }

    fn has_label(&self, label: &str) -> bool {
        self.find(|node| node.data().label() == Some(label))
            .is_some()
    }
}

fn spec() -> TestViewSpec {
    TestViewSpec::new(PAGE).with_default_font("Ahem", AHEM)
}

fn sync(engine: &TestEngine) -> bool {
    engine.view.observer_sync().expect("a live view")
}

fn settle(engine: &mut TestEngine) {
    engine.probe_document(|_| ()).expect("a live view");
    sync(engine);
}

fn activate(engine: &TestEngine, active: bool) {
    engine
        .view
        .set_accessibility_active(active)
        .expect("a live view takes the flag");
}

fn activated() -> (TestEngine, Accessibility) {
    let mut engine = spec().boot();
    activate(&engine, true);
    let mut accessibility = Accessibility::default();
    accessibility.wait(&mut engine, "after activation", |_| true);
    (engine, accessibility)
}

fn request(engine: &TestEngine, action: Action, target: NodeId) {
    engine
        .view
        .accessibility_action(ActionRequest {
            action,
            target_tree: TreeId::ROOT,
            target_node: target,
            data: None,
        })
        .expect("a live view takes an action");
}

#[test]
fn an_inactive_view_publishes_nothing() {
    let mut engine = spec().boot();
    let mut accessibility = Accessibility::default();
    for _ in 0..3 {
        settle(&mut engine);
    }
    assert_eq!(accessibility.take(&mut engine), 0);
}

#[test]
fn activation_publishes_one_full_tree() {
    let (mut engine, mut accessibility) = activated();
    assert_eq!(accessibility.updates.len(), 1);
    let first = &accessibility.updates[0];
    assert!(first.tree.is_some());
    assert!(first.nodes.len() > 20);
    for _ in 0..3 {
        settle(&mut engine);
    }
    assert_eq!(accessibility.take(&mut engine), 0);
}

#[test]
fn lynx_tags_and_aria_attributes_reach_the_tree() {
    let (_engine, accessibility) = activated();
    let wifi = accessibility.by_label("Wi-Fi");
    assert_eq!(wifi.role(), Role::Group);

    accessibility
        .find(|node| node.role() == Role::Image && node.data().label().is_none())
        .expect("an image without a label is exposed");
    let mut images = 0;
    let mut pending = vec![accessibility.tree().state().root()];
    while let Some(node) = pending.pop() {
        images += usize::from(node.role() == Role::Image);
        pending.extend(node.children());
    }
    assert_eq!(
        images, 2,
        "the image and the svg are images, and an image with role none is not"
    );
    assert_eq!(accessibility.by_label("Vector").role(), Role::Image);
    assert_eq!(accessibility.by_label("Feed").role(), Role::List);
    assert_eq!(accessibility.by_label("Cell").role(), Role::ListItem);
    assert_eq!(accessibility.by_label("Clip").role(), Role::Group);
    assert!(
        accessibility
            .find(|node| node.role() == Role::Video)
            .is_none()
    );
    assert_eq!(accessibility.by_label("Clipped").role(), Role::Group);
    assert_eq!(accessibility.by_label("Fixed").role(), Role::Group);

    assert!(!accessibility.has_label("Legacy"));

    let send = accessibility
        .find(|node| node.role() == Role::Button)
        .expect("the role button");
    assert_eq!(send.label().as_deref(), Some("Send"));
    assert!(send.children().all(|child| child.data().is_hidden()));
    assert!(accessibility.by_value("Send").is_hidden());

    assert_eq!(accessibility.by_label("Title").role(), Role::Heading);

    let caption = accessibility.by_label("Caption");
    assert_eq!(caption.role(), Role::Group);
    assert_eq!(caption.data().value(), None);

    let dial = accessibility.by_label("Volume");
    assert_eq!(dial.role(), Role::Slider);
    assert_eq!(dial.data().value(), Some("40%"));
    assert_eq!(dial.data().role_description(), Some("dial"));
    assert_eq!(dial.data().is_selected(), Some(true));

    assert!(accessibility.by_value("Gone").is_hidden());

    let scroller = accessibility
        .find(|node| node.role() == Role::ScrollView)
        .expect("the scroll-view");
    assert!(scroller.data().clips_children());
    assert!(
        accessibility
            .by_value("Item 0")
            .data()
            .supports_action(Action::ScrollIntoView)
    );

    assert!(
        accessibility
            .find(|node| node.role() == Role::TextInput)
            .expect("the x-input's editing host")
            .data()
            .supports_action(Action::Focus)
    );
}

#[test]
fn a_tap_listener_makes_its_text_clickable_and_click_runs_it() {
    let (mut engine, mut accessibility) = activated();
    let inside = accessibility.by_value("Inside");
    assert!(inside.data().supports_action(Action::Click));
    let target = inside.locate().0;
    assert!(
        !accessibility
            .by_value("Outside")
            .data()
            .supports_action(Action::Click)
    );
    assert!(!accessibility.has_label("Tapped"));

    request(&engine, Action::Click, target);
    accessibility.wait(&mut engine, "after the tap listener ran", |accessibility| {
        accessibility.has_label("Tapped")
    });
    let row = accessibility.by_label("Tapped");
    assert_eq!(row.role(), Role::Group);
    assert!(row.data().supports_action(Action::Click));
}

#[test]
fn a_tap_listener_of_any_form_makes_an_element_activatable() {
    let (_engine, accessibility) = activated();
    let clicks = |label: &str| {
        accessibility
            .by_label(label)
            .data()
            .supports_action(Action::Click)
    };
    assert!(clicks("Bubble"));
    assert!(clicks("Captured"));
    assert!(!clicks("Pressed"));
}

#[test]
fn scroll_into_view_moves_only_the_scroller_and_adds_what_enters_its_window() {
    let (mut engine, mut accessibility) = activated();
    let scroller = accessibility
        .find(|node| node.role() == Role::ScrollView)
        .expect("the scroll-view");
    assert_eq!(scroller.data().scroll_y(), Some(0.0));
    let scroller = scroller.locate().0;
    assert!(
        accessibility
            .find(|node| node.data().value() == Some("Item 3"))
            .is_none(),
        "the last item is outside the scroller's window"
    );
    let target = accessibility.by_value("Item 2").locate().0;
    let sent: Vec<_> = accessibility
        .updates
        .iter()
        .flat_map(|update| update.nodes.iter().cloned())
        .collect();
    let without_children = |node: &terminus::link::accesskit::Node| {
        let mut node = node.clone();
        node.clear_children();
        node
    };

    let before = accessibility.updates.len();
    request(&engine, Action::ScrollIntoView, target);
    accessibility.wait(&mut engine, "after the scroll", |accessibility| {
        accessibility.updates.len() > before
    });
    assert_eq!(accessibility.updates.len(), before + 1);
    let update = accessibility.updates.last().expect("an update");
    let (_, moved) = update
        .nodes
        .iter()
        .find(|(id, _)| *id == scroller)
        .expect("the scroller changed");
    assert_eq!(moved.scroll_y(), Some(80.0));
    for (id, node) in &update.nodes {
        if *id == scroller {
            continue;
        }
        if let Some((_, old)) = sent.iter().rev().find(|(old, _)| old == id) {
            assert_eq!(
                without_children(old),
                without_children(node),
                "a node sent before changes only in which children are in the window"
            );
        }
    }
    accessibility.by_value("Item 3");
}

#[test]
fn focus_focuses_a_text_field() {
    let (mut engine, mut accessibility) = activated();
    let host = accessibility
        .find(|node| node.role() == Role::TextInput)
        .expect("the x-input's editing host")
        .locate()
        .0;
    assert_ne!(accessibility.updates[0].focus, host);

    request(&engine, Action::Focus, host);
    accessibility.wait(&mut engine, "moving focus", |accessibility| {
        accessibility
            .updates
            .last()
            .is_some_and(|update| update.focus == host)
    });
    let focused = engine
        .probe_document(|document| document.focused().map(terminus::link::NodeId::to_bits))
        .expect("a live view");
    assert_eq!(focused, Some(host.0));
}

#[test]
fn actions_on_a_missing_node_are_ignored() {
    let (mut engine, mut accessibility) = activated();
    request(&engine, Action::Click, NodeId(u64::MAX));
    request(&engine, Action::Focus, NodeId(0));
    settle(&mut engine);
    assert_eq!(accessibility.take(&mut engine), 0);
}

#[test]
fn activation_before_boot_and_reload_keep_one_consistent_tree() {
    let mut engine = spec().create(std::sync::Arc::new(crate::NoWakeup));
    engine
        .view
        .set_accessibility_active(true)
        .expect("a booting view takes the flag");
    wait_for_boot(&mut engine);
    let mut accessibility = Accessibility::default();
    accessibility.wait(&mut engine, "with the page", |accessibility| {
        accessibility.has_label("Wi-Fi")
    });
    assert!(accessibility.updates[0].tree.is_some());
    assert!(
        accessibility.updates[1..]
            .iter()
            .all(|update| update.tree.is_none())
    );

    engine
        .view
        .reload("{}".to_owned(), String::new())
        .expect("a ready view reloads");
    accessibility.wait(&mut engine, "after the reload", |accessibility| {
        accessibility.has_label("Reloaded")
    });
}

#[test]
fn deactivation_stops_updates_and_reactivation_sends_a_full_tree() {
    let (mut engine, mut accessibility) = activated();
    engine
        .view
        .set_accessibility_active(false)
        .expect("a live view takes the flag");
    engine
        .probe_document(|document| {
            let page = document.document_element().id();
            let extra = document.create_element("view", ());
            document.set_attribute(extra, "aria-label", "Late");
            document.append_child(page, extra);
        })
        .expect("a live view");
    settle(&mut engine);
    assert_eq!(accessibility.take(&mut engine), 0);

    engine
        .view
        .set_accessibility_active(true)
        .expect("a live view takes the flag");
    let mut again = Accessibility::default();
    again.wait(&mut engine, "after reactivation", |again| {
        again.has_label("Late")
    });
    assert!(again.updates[0].tree.is_some());
}

#[test]
fn the_observer_thread_runs_only_while_a_view_observes() {
    let mut engine = spec().boot();
    assert!(!sync(&engine), "no thread before activation");
    activate(&engine, true);
    assert!(sync(&engine), "the thread answers once activated");
    let mut accessibility = Accessibility::default();
    accessibility.take(&mut engine);
    assert!(accessibility.tree.is_some());
    activate(&engine, false);
    assert!(!sync(&engine), "joined after the last view let go");
    activate(&engine, true);
    assert!(sync(&engine));
    let mut again = Accessibility::default();
    assert_eq!(again.take(&mut engine), 1);
    assert!(again.updates[0].tree.is_some(), "a full tree again");
}

#[test]
fn a_painter_scroll_without_a_commit_updates_the_scroller() {
    let (mut engine, mut accessibility) = activated();
    let scroller = accessibility
        .find(|node| node.role() == Role::ScrollView)
        .expect("the scroll-view")
        .locate()
        .0;
    let (center, commit) = engine
        .probe_document(move |document| {
            let node = terminus::link::NodeId::from_bits(scroller.0).expect("a live node");
            let rect = document
                .bounding_client_rect(node)
                .expect("a laid-out scroller");
            let commit = document.committed_frame().expect("a frame").commit_id();
            (rect.center(), commit)
        })
        .expect("a live view");
    let before = accessibility.updates.len();
    engine.dispatch_input(terminus::link::input::InputEvent::wheel(
        center,
        terminus::link::Vector2D::new(0.0, 10.0),
    ));
    accessibility.wait(&mut engine, "after the painter scrolled", |accessibility| {
        accessibility.updates.len() > before
    });
    let update = accessibility.updates.last().expect("an update");
    let ids: Vec<_> = update.nodes.iter().map(|(id, _)| *id).collect();
    assert_eq!(ids, vec![scroller]);
    assert_eq!(update.nodes[0].1.scroll_y(), Some(10.0));
    let after = engine
        .probe_document(|document| document.committed_frame().expect("a frame").commit_id())
        .expect("a live view");
    assert_eq!(after, commit, "the scroll committed no frame");
}

#[test]
fn two_views_of_one_group_are_observed_independently() {
    let group = block_on(LynxGroup::new(
        std::sync::Arc::new(NoWakeup),
        StyleThreads::Sequential,
    ))
    .expect("the group starts");
    let mut first = spec().boot_in(&group);
    let mut second = spec().boot_in(&group);
    activate(&first, true);
    let mut seen = Accessibility::default();
    seen.wait(&mut first, "for the first view", |_| true);
    assert!(sync(&second), "the group's thread is running");
    let mut unseen = Accessibility::default();
    assert_eq!(
        unseen.take(&mut second),
        0,
        "the second view is not observed"
    );

    activate(&second, true);
    let mut other = Accessibility::default();
    other.wait(&mut second, "for the second view", |_| true);
    assert!(other.updates[0].tree.is_some());
    second
        .probe_document(|document| {
            let page = document.document_element().id();
            let extra = document.create_element("view", ());
            document.set_attribute(extra, "aria-label", "Second only");
            document.append_child(page, extra);
        })
        .expect("a live view");
    other.wait(&mut second, "with the new element", |other| {
        other.has_label("Second only")
    });
    settle(&mut first);
    assert_eq!(seen.take(&mut first), 0, "the first view saw no change");
    assert!(!seen.has_label("Second only"));

    activate(&first, false);
    assert!(sync(&first), "the second view keeps the thread");
    activate(&second, false);
    assert!(!sync(&second), "the last view let go");
}

#[test]
fn active_views_of_one_group_share_one_observer_thread() {
    let group = block_on(LynxGroup::new(
        std::sync::Arc::new(NoWakeup),
        StyleThreads::Sequential,
    ))
    .expect("the group starts");
    let mut first = spec().boot_in(&group);
    let mut second = spec().boot_in(&group);
    assert_eq!(first.view.observer_spawns(), 0);
    activate(&first, true);
    activate(&second, true);
    let mut seen = Accessibility::default();
    seen.wait(&mut first, "for the first view", |_| true);
    let mut other = Accessibility::default();
    other.wait(&mut second, "for the second view", |_| true);
    assert_eq!(first.view.observer_spawns(), 1, "one thread for both views");

    activate(&first, true);
    assert!(sync(&first));
    assert_eq!(
        first.view.observer_spawns(),
        1,
        "a repeated activation spawns nothing"
    );
    assert_eq!(seen.take(&mut first), 0, "nor attaches again");

    activate(&first, false);
    assert!(sync(&first), "the second view keeps the thread");
    activate(&second, false);
    assert!(!sync(&second), "the thread ends with the last active view");

    activate(&second, true);
    let mut again = Accessibility::default();
    again.wait(&mut second, "after a later activation", |_| true);
    assert!(sync(&second));
    assert_eq!(second.view.observer_spawns(), 2, "a new thread");
}
