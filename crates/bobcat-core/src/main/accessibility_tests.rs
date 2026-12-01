//! The accessibility tree through a real view: the active flag,
//! [`EngineEvent::AccessibilityUpdate`] after an entry's commit, the Lynx
//! attribute mapping and the actions of
//! [`LynxView::accessibility_action`](crate::LynxView::accessibility_action).
//! Every update is applied to an `accesskit_consumer::Tree`, so an update
//! that does not fit the tree before it fails the test.

use std::time::{Duration, Instant};

use accesskit_consumer::{NodeRef, Tree, TreeChangeHandler};
use terminus::link::accesskit::{Action, ActionRequest, NodeId, Role, TreeId, TreeUpdate};

use crate::EngineEvent;
use crate::test_support::{TestEngine, TestViewSpec, wait_for_boot};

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
    __SetAttribute(row, 'accessibility-label', 'Tapped');
  }, {});
  text(page, 'Outside');
  const wifi = __CreateView(0);
  __SetAttribute(wifi, 'accessibility-label', 'Wi-Fi');
  __SetAttribute(wifi, 'accessibility-status', 'On');
  __AppendElement(page, wifi);
  const picture = __CreateImage(0);
  __SetInlineStyles(picture, 'width:10px;height:10px');
  __AppendElement(page, picture);
  const send = __CreateView(0);
  __SetAttribute(send, 'accessibility-traits', 'button');
  text(send, 'Send');
  __AppendElement(page, send);
  const quiet = __CreateView(0);
  __SetAttribute(quiet, 'accessibility-element', 'false');
  __SetAttribute(quiet, 'accessibility-label', 'Quiet');
  __AppendElement(page, quiet);
  const title = __CreateView(0);
  __SetAttribute(title, 'accessibility-heading', 'true');
  __SetAttribute(title, 'accessibility-label', 'Title');
  __AppendElement(page, title);
  const caption = __CreateView(0);
  __SetAttribute(caption, 'accessibility-traits', 'text');
  __SetAttribute(caption, 'accessibility-label', 'Caption');
  __AppendElement(page, caption);
  const dial = __CreateView(0);
  __SetAttribute(dial, 'accessibility-traits', 'adjustable,selected');
  __SetAttribute(dial, 'accessibility-label', 'Volume');
  __SetAttribute(dial, 'accessibility-value', '40%');
  __SetAttribute(dial, 'accessibility-role-description', 'dial');
  __AppendElement(page, dial);
  const gone = __CreateView(0);
  __SetAttribute(gone, 'accessibility-elements-hidden', 'true');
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
  globalThis.held = [page, row, wifi, picture, send, quiet, title, caption, dial, gone, scroller, field];
  __FlushElementTree();
};
globalThis.updatePage = function () {
  __SetAttribute(globalThis.held[2], 'accessibility-label', 'Reloaded');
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
            self.take(engine);
            if self.tree.is_some() && until(self) {
                return;
            }
            assert!(Instant::now() < deadline, "no update {what}");
            std::thread::yield_now();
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

fn settle(engine: &mut TestEngine) {
    engine.probe_document(|_| ()).expect("a live view");
}

fn activated() -> (TestEngine, Accessibility) {
    let mut engine = spec().boot();
    engine
        .view
        .set_accessibility_active(true)
        .expect("a live view takes the flag");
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
fn lynx_attributes_map_onto_the_tree() {
    let (_engine, accessibility) = activated();
    let wifi = accessibility.by_label("On, Wi-Fi");
    assert_eq!(wifi.role(), Role::Group);

    let image = accessibility
        .find(|node| node.role() == Role::Image)
        .expect("an image without a label is exposed");
    assert!(image.data().label().is_none());

    let send = accessibility
        .find(|node| node.role() == Role::Button)
        .expect("the traits button");
    assert_eq!(send.label().as_deref(), Some("Send"));
    assert!(send.children().all(|child| child.data().is_hidden()));
    assert!(accessibility.by_value("Send").is_hidden());

    assert!(!accessibility.has_label("Quiet"));

    assert_eq!(accessibility.by_label("Title").role(), Role::Heading);

    let caption = accessibility.by_label("Caption");
    assert_eq!(caption.role(), Role::Label);
    assert_eq!(caption.data().value(), Some("Caption"));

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
fn scroll_into_view_moves_only_the_scroller() {
    let (mut engine, mut accessibility) = activated();
    let scroller = accessibility
        .find(|node| node.role() == Role::ScrollView)
        .expect("the scroll-view");
    assert_eq!(scroller.data().scroll_y(), Some(0.0));
    let scroller = scroller.locate().0;
    let target = accessibility.by_value("Item 3").locate().0;

    let before = accessibility.updates.len();
    request(&engine, Action::ScrollIntoView, target);
    accessibility.wait(&mut engine, "after the scroll", |accessibility| {
        accessibility.updates.len() > before
    });
    assert_eq!(accessibility.updates.len(), before + 1);
    let update = accessibility.updates.last().expect("an update");
    let ids: Vec<_> = update.nodes.iter().map(|(id, _)| *id).collect();
    assert_eq!(ids, vec![scroller]);
    assert!(
        update.nodes[0]
            .1
            .scroll_y()
            .is_some_and(|offset| offset > 0.0)
    );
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
        accessibility.has_label("On, Wi-Fi")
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
        accessibility.has_label("On, Reloaded")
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
            document.set_attribute(extra, "accessibility-label", "Late");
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
