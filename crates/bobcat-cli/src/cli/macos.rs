//! The macOS windowed embedder.
//!
//! Because this is the thread that built both halves, the frames are drawn
//! here, and every turn ends in [`MacApplication::about_to_wait`]. The view
//! services its host's resources first, so the image and module requests of
//! a commit reach the fetcher before that commit is drawn: a page whose first
//! contentful frame needs pictures starts decoding them before its first
//! draw. The painter then draws the frame it owes, and the view is serviced
//! once more for what the draw reported, a present's paint and pipeline
//! entries. A fatal event from the first service still lets the painter
//! draw, so the frame a view committed before it reaches the screen on the
//! turn that reports it.
//!
//! The turn ends there and nowhere else. A frame asks `bobcat-main` for the
//! commit behind the next one, and `bobcat-main` answers through this very
//! [`ProxyWakeup`] — so drawing from inside an event relay would post into
//! the channel winit is still draining, and the run loop would never return
//! to `AppKit`. Winit's `RedrawRequested` is not relayed either.
//!
//! The loop always waits, and what wakes it for a frame is this window's own
//! display, only while a frame is owed. A realm timer is not this loop's to
//! wait out — the engine waits its own out and wakes this thread. The engine
//! names no interval for a frame either: an animation runs at the rate the
//! display actually scans out, and a swap chain that had no image to give is
//! asked again one refresh later rather than on a guess. A window `CoreVideo`
//! gives no display link still owes its frames, and a held image commit is
//! posted only from a vsync, so while a frame is owed that loop wakes itself
//! once per refresh period of the window's monitor and calls vsync there.
//!
//! A screenshot waits, as the headless one does, until the painter awaits no
//! picture and no held commit, ten seconds at most, and the console commands
//! after it wait behind it (a `quit` drops no shot); that queue reaches the
//! application through a trait, so its tests need no window.
//!
//! Accessibility: an `accesskit_winit` adapter, created while the window is
//! still hidden, hands the view's tree to `AppKit`. An initial tree request
//! turns the view's accessibility off and on, which makes the next relevant
//! update a full tree.
//!
//! A measured run's window floats above other applications' windows. Its
//! first frame is presented only once the window is on screen, and macOS may
//! decline to activate a process started from a script while someone uses
//! another application, which leaves a normal window behind theirs.
//!
//! `bobcat` builds the resource system, the group, the view and the painter
//! in the turn that shows the window ([`MacApplication::start_view`]). A
//! measured run has read its input and opened the resource system before the
//! event loop runs, and starts the same code only once macOS reports the
//! window visible: what it times is the page, not the window server. A
//! locked screen shows no window, so that wait has a limit.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bobcat_core::accesskit::{ActionRequest, TreeId, TreeUpdate};
use bobcat_core::editing::{Command as EditCommand, TextInputState};
use bobcat_core::input::{InputEvent, KeyPhase, Modifiers, Point2D, PointerKind, PointerPhase};
use bobcat_core::performance::EntryTypes;
use bobcat_core::{
    DeviceSize, DrawTarget, EngineEvent, EventRequester, LynxView, Painter, ScreenMetrics,
};
use bobcat_resources::ViewResources;
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalPosition, LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{
    ElementState, KeyEvent, MouseButton, MouseScrollDelta, Touch, TouchPhase, WindowEvent,
};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::ModifiersState;
use winit::monitor::MonitorHandle;
use winit::platform::macos::MonitorHandleExtMacOS;
use winit::window::{Window, WindowId, WindowLevel};

use crate::cli::accessibility::{AccessibilityTree, PlatformAdapter};
use crate::cli::args::Options;
use crate::cli::command::{COMMAND_HELP, Command, Console, describe_text_input};
use crate::cli::ime::ImeBridge;
use crate::cli::measure::{self, Meter, NO_PROBE_MESSAGE};
use crate::cli::page::{self, Input, Program};
use crate::cli::screenshot::save_screenshot;
use crate::cli::vsync::{DisplayLink, TimerVsync, refresh_period};
use crate::cli::{CliError, Page};

#[derive(Debug)]
enum UserEvent {
    Command(Command),
    Pump,
    Vsync,
    Accessibility(accesskit_winit::Event),
}

impl From<accesskit_winit::Event> for UserEvent {
    fn from(event: accesskit_winit::Event) -> Self {
        Self::Accessibility(event)
    }
}

const MOUSE_POINTER_ID: u32 = u32::MAX;

const TAP_POINTER_ID: u32 = 1;

const WHEEL_LINE_CSS_PX: f32 = 40.0;

const VISIBLE_WITHIN: Duration = Duration::from_secs(10);

const PICTURES_WITHIN: Duration = Duration::from_secs(10);

#[derive(Debug, Default)]
struct ConsoleQueue {
    screenshots: VecDeque<(PathBuf, Instant)>,
    held: VecDeque<Command>,
}

#[derive(Debug)]
enum ConsoleTurn {
    Idle,
    Wait(Instant),
    Screenshot(PathBuf),
    Command(Command),
}

trait ConsoleHost {
    fn now(&self) -> Instant;

    fn exiting(&self) -> bool;

    fn awaits_pictures(&mut self) -> bool;

    fn take_screenshot(&mut self, path: &Path);

    fn run(&mut self, command: Command) -> Option<PathBuf>;
}

impl ConsoleQueue {
    fn accept(&mut self, command: Command) -> Option<Command> {
        if self.screenshots.is_empty() && self.held.is_empty() {
            return Some(command);
        }
        self.held.push_back(command);
        None
    }

