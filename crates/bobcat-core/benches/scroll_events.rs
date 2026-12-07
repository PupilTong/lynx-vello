//! One frame of scroll posts and the `scroll`/`scrollend` delivery they owe,
//! `CodSpeed`-compatible.
//!
//! Whether a container's event is queued is decided by name over the whole
//! document, not per container: once any registration of the name exists,
//! or a live element whose component observes it, every container that
//! moves queues its event. The `scroll-view` component observes `scroll`, so
//! a page of `scroll-view`s queues even with no listener anywhere; the floor
//! is therefore a page of `view`s with `overflow-y: scroll`, scroll
//! containers that no component observes. The cases vary where the one
//! listener is and which containers move.
//!
//! The realm boots once per case, outside the timed region. Every timed frame
//! moves its containers (the posts alternate between two offsets) and
//! commits, as the page's epilogue does after a post that moved a container,
//! because the delivery waits for the commit. That commit is common to every
//! case, so what a listener's placement adds is read against
//! `scroll_nobody_listens`.

use bobcat_core::bench_support::{ScriptHarness, ScrollPost};

const CONTAINERS: usize = 20;

const OFFSETS: [f32; 2] = [20.0, 40.0];

fn page_source(tag: &str, style: &str, listener: &str) -> String {
    format!(
        r"
        globalThis.renderPage = function () {{
          const page = __CreatePage('card', 0);
          __SetInlineStyles(page, {{ display: 'flex', flexDirection: 'column' }});
          const scrollers = [];
          for (let i = 0; i < {CONTAINERS}; i += 1) {{
            const scroller = __CreateElement('{tag}', 0);
            __SetInlineStyles(scroller, {{ {style} width: '100%', height: '30px', flexShrink: '0' }});
            for (let j = 0; j < 3; j += 1) {{
              const row = __CreateView(0);
              __SetInlineStyles(row, {{ width: '100%', height: '40px', flexShrink: '0' }});
              __AppendElement(scroller, row);
            }}
            __AppendElement(page, scroller);
            scrollers.push(scroller);
          }}
          globalThis.held = [page, scrollers];
          {listener}
          __FlushElementTree();
        }};
        "
    )
}

const LISTEN_SCROLL: &str = "__AddEventListener(scrollers[0], 'scroll', () => {}, {});";

const LISTEN_SCROLL_END: &str = "__AddEventListener(scrollers[0], 'scrollend', () => {}, {});";

const SCROLL_VIEW: &str = "scroll-view";

const VIEW: &str = "view";

const VIEW_STYLE: &str = "overflowY: 'scroll',";

fn setup(
    tag: &str,
    listener: &str,
    moving: std::ops::Range<usize>,
    rest: bool,
) -> (ScriptHarness, [Vec<ScrollPost>; 2]) {
    let mut harness = ScriptHarness::new();
    let style = if tag == VIEW { VIEW_STYLE } else { "" };
    harness.boot(&page_source(tag, style, listener));
    let page = harness.page();
    assert_eq!(harness.child_count(page), CONTAINERS);
    let containers: Vec<u64> = (0..CONTAINERS)
        .map(|index| harness.child(page, index).expect("a container"))
        .collect();
    let posts = OFFSETS.map(|y| {
        containers[moving.clone()]
            .iter()
            .map(|&node| ScrollPost { node, y, rest })
            .collect()
    });
    (harness, posts)
}

fn run(bencher: divan::Bencher, mut harness: ScriptHarness, posts: &[Vec<ScrollPost>; 2]) {
    let mut frame = 0usize;
    bencher.bench_local(|| {
        let posts = &posts[frame % 2];
        frame += 1;
        harness.scroll_frame(posts)
    });
}

#[divan::bench]
fn scroll_nobody_listens(bencher: divan::Bencher) {
    let (mut harness, posts) = setup(VIEW, "", 0..CONTAINERS, false);
    assert!(
        !harness.scroll_frame(&posts[1]),
        "nothing listens and no component observes: no delivery"
    );
    run(bencher, harness, &posts);
}

#[divan::bench]
fn scroll_components_observe(bencher: divan::Bencher) {
    let (mut harness, posts) = setup(SCROLL_VIEW, "", 0..CONTAINERS, false);
    assert!(
        harness.scroll_frame(&posts[1]),
        "the scroll-view component observes `scroll`: a delivery to no realm"
    );
    run(bencher, harness, &posts);
}

#[divan::bench]
fn scroll_one_listened_elsewhere(bencher: divan::Bencher) {
    let (harness, posts) = setup(SCROLL_VIEW, LISTEN_SCROLL, 1..CONTAINERS, false);
    run(bencher, harness, &posts);
}

#[divan::bench]
fn scroll_the_listened_container(bencher: divan::Bencher) {
    let (mut harness, posts) = setup(SCROLL_VIEW, LISTEN_SCROLL, 0..1, false);
    assert!(
        harness.scroll_frame(&posts[1]),
        "the listened container's `scroll` is delivered"
    );
    run(bencher, harness, &posts);
}

#[divan::bench]
fn scrollend_one_listened_elsewhere(bencher: divan::Bencher) {
    let (harness, posts) = setup(SCROLL_VIEW, LISTEN_SCROLL_END, 1..CONTAINERS, true);
    run(bencher, harness, &posts);
}