    fn queue_screenshot(&mut self, path: PathBuf, deadline: Instant) {
        self.screenshots.push_back((path, deadline));
    }

    fn next(&mut self, now: Instant, awaits_pictures: impl FnOnce() -> bool) -> ConsoleTurn {
        if let Some(&(_, deadline)) = self.screenshots.front() {
            if now < deadline && awaits_pictures() {
                return ConsoleTurn::Wait(deadline);
            }
            return self
                .screenshots
                .pop_front()
                .map_or(ConsoleTurn::Idle, |(path, _)| ConsoleTurn::Screenshot(path));
        }
        self.held
            .pop_front()
            .map_or(ConsoleTurn::Idle, ConsoleTurn::Command)
    }

    fn drain_screenshots(&mut self) -> impl Iterator<Item = PathBuf> + '_ {
        let held = self.held.drain(..).filter_map(|command| {
            if let Command::Screenshot(path) = command {
                Some(path)
            } else {
                None
            }
        });
        self.screenshots.drain(..).map(|(path, _)| path).chain(held)
    }

    fn receive(&mut self, host: &mut impl ConsoleHost, command: Command) {
        if let Some(command) = self.accept(command) {
            self.run(host, command);
        }
    }

    fn run(&mut self, host: &mut impl ConsoleHost, command: Command) {
        if let Some(path) = host.run(command) {
            let deadline = host.now() + PICTURES_WITHIN;
            self.queue_screenshot(path, deadline);
        }
    }

    fn serve(&mut self, host: &mut impl ConsoleHost) -> Option<Instant> {
        while !host.exiting() {
            let now = host.now();
            match self.next(now, || host.awaits_pictures()) {
                ConsoleTurn::Idle => return None,
                ConsoleTurn::Wait(deadline) => return Some(deadline),
                ConsoleTurn::Screenshot(path) => host.take_screenshot(&path),
                ConsoleTurn::Command(command) => self.run(host, command),
            }
        }
        None
    }
}

struct HeadedConsole<'a> {
    application: &'a mut MacApplication,
    event_loop: &'a ActiveEventLoop,
}

impl ConsoleHost for HeadedConsole<'_> {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn exiting(&self) -> bool {
        self.event_loop.exiting()
    }

    fn awaits_pictures(&mut self) -> bool {
        self.application
            .painter
            .as_mut()
            .is_some_and(Painter::awaits_pictures)
    }

    fn take_screenshot(&mut self, path: &Path) {
        self.application.take_screenshot(path);
        self.application.console.prompt();
    }

    fn run(&mut self, command: Command) -> Option<PathBuf> {
        self.application.command(self.event_loop, command)
    }
}

pub(crate) fn run(start: Page, options: &Options, meter: Option<Meter>) -> Result<(), CliError> {
    let event_loop = EventLoop::<UserEvent>::with_user_event()
        .build()
        .map_err(|error| CliError::Window(error.to_string()))?;
    let proxy = event_loop.create_proxy();
    let event_requester = Arc::new(ProxyWakeup(proxy.clone()));
    let console =
        Console::start(move |command| proxy.send_event(UserEvent::Command(command)).is_ok())
            .map_err(CliError::Console)?;
    println!("bobcat: macOS window starting; enter `help` for commands");
    console.prompt();

    let pending = match start {
        Page::Decoded(program) => Pending::Decoded(program),
        Page::Read(input) => {
            let resources = page::open_resources(input.url(), wakeup(&event_requester));
            measure::report(meter.as_ref(), "caches");
            Pending::Read { input, resources }
        }
    };
    let mut application = MacApplication::new(pending, options, console, event_requester, meter);
    event_loop
        .run_app(&mut application)
        .map_err(|error| CliError::Window(error.to_string()))?;
    match application.error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

#[derive(Debug)]
struct ProxyWakeup(EventLoopProxy<UserEvent>);

impl EventRequester for ProxyWakeup {
    fn request_event(&self) {
        let _ = self.0.send_event(UserEvent::Pump);
    }
}

fn wakeup(requester: &Arc<ProxyWakeup>) -> impl Fn() + Send + Sync + 'static {
    let requester = Arc::clone(requester);
    move || requester.request_event()
}

#[derive(Debug)]
enum Pending {
    Decoded(Program),
    Read {
        input: Input,
        resources: bobcat_resources::Resources,
    },
}

struct MacApplication {
    pending: Option<Pending>,
    visible_by: Option<Instant>,
    held_adapter_events: Vec<accesskit_winit::WindowEvent>,
    input: String,
    initial_width: f32,
    initial_height: f32,
    locale: String,
    preload_scripts: Vec<String>,
    vsync: Option<DisplayLink>,
    timer_vsync: TimerVsync,
    console_queue: ConsoleQueue,
    painter: Option<Painter>,
    view: Option<LynxView<ViewResources>>,
    device: Option<DeviceSize>,
    monitor: Option<MonitorHandle>,
    event_requester: Arc<ProxyWakeup>,
    adapter: Option<PlatformAdapter>,
    window: Option<Arc<Window>>,
    console: Console,
    pointer: Option<PhysicalPosition<f64>>,
    pressed: bool,
    modifiers: ModifiersState,
    ime: ImeBridge,
    text_input: Option<TextInputState>,
    accessibility: AccessibilityTree,
    print_accessibility: bool,
    meter: Option<Meter>,
    pipeline_staged: bool,
    error: Option<CliError>,
}

impl std::fmt::Debug for MacApplication {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MacApplication")
            .field("input", &self.input)
            .field("initial_width", &self.initial_width)
            .field("initial_height", &self.initial_height)
            .field("locale", &self.locale)
            .field("preload_scripts", &self.preload_scripts)
            .field("meter", &self.meter)
            .field("has_error", &self.error.is_some())
            .finish_non_exhaustive()
    }
}

impl MacApplication {
    fn new(
        pending: Pending,
        options: &Options,
        console: Console,
        event_requester: Arc<ProxyWakeup>,
        meter: Option<Meter>,
    ) -> Self {
        Self {
            input: match &pending {
                Pending::Decoded(program) => program.input.clone(),
                Pending::Read { input, .. } => input.url().to_string(),
            },
            pending: Some(pending),
            visible_by: None,
            held_adapter_events: Vec::new(),
            initial_width: options.viewport_width,
            initial_height: options.viewport_height,
            locale: options.locale.clone(),
            preload_scripts: options.preload_scripts.clone(),
            vsync: None,
            timer_vsync: TimerVsync::default(),
            console_queue: ConsoleQueue::default(),
            painter: None,
            view: None,
            device: None,
            monitor: None,
            event_requester,
            adapter: None,
            window: None,
            console,
            pointer: None,
            pressed: false,
            modifiers: ModifiersState::empty(),
            ime: ImeBridge::default(),
            text_input: None,
            accessibility: AccessibilityTree::default(),
            print_accessibility: false,
            meter,
            pipeline_staged: false,
            error: None,
        }
    }

    fn window(&self) -> Option<&Arc<Window>> {
        self.window.as_ref()
    }

    fn open_window(&mut self, event_loop: &ActiveEventLoop) -> Result<(), CliError> {
        let level = if self.meter.is_some() {
            WindowLevel::AlwaysOnTop
        } else {
            WindowLevel::Normal
        };
        let attributes = Window::default_attributes()
            .with_title("Bobcat")
            .with_visible(false)
            .with_window_level(level)
            .with_inner_size(LogicalSize::new(
                f64::from(self.initial_width),
                f64::from(self.initial_height),
            ));
        let os = Arc::new(
            event_loop
                .create_window(attributes)
                .map_err(|error| CliError::Window(error.to_string()))?,
        );
        self.adapter = Some(PlatformAdapter::new(
            event_loop,
            &os,
            self.event_requester.0.clone(),
        ));
        os.set_visible(true);
        self.window = Some(os);
        measure::report(self.meter.as_ref(), "window");
        Ok(())
    }

    fn start_view(&mut self, event_loop: &ActiveEventLoop) -> Result<(), CliError> {
        let Some(pending) = self.pending.take() else {
            return Ok(());
        };
        let window = Arc::clone(
            self.window()
                .expect("the window is open before its view starts"),
        );
        let (program, resources) = match pending {
            Pending::Decoded(program) => {
                let resources = page::open_resources(program.url(), wakeup(&self.event_requester));
                (program, resources)
            }
            Pending::Read { input, resources } => {
                measure::report(self.meter.as_ref(), "decode-start");
                (Program::decode(input)?, resources)
            }
        };
        program.register(&resources);
        measure::report(self.meter.as_ref(), "loaded");
        let physical_size = non_empty_size(window.inner_size());
        let (css_width, css_height, scale_factor) =
            viewport_metrics(physical_size, window.scale_factor());
        let group = super::start_group(
            Arc::clone(&self.event_requester),
            &self.locale,
            &self.preload_scripts,
            &program.input,
        )?;
        measure::report(self.meter.as_ref(), "group");
        let monitor = window
            .current_monitor()
            .or_else(|| event_loop.primary_monitor())
            .ok_or_else(|| CliError::Window("no monitor reports a screen size".to_owned()))?;
        let device = device_size(&monitor);
        let sources = program.sources(screen_metrics(&monitor), device, &self.locale);
        let view = group
            .create_lynx_view(
                css_width,
                css_height,
                scale_factor,
                resources.builder(),
                Vec::new(),
                sources,
            )
            .map_err(|source| CliError::StartView {
                input: program.input.clone(),
                source,
            })?;
        if self.meter.is_some() {
            view.observe_performance(
                EntryTypes::PAINT | EntryTypes::LOAD_BUNDLE | EntryTypes::PIPELINE,
            );
        }
        measure::report(self.meter.as_ref(), "view");
        let mut painter = pollster::block_on(Painter::new(
            DrawTarget::window(Arc::clone(&window)),
            css_width,
            css_height,
            scale_factor,
        ))
        .map_err(CliError::Engine)?;
        painter.attach(&view).map_err(CliError::Engine)?;
        measure::report(self.meter.as_ref(), "painter");

        self.painter = Some(painter);
        self.view = Some(view);
        self.device = Some(device);
        self.monitor = Some(monitor);
        self.vsync = window.current_monitor().and_then(|monitor| {
            let requester = Arc::clone(&self.event_requester);
            DisplayLink::new(monitor.native_id(), move || {
                let _ = requester.0.send_event(UserEvent::Vsync);
            })
        });
        if self.vsync.is_none() {
            eprintln!(
                "bobcat: no display link for this window; frames are paced by a timer at the \
                 monitor's refresh rate"
            );
        }
        for event in std::mem::take(&mut self.held_adapter_events) {
            self.adapter_event(event);
        }
        Ok(())
    }

    fn resize(&mut self, physical_size: PhysicalSize<u32>) -> Result<(), CliError> {
        if physical_size.width == 0 || physical_size.height == 0 {
            return Ok(());
        }
        let window = self
            .window()
            .expect("resize events arrive only after window creation");
        let (css_width, css_height, scale_factor) =
            viewport_metrics(physical_size, window.scale_factor());
        let Some(painter) = self.painter.as_mut() else {
            return Ok(());
        };
        painter.resize(css_width, css_height, scale_factor)?;
        Ok(())
    }

    fn follow_monitor(&mut self) -> Result<(), CliError> {
        let Some(monitor) = self.window().and_then(|window| window.current_monitor()) else {
            return Ok(());
        };
        let device = device_size(&monitor);
        if self.monitor.as_ref() != Some(&monitor) {
            self.monitor = Some(monitor);
            if let Some(painter) = &self.painter {
                painter.refresh();
            }
        }
        let Some(view) = &self.view else {
            return Ok(());
        };
        if self.device == Some(device) {
            return Ok(());
        }
        self.device = Some(device);
        view.set_device_size(device).map_err(CliError::Engine)
    }

    fn command(&mut self, event_loop: &ActiveEventLoop, command: Command) -> Option<PathBuf> {
        match command {
            Command::Continue => {
                println!("Continuing with display vsync.");
                if let Some(painter) = &self.painter {
                    painter.refresh();
                }
            }
            Command::Pause => {
                println!("The window repaints only on new frames; nothing to pause.");
            }
            Command::Frame => {
                if let Some(painter) = &self.painter {
                    painter.refresh();
                }
                println!("Rendering one frame.");
            }
            Command::Screenshot(path) => {
                if self.painter.is_some() {
                    return Some(path);
                }
                eprintln!("bobcat: no window yet to capture");
            }
            Command::SetVsync(_) => {
                eprintln!(
                    "bobcat: `set vsync` controls the synthetic headless clock; headed mode uses \
                     the display's vsync"
                );
            }
            Command::ShowVsync => println!("Headed mode uses the display's vsync."),
            Command::Tap(x, y) => {
                for phase in [PointerPhase::Down, PointerPhase::Up] {
                    self.dispatch(InputEvent::pointer(
                        Point2D::new(x, y),
                        TAP_POINTER_ID,
                        PointerKind::Touch,
                        phase,
                    ));
                }
            }
            Command::Wheel { x, y, dx, dy } => {
                self.dispatch(InputEvent::wheel(Point2D::new(x, y), (dx, dy)));
            }
            Command::Frames(_) => {
                eprintln!(
                    "bobcat: `frames` times the headless renderer; headed mode draws on the \
                     display's vsync"
                );
            }
            Command::ShowMemory(label) => match &self.meter {
                Some(meter) => meter.report(&label),
                None => println!("{NO_PROBE_MESSAGE}"),
            },
            Command::Key { key, text } => {
                let key = Arc::<str>::from(key);
                for (phase, text) in [(KeyPhase::Down, text), (KeyPhase::Up, None)] {
                    self.dispatch(
                        InputEvent::key(phase, key.clone(), "", false, Modifiers::default())
                            .with_text(text.map(Into::into)),
                    );
                }
            }
            Command::Compose { text, selection } => {
                self.edit(EditCommand::SetComposition { text, selection });
            }
            Command::Commit(text) => self.edit(EditCommand::CommitText {
                text,
                relative_cursor: 0,
            }),
            Command::ShowTextInput => {
                println!("{}", describe_text_input(self.text_input.as_ref()));
            }
            Command::ShowAccessibility => {
                if let Some(view) = &self.view
                    && let Err(error) = self.accessibility.turn_on(view)
                {
                    eprintln!("bobcat: the view refused accessibility: {error}");
                }
                if !self.accessibility.is_ready() {
                    self.print_accessibility = true;
                    if let Some(painter) = &self.painter {
                        painter.refresh();
                    }
                    return None;
                }
                println!("{}", self.accessibility.describe());
            }
            Command::AccessibilityAction(action, target_node) => {
                self.accessibility_action(ActionRequest {
                    action,
                    target_tree: TreeId::ROOT,
                    target_node,
                    data: None,
                });
            }
            Command::Help => println!("{COMMAND_HELP}"),
            Command::Quit => event_loop.exit(),
            Command::Invalid(message) => eprintln!("bobcat: {message}"),
        }
        self.console.prompt();
        None
    }

    fn with_console<T>(
        &mut self,
        event_loop: &ActiveEventLoop,
        serve: impl FnOnce(&mut ConsoleQueue, &mut HeadedConsole<'_>) -> T,
    ) -> T {
        let mut queue = std::mem::take(&mut self.console_queue);
        let served = serve(
            &mut queue,
            &mut HeadedConsole {
                application: self,
                event_loop,
            },
        );
        self.console_queue = queue;
        served
    }

    fn take_screenshot(&mut self, path: &Path) {
        let Some(painter) = self.painter.as_mut() else {
            eprintln!("bobcat: no window to capture");
            return;
        };
        let saved = painter
            .capture()
            .map_err(CliError::Engine)
            .and_then(|shot| save_screenshot(path, shot.size, &shot.pixels));
        if let Err(error) = saved {
            eprintln!("bobcat: {error}");
        }
    }

    fn vsync_from_timer(&mut self) {
        if self.vsync.is_none()
            && self.timer_vsync.take_due(Instant::now())
            && let Some(painter) = self.painter.as_mut()
        {
            painter.vsync();
        }
    }

    fn next_timer_vsync(&mut self, owed: bool) -> Option<Instant> {
        let period = refresh_period(
            self.monitor
                .as_ref()
                .and_then(MonitorHandle::refresh_rate_millihertz),
        );
        self.timer_vsync.arm(owed, Instant::now(), period)
    }

    fn accessibility_action(&self, request: ActionRequest) {
        if let Some(view) = &self.view
            && let Err(error) = view.accessibility_action(request)
        {
            eprintln!("bobcat: the view refused the accessibility action: {error}");
        }
    }

    fn adapter_event(&mut self, event: accesskit_winit::WindowEvent) {
        let (Some(view), Some(adapter)) = (&self.view, self.adapter.as_mut()) else {
            self.held_adapter_events.push(event);
            return;
        };
        let result = match event {
            accesskit_winit::WindowEvent::InitialTreeRequested => {
                adapter.tree_requested();
                self.accessibility.restart(view)
            }
            accesskit_winit::WindowEvent::ActionRequested(request) => {
                self.accessibility_action(request);
                Ok(())
            }
            accesskit_winit::WindowEvent::AccessibilityDeactivated => {
                adapter.deactivated();
                self.accessibility.turn_off(view)
            }
        };
        if let Err(error) = result {
            eprintln!("bobcat: the view refused accessibility: {error}");
        }
    }

    fn accessibility_update(&mut self, update: TreeUpdate) {
        if let Some(adapter) = self.adapter.as_mut() {
            adapter.forward(&update);
        }
        self.accessibility.apply(update);
    }

    fn dispatch(&mut self, event: InputEvent) {
        if let Some(painter) = self.painter.as_mut() {
            painter.dispatch_input(event);
        }
    }

    fn pointer_event(&mut self, phase: PointerPhase) {
        let Some(position) = self.pointer else { return };
        if phase == PointerPhase::Move && !self.pressed {
            return;
        }
        let Some(point) = self.css_point(position) else {
            return;
        };
        self.dispatch(InputEvent::pointer(
            point,
            MOUSE_POINTER_ID,
            PointerKind::Mouse,
            phase,
        ));
    }

    fn wheel_event(&mut self, delta: MouseScrollDelta) {
        let Some(position) = self.pointer else { return };
        let Some(point) = self.css_point(position) else {
            return;
        };
        let scale = self.window().map_or(1.0, |window| window.scale_factor());
        self.dispatch(InputEvent::wheel(point, wheel_delta_css(delta, scale)));
    }

    fn key_event(&mut self, event: &KeyEvent) {
        let phase = match event.state {
            ElementState::Pressed => KeyPhase::Down,
            ElementState::Released => KeyPhase::Up,
        };
        let modifiers = Modifiers {
            alt: self.modifiers.alt_key(),
            ctrl: self.modifiers.control_key(),
            meta: self.modifiers.super_key(),
            shift: self.modifiers.shift_key(),
        };
        self.dispatch(
            InputEvent::key(
                phase,
                super::keys::key_value(&event.logical_key),
                super::keys::code_value(event.physical_key),
                event.repeat,
                modifiers,
            )
            .with_text(event.text.as_deref().map(Arc::from)),
        );
    }

    fn edit(&self, command: EditCommand) {
        if let Some(view) = &self.view
            && let Err(error) = view.edit(command)
        {
            eprintln!("bobcat: the view refused the edit: {error}");
        }
    }

    fn flush_ime(&mut self) {
        if let Some(command) = self.ime.flush() {
            self.edit(command);
        }
    }

    fn text_input_changed(&mut self, state: TextInputState) {
        let Some(window) = self.window.clone() else {
            return;
        };
        if self.text_input.as_ref().map(|last| last.host) != Some(state.host) {
            self.ime.reset();
        }
        window.set_ime_allowed(state.host.is_some());
        if state.host.is_some() {
            let area = state.composition_bounds.first().unwrap_or(&state.caret);
            window.set_ime_cursor_area(
                LogicalPosition::new(f64::from(area.origin.x), f64::from(area.origin.y)),
                LogicalSize::new(
                    f64::from(area.size.width.max(1.0)),
                    f64::from(area.size.height),
                ),
            );
        }
        self.text_input = Some(state);
    }

    fn touch_event(&mut self, touch: Touch) {
        let phase = match touch.phase {
            TouchPhase::Started => PointerPhase::Down,
            TouchPhase::Moved => PointerPhase::Move,
            TouchPhase::Ended => PointerPhase::Up,
            TouchPhase::Cancelled => PointerPhase::Cancel,
        };
        let Some(point) = self.css_point(touch.location) else {
            return;
        };
        #[allow(
            clippy::cast_possible_truncation,
            reason = "winit touch ids are per-contact counters"
        )]
        let id = touch.id as u32;
        self.dispatch(InputEvent::pointer(point, id, PointerKind::Touch, phase));
    }

    fn css_point(&self, physical: PhysicalPosition<f64>) -> Option<Point2D<f32>> {
        let scale = self.window()?.scale_factor();
        #[allow(
            clippy::cast_possible_truncation,
            reason = "window coordinates are far inside f32 range"
        )]
        Some(Point2D::new(
            (physical.x / scale) as f32,
            (physical.y / scale) as f32,
        ))
    }

    fn fail(&mut self, event_loop: &ActiveEventLoop, error: CliError) {
        if self.error.is_none() {
            self.error = Some(error);
        }
        event_loop.exit();
    }

    fn serve(&mut self, event_loop: &ActiveEventLoop) {
        let mut fatal = self.pump_view();
        if let Some(painter) = self.painter.as_mut()
            && let Err(error) = painter.pump()
        {
            fatal.get_or_insert(CliError::Engine(error));
        }
        if let Some(error) = self.pump_view() {
            fatal.get_or_insert(error);
        }
        if let Some(error) = fatal {
            self.fail(event_loop, error);
        }
    }

    fn pump_view(&mut self) -> Option<CliError> {
        let view = self.view.as_mut()?;
        let mut fatal = None;
        let mut text_input = None;
        let mut updates = Vec::new();
        for event in view.pump() {
            match event {
                event if event.is_fatal() && fatal.is_none() => {
                    fatal = Some(CliError::from_fatal_event(&self.input, event));
                }
                EngineEvent::ScriptRunError(error) => {
                    eprintln!("script failed: {error}");
                }
                EngineEvent::ListenerFailed(error) => {
                    eprintln!("event listener failed: {error}");
                }
                EngineEvent::TimerFailed(error) => {
                    eprintln!("timer callback failed: {error}");
                }
                EngineEvent::WorkerThrew { source, error } => {
                    eprintln!("[{source}] worker threw: {error}");
                }
                EngineEvent::WorkerEnded { source, error } => {
                    eprintln!("[{source}] worker ended: {error}");
                }
                EngineEvent::ScriptReported {
                    source,
                    level,
                    message,
                }
                | EngineEvent::ConsoleMessage {
                    source,
                    level,
                    message,
                } => {
                    eprintln!("[{source}] [{level}] {message}");
                }
                EngineEvent::TextInputStateChanged(state) => text_input = Some(*state),
                EngineEvent::AccessibilityUpdate(update) => updates.push(*update),
                EngineEvent::Performance(entry) => {
                    if let Some(meter) = &self.meter {
                        let origin = view.time_origin();
                        meter.report_entry(&entry, &origin, &mut self.pipeline_staged);
                    }
                }
                _ => {}
            }
        }
        for update in updates {
            self.accessibility_update(update);
        }
        if self.print_accessibility && self.accessibility.is_ready() {
            self.print_accessibility = false;
            println!("{}", self.accessibility.describe());
            self.console.prompt();
        }
        if let Some(state) = text_input {
            self.text_input_changed(state);
        }
        fatal
    }
}

impl ApplicationHandler<UserEvent> for MacApplication {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window().is_some() {
            return;
        }
        let started = self.open_window(event_loop).and_then(|()| {
            if self.meter.is_some() {
                self.visible_by = Some(Instant::now() + VISIBLE_WITHIN);
                Ok(())
            } else {
                self.start_view(event_loop)
            }
        });
        if let Err(error) = started {
            self.fail(event_loop, error);
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        if self.window().map(|window| window.id()) != Some(window_id) {
            return;
        }
        if let (Some(adapter), Some(window)) = (self.adapter.as_mut(), self.window.as_ref()) {
            adapter.process_event(window, &event);
        }
        if !matches!(event, WindowEvent::Ime(_)) {
            self.flush_ime();
        }
        let result = match event {
            WindowEvent::CloseRequested => {
                event_loop.exit();
                return;
            }
            WindowEvent::Resized(size) => self.resize(size),
            WindowEvent::ScaleFactorChanged { .. } => {
                let size = self
                    .window()
                    .expect("the event belongs to the current window")
                    .inner_size();
                self.resize(size).and_then(|()| self.follow_monitor())
            }
            WindowEvent::Moved(_) => self.follow_monitor(),
            WindowEvent::Occluded(occluded) => {
                if let Some(meter) = &self.meter {
                    meter.window_occluded(occluded);
                }
                if let Some(painter) = self.painter.as_mut() {
                    painter.set_occluded(occluded);
                }
                if !occluded && self.visible_by.take().is_some() {
                    measure::report(self.meter.as_ref(), "visible");
                    self.start_view(event_loop)
                } else {
                    Ok(())
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.pointer = Some(position);
                self.pointer_event(PointerPhase::Move);
                Ok(())
            }
            WindowEvent::CursorLeft { .. } => {
                self.pointer_event(PointerPhase::Cancel);
                self.pointer = None;
                self.pressed = false;
                Ok(())
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if button == MouseButton::Left {
                    self.pressed = state == ElementState::Pressed;
                    self.pointer_event(if self.pressed {
                        PointerPhase::Down
                    } else {
                        PointerPhase::Up
                    });
                }
                Ok(())
            }
            WindowEvent::MouseWheel { delta, .. } => {
                self.wheel_event(delta);
                Ok(())
            }
            WindowEvent::Touch(touch) => {
                self.touch_event(touch);
                Ok(())
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.modifiers = modifiers.state();
                Ok(())
            }
            WindowEvent::KeyboardInput { event, .. } => {
                self.key_event(&event);
                Ok(())
            }
            WindowEvent::Ime(event) => {
                for command in self.ime.ime(event) {
                    self.edit(command);
                }
                Ok(())
            }
            _ => Ok(()),
        };
        if let Err(error) = result {
            self.fail(event_loop, error);
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::Command(command) => {
                self.with_console(event_loop, |queue, console| {
                    queue.receive(console, command);
                });
            }
            UserEvent::Pump => {}
            UserEvent::Vsync => {
                if let Some(painter) = self.painter.as_mut() {
                    painter.vsync();
                }
            }
            UserEvent::Accessibility(event) => {
                if self.window().map(|window| window.id()) == Some(event.window_id) {
                    self.adapter_event(event.window_event);
                }
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if event_loop.exiting() {
            return;
        }
        if let Some(deadline) = self.visible_by {
            if Instant::now() < deadline {
                event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
            } else {
                self.fail(
                    event_loop,
                    CliError::Window(format!(
                        "macOS did not report the window visible within {} s of showing it, so \
                         the measured run cannot start; a locked screen shows no window",
                        VISIBLE_WITHIN.as_secs()
                    )),
                );
            }
            return;
        }
        self.flush_ime();
        self.vsync_from_timer();
        self.serve(event_loop);
        let screenshot = self.with_console(event_loop, |queue, console| queue.serve(console));
        if event_loop.exiting() {
            return;
        }
        let owed = self.painter.as_ref().is_some_and(Painter::owes_frame);
        let vsync = match self.vsync.as_mut() {
            Some(link) => {
                link.set_running(owed);
                None
            }
            None => self.next_timer_vsync(owed),
        };
        event_loop.set_control_flow(
            screenshot
                .into_iter()
                .chain(vsync)
                .min()
                .map_or(ControlFlow::Wait, ControlFlow::WaitUntil),
        );
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        for path in self.console_queue.drain_screenshots() {
            eprintln!(
                "bobcat: exiting before the screenshot to {} was taken",
                path.display()
            );
        }
    }
}

fn non_empty_size(size: PhysicalSize<u32>) -> PhysicalSize<u32> {
    PhysicalSize::new(size.width.max(1), size.height.max(1))
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "wheel deltas are far inside f32 range"
)]
fn wheel_delta_css(delta: MouseScrollDelta, scale_factor: f64) -> (f32, f32) {
    match delta {
        MouseScrollDelta::PixelDelta(pixels) => (
            -(pixels.x / scale_factor) as f32,
            -(pixels.y / scale_factor) as f32,
        ),
        MouseScrollDelta::LineDelta(x, y) => (-x * WHEEL_LINE_CSS_PX, -y * WHEEL_LINE_CSS_PX),
    }
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "stylo and layout use f32 CSS coordinates; winit's finite display scale and the \
              device texture limit are far inside f32's useful range"
)]
fn device_size(monitor: &MonitorHandle) -> DeviceSize {
    let size = monitor.size().to_logical::<f64>(monitor.scale_factor());
    DeviceSize::new(size.width as f32, size.height as f32)
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "stylo and layout use f32 CSS coordinates; winit's finite display scale and the \
              16384px target cap are far inside f32's useful range"
)]
fn screen_metrics(monitor: &MonitorHandle) -> ScreenMetrics {
    let size = monitor.size();
    ScreenMetrics {
        pixel_ratio: monitor.scale_factor() as f32,
        pixel_width: f64::from(size.width) as f32,
        pixel_height: f64::from(size.height) as f32,
    }
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "stylo and layout use f32 CSS coordinates; winit's finite display scale and the \
              device texture limit are far inside f32's useful range"
)]
fn viewport_metrics(size: PhysicalSize<u32>, scale_factor: f64) -> (f32, f32, f32) {
    (
        (f64::from(size.width) / scale_factor) as f32,
        (f64::from(size.height) / scale_factor) as f32,
        scale_factor as f32,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shot(name: &str) -> PathBuf {
        PathBuf::from(name)
    }

    #[test]
    fn a_command_with_nothing_queued_runs_at_once() {
        let mut queue = ConsoleQueue::default();
        assert!(matches!(queue.accept(Command::Quit), Some(Command::Quit)));
        assert!(matches!(
            queue.next(Instant::now(), || true),
            ConsoleTurn::Idle
        ));
    }

    #[test]
    fn commands_after_a_screenshot_run_once_it_is_taken() {
        let start = Instant::now();
        let mut queue = ConsoleQueue::default();
        queue.queue_screenshot(shot("a.png"), start + PICTURES_WITHIN);
        assert!(queue.accept(Command::Tap(1.0, 2.0)).is_none());
        assert!(queue.accept(Command::Quit).is_none());

        assert!(matches!(
            queue.next(start, || true),
            ConsoleTurn::Wait(deadline) if deadline == start + PICTURES_WITHIN
        ));
        assert!(matches!(
            queue.next(start, || false),
            ConsoleTurn::Screenshot(path) if path == shot("a.png")
        ));
        assert!(matches!(
            queue.next(start, || true),
            ConsoleTurn::Command(Command::Tap(..))
        ));
        assert!(matches!(
            queue.next(start, || true),
            ConsoleTurn::Command(Command::Quit)
        ));
        assert!(matches!(queue.next(start, || true), ConsoleTurn::Idle));
    }

    #[test]
    fn a_screenshot_is_taken_at_its_deadline_whatever_is_awaited() {
        let start = Instant::now();
        let mut queue = ConsoleQueue::default();
        queue.queue_screenshot(shot("a.png"), start + PICTURES_WITHIN);
        assert!(queue.accept(Command::Quit).is_none());
        assert!(matches!(
            queue.next(start + PICTURES_WITHIN, || true),
            ConsoleTurn::Screenshot(_)
        ));
        assert!(matches!(
            queue.next(start + PICTURES_WITHIN, || true),
            ConsoleTurn::Command(Command::Quit)
        ));
    }

    #[test]
    fn a_held_screenshot_keeps_the_commands_after_it_waiting() {
        let start = Instant::now();
        let mut queue = ConsoleQueue::default();
        queue.queue_screenshot(shot("a.png"), start + PICTURES_WITHIN);
        assert!(queue.accept(Command::Screenshot(shot("b.png"))).is_none());
        assert!(queue.accept(Command::Tap(1.0, 2.0)).is_none());
        assert!(matches!(
            queue.next(start, || false),
            ConsoleTurn::Screenshot(path) if path == shot("a.png")
        ));
        let ConsoleTurn::Command(Command::Screenshot(path)) = queue.next(start, || false) else {
            panic!("the second screenshot command runs next");
        };
        queue.queue_screenshot(path, start + PICTURES_WITHIN);
        assert!(
            matches!(queue.next(start, || true), ConsoleTurn::Wait(_)),
            "the tap waits for the second shot too"
        );
        assert!(matches!(
            queue.next(start, || false),
            ConsoleTurn::Screenshot(path) if path == shot("b.png")
        ));
        assert!(matches!(
            queue.next(start, || false),
            ConsoleTurn::Command(Command::Tap(..))
        ));
    }

    #[test]
    fn an_exit_hands_over_the_screenshots_not_taken() {
        let start = Instant::now();
        let mut queue = ConsoleQueue::default();
        queue.queue_screenshot(shot("a.png"), start + PICTURES_WITHIN);
        queue.queue_screenshot(shot("b.png"), start + PICTURES_WITHIN);
        assert!(queue.accept(Command::Screenshot(shot("c.png"))).is_none());
        assert!(queue.accept(Command::Tap(1.0, 2.0)).is_none());
        assert!(queue.accept(Command::Screenshot(shot("d.png"))).is_none());
        assert_eq!(
            queue.drain_screenshots().collect::<Vec<_>>(),
            [shot("a.png"), shot("b.png"), shot("c.png"), shot("d.png")],
            "the queued shots, then the held screenshot commands, in their order"
        );
        assert!(matches!(queue.accept(Command::Quit), Some(Command::Quit)));
    }

    struct FakeConsole {
        now: Instant,
        awaits_pictures: bool,
        exited: bool,
        done: Vec<String>,
    }

    impl FakeConsole {
        fn new() -> Self {
            Self {
                now: Instant::now(),
                awaits_pictures: false,
                exited: false,
                done: Vec::new(),
            }
        }
    }

    impl ConsoleHost for FakeConsole {
        fn now(&self) -> Instant {
            self.now
        }

        fn exiting(&self) -> bool {
            self.exited
        }

        fn awaits_pictures(&mut self) -> bool {
            self.awaits_pictures
        }

        fn take_screenshot(&mut self, path: &Path) {
            self.done.push(format!("shot {}", path.display()));
        }

        fn run(&mut self, command: Command) -> Option<PathBuf> {
            match command {
                Command::Screenshot(path) => return Some(path),
                Command::Quit => self.exited = true,
                _ => {}
            }
            self.done.push(format!("{command:?}"));
            None
        }
    }

    #[test]
    fn a_quit_after_a_screenshot_exits_once_the_shot_is_taken() {
        let mut console = FakeConsole::new();
        let mut queue = ConsoleQueue::default();
        console.awaits_pictures = true;
        queue.receive(&mut console, Command::Screenshot(shot("a.png")));
        queue.receive(&mut console, Command::Quit);
        queue.receive(&mut console, Command::Tap(1.0, 2.0));
        assert_eq!(
            queue.serve(&mut console),
            Some(console.now + PICTURES_WITHIN)
        );
        assert!(console.done.is_empty(), "the quit waits for the shot");
        assert!(!console.exited);

        console.awaits_pictures = false;
        assert_eq!(queue.serve(&mut console), None);
        assert_eq!(
            console.done,
            ["shot a.png", "Quit"],
            "the loop exits after the shot, and the tap after the quit does not run"
        );
        assert!(console.exited);
    }

    #[test]
    fn a_screenshot_command_held_behind_a_shot_waits_for_its_own_shot() {
        let mut console = FakeConsole::new();
        let mut queue = ConsoleQueue::default();
        console.awaits_pictures = true;
        queue.receive(&mut console, Command::Screenshot(shot("a.png")));
        queue.receive(&mut console, Command::Screenshot(shot("b.png")));
        queue.receive(&mut console, Command::Tap(1.0, 2.0));

        console.now += PICTURES_WITHIN;
        assert_eq!(
            queue.serve(&mut console),
            Some(console.now + PICTURES_WITHIN),
            "the first shot was taken at its deadline, and the second waits from when it ran"
        );
        assert_eq!(console.done, ["shot a.png"]);

        console.awaits_pictures = false;
        assert_eq!(queue.serve(&mut console), None);
        assert_eq!(console.done, ["shot a.png", "shot b.png", "Tap(1.0, 2.0)"]);
    }

    #[test]
    fn wheel_deltas_are_normalized_to_css_pixels() {
        assert_eq!(
            wheel_delta_css(
                MouseScrollDelta::PixelDelta(PhysicalPosition::new(20.0, -10.0)),
                2.0,
            ),
            (-10.0, 5.0)
        );
        assert_eq!(
            wheel_delta_css(MouseScrollDelta::LineDelta(2.0, -3.0), 2.0),
            (-80.0, 120.0)
        );
    }
}
