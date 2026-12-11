//! A check of the macOS cursor re-set on mouse moves (patch W29 in PATCHES.md, storytold/winit#13).
//!
//! It opens three windows: Main, which is made key; Second, which isn't key; and Palette, a
//! floating window over part of Main, as an application's palettes are.
//!
//! `cargo run --example cursor_reapply -- --auto` runs without the real pointer: it hands the
//! views made-up `mouseMoved:` events and reads the application's current cursor afterwards, for a
//! custom cursor, a hidden pointer, a window that isn't key, a point outside the view and a point
//! under a floating window. It then times the AppKit calls the re-set makes. It exits with 1 if a
//! check fails.
//!
//! `cargo run --example cursor_reapply` is for a check by eye: the arrow macOS shows after
//! Spotlight closes is not in screenshots. Keys: 1 arrow, 2 custom cursor (a red square),
//! 3 hidden pointer, Q quits. `--mode hidden` or `--mode custom` starts in that mode. It prints
//! the application's and the system's cursor whenever either changes.
//!
//! 1. Press 3 and move the pointer over Main: nothing shows.
//! 2. Open Spotlight (Cmd-Space) and close it with Escape, then move the pointer inside Main.
//!    Nothing should show. Without the patch the system's arrow shows, and the log says
//!    "application cursor Hidden, system cursor Arrow".
//! 3. Press 2 and do the same: the red square should come back.
//! 4. Click Second, then move over Main: the arrow shows, because Main isn't key.
//! 5. Move over Palette and over Main's title bar: the arrow shows.

#[cfg(not(target_os = "macos"))]
fn main() {
    println!("This example checks a macOS-only patch.");
}

#[cfg(target_os = "macos")]
fn main() {
    mac::run();
}

#[cfg(target_os = "macos")]
mod mac {
    use std::time::{Duration, Instant};

    use objc2::rc::Retained;
    use objc2::{msg_send, msg_send_id, ClassType};
    use objc2_app_kit::{NSCursor, NSEvent, NSEventModifierFlags, NSEventType, NSView, NSWindow};
    use objc2_foundation::{MainThreadMarker, NSPoint, NSProcessInfo};
    use winit::application::ApplicationHandler;
    use winit::dpi::{LogicalPosition, LogicalSize};
    use winit::event::{ElementState, StartCause, WindowEvent};
    use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
    use winit::keyboard::Key;
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use winit::window::{CursorIcon, CustomCursor, Window, WindowId, WindowLevel};

    /// The custom cursor's hot spot, which tells it from the arrow and from winit's hidden cursor.
    const HOT: u16 = 20;

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Mode {
        Arrow,
        Custom,
        Hidden,
    }

    #[derive(Debug, PartialEq)]
    enum Kind {
        Arrow,
        Custom,
        Hidden,
        Other(String),
        None,
    }

    fn kind(cursor: Option<&NSCursor>, arrow: &Shape) -> Kind {
        let Some(cursor) = cursor else { return Kind::None };
        let shape = Shape::of(cursor);
        if std::ptr::eq(cursor, &*NSCursor::arrowCursor()) || shape == *arrow {
            Kind::Arrow
        } else if shape.hot == (HOT as i64, HOT as i64) {
            Kind::Custom
        } else if shape.size == (16, 16) && shape.hot == (0, 0) {
            Kind::Hidden
        } else {
            Kind::Other(format!("{}x{} hot {:?}", shape.size.0, shape.size.1, shape.hot))
        }
    }

    /// A cursor's image size and hot spot, in whole points.
    #[derive(Debug, PartialEq)]
    struct Shape {
        size: (i64, i64),
        hot: (i64, i64),
    }

    impl Shape {
        fn of(cursor: &NSCursor) -> Self {
            let size = unsafe { cursor.image().size() };
            let hot = unsafe { cursor.hotSpot() };
            Self {
                size: (size.width.round() as i64, size.height.round() as i64),
                hot: (hot.x.round() as i64, hot.y.round() as i64),
            }
        }
    }

    fn current() -> Retained<NSCursor> {
        unsafe { NSCursor::currentCursor() }
    }

    /// The cursor the system shows, whichever application set it.
    fn system() -> Option<Retained<NSCursor>> {
        unsafe { msg_send_id![NSCursor::class(), currentSystemCursor] }
    }

    fn view(window: &Window) -> &NSView {
        let RawWindowHandle::AppKit(handle) = window.window_handle().unwrap().as_raw() else {
            panic!("not an AppKit window");
        };
        unsafe { handle.ns_view.cast::<NSView>().as_ref() }
    }

    fn ns_window(window: &Window) -> Retained<NSWindow> {
        view(window).window().expect("the view is in a window")
    }

    /// Hands `window`'s view a `mouseMoved:` at `at`, in the window's coordinates. The real pointer
    /// stays where it is.
    fn move_to(window: &Window, at: NSPoint) {
        let ns_window = ns_window(window);
        let event = unsafe {
            NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
                NSEventType::MouseMoved,
                at,
                NSEventModifierFlags(0),
                NSProcessInfo::processInfo().systemUptime(),
                ns_window.windowNumber(),
                None,
                0,
                0,
                0.0,
            )
        }
        .expect("a mouse event");
        let _: () = unsafe { msg_send![view(window), mouseMoved: &*event] };
    }

    /// The middle of `window`'s view, in the window's coordinates.
    fn middle(window: &Window) -> NSPoint {
        let view = view(window);
        let bounds = view.bounds();
        let mid = NSPoint::new(
            bounds.origin.x + bounds.size.width / 2.0,
            bounds.origin.y + bounds.size.height / 2.0,
        );
        unsafe { view.convertPoint_toView(mid, None) }
    }

    struct App {
        auto: bool,
        mode: Mode,
        custom: Option<CustomCursor>,
        /// The main window, which is made key.
        main: Option<Window>,
        /// A second window, which isn't key.
        other: Option<Window>,
        /// A floating window over part of the main one, as an application's palettes are.
        palette: Option<Window>,
        arrow: Shape,
        focused_at: Option<Instant>,
        seen: Option<(WindowId, Kind, Kind)>,
        failures: usize,
    }

    impl App {
        fn set_mode(&mut self, mode: Mode) {
            self.mode = mode;
            for window in [&self.main, &self.other].into_iter().flatten() {
                match (mode, &self.custom) {
                    (Mode::Custom, Some(custom)) => window.set_cursor(custom.clone()),
                    _ => window.set_cursor(CursorIcon::Default),
                }
                window.set_cursor_visible(mode != Mode::Hidden);
            }
            if let Some(main) = &self.main {
                main.set_title(match mode {
                    Mode::Arrow => "Main (key): arrow",
                    Mode::Custom => "Main (key): custom cursor, a red square",
                    Mode::Hidden => "Main (key): hidden pointer, nothing shows over this window",
                });
            }
        }

        fn name(&self, id: WindowId) -> &'static str {
            let is = |w: &Option<Window>| w.as_ref().is_some_and(|w| w.id() == id);
            if is(&self.main) {
                "main"
            } else if is(&self.other) {
                "second"
            } else {
                "palette"
            }
        }

        fn expect(&mut self, what: &str, want: Kind) {
            let got = kind(Some(&current()), &self.arrow);
            let ok = got == want;
            self.failures += usize::from(!ok);
            println!(
                "{} {what}: the cursor is {got:?}{}",
                if ok { "PASS" } else { "FAIL" },
                if ok { String::new() } else { format!(", expected {want:?}") }
            );
        }

        /// Sets the arrow, as macOS does after Spotlight, then moves over `window` at `at`.
        fn arrow_then_move(&self, window: &Window, at: NSPoint) {
            // Longer than the least time between two re-sets.
            std::thread::sleep(Duration::from_millis(130));
            unsafe { NSCursor::arrowCursor().set() };
            assert_eq!(kind(Some(&current()), &self.arrow), Kind::Arrow);
            move_to(window, at);
        }

        fn checks(&mut self) {
            let (mut main, mut other, palette) = (
                self.main.take().unwrap(),
                self.other.take().unwrap(),
                self.palette.take().unwrap(),
            );
            let main_window = ns_window(&main);
            println!("main window is key: {}", main_window.isKeyWindow());
            println!("second window is key: {}", ns_window(&other).isKeyWindow());
            let pointer = unsafe { NSEvent::mouseLocation() };
            for (name, w) in [("main", &main), ("second", &other), ("palette", &palette)] {
                let f = ns_window(w).frame();
                let inside = pointer.x >= f.origin.x
                    && pointer.x < f.origin.x + f.size.width
                    && pointer.y >= f.origin.y
                    && pointer.y < f.origin.y + f.size.height;
                if inside {
                    println!("NOTE the real pointer is over the {name} window");
                }
            }
            // A point of the main window that the palette covers, and one in its title bar.
            let pf = ns_window(&palette).frame();
            let under_palette = main_window.convertPointFromScreen(NSPoint::new(
                pf.origin.x + pf.size.width / 2.0,
                pf.origin.y + pf.size.height / 4.0,
            ));
            let title_bar = NSPoint::new(120.0, main_window.frame().size.height - 8.0);

            for mode in [Mode::Custom, Mode::Hidden] {
                self.main = Some(main);
                self.other = Some(other);
                self.set_mode(mode);
                let (m, o) = (self.main.take().unwrap(), self.other.take().unwrap());
                let want = if mode == Mode::Custom { Kind::Custom } else { Kind::Hidden };
                println!("-- {mode:?}");
                self.arrow_then_move(&m, middle(&m));
                self.expect("key window, a move over the view", want);
                self.arrow_then_move(&m, title_bar);
                self.expect("key window, a move over its title bar", Kind::Arrow);
                self.arrow_then_move(&m, under_palette);
                self.expect("key window, a move under the floating window", Kind::Arrow);
                self.arrow_then_move(&o, middle(&o));
                self.expect("window that isn't key, a move over the view", Kind::Arrow);
                (main, other) = (m, o);
            }
            println!("-- shown again after hidden, back to the arrow");
            self.main = Some(main);
            self.other = Some(other);
            self.set_mode(Mode::Arrow);
            let (main, other) = (self.main.take().unwrap(), self.other.take().unwrap());
            std::thread::sleep(Duration::from_millis(130));
            unsafe { NSCursor::IBeamCursor().set() };
            move_to(&main, middle(&main));
            self.expect("key window, a move over the view", Kind::Arrow);

            self.timings(&main, &other, title_bar);
            println!("{} failed", self.failures);
        }

        fn timings(&mut self, main: &Window, other: &Window, title_bar: NSPoint) {
            const N: u32 = 20_000;
            fn time(what: &str, n: u32, mut f: impl FnMut()) {
                let start = Instant::now();
                for _ in 0..n {
                    f();
                }
                let each = start.elapsed().as_secs_f64() * 1e6 / f64::from(n);
                println!("{each:9.3} µs  {what}");
            }
            println!("-- cost of one call, mean of {N}");
            let window = ns_window(main);
            let at = middle(main);
            let mtm = MainThreadMarker::new().unwrap();
            time("isKeyWindow", N, || {
                std::hint::black_box(window.isKeyWindow());
            });
            time("convertPointToScreen", N, || {
                std::hint::black_box(unsafe { window.convertPointToScreen(at) });
            });
            let on_screen = unsafe { window.convertPointToScreen(at) };
            time("windowNumberAtPoint:belowWindowWithWindowNumber:", N, || {
                std::hint::black_box(unsafe {
                    NSWindow::windowNumberAtPoint_belowWindowWithWindowNumber(on_screen, 0, mtm)
                });
            });
            time("view bounds and convertPoint:fromView:", N, || {
                let v = view(main);
                std::hint::black_box((v.convertPoint_fromView(at, None), v.bounds()));
            });
            time("NSCursor.currentCursor", N, || {
                std::hint::black_box(current());
            });
            time("NSCursor.currentSystemCursor", 2_000, || {
                std::hint::black_box(system());
            });
            // winit's own cursor objects: what a move over the view leaves as the current cursor.
            for mode in [Mode::Custom, Mode::Hidden] {
                self.main = None;
                match (mode, &self.custom) {
                    (Mode::Custom, Some(custom)) => main.set_cursor(custom.clone()),
                    _ => main.set_cursor(CursorIcon::Default),
                }
                main.set_cursor_visible(mode != Mode::Hidden);
                move_to(main, at);
                let cursor = current();
                let arrow = NSCursor::arrowCursor();
                if kind(Some(&cursor), &self.arrow) == Kind::Arrow {
                    println!(
                        "          (the move didn't set the cursor: NSCursor.set is timed on the \
                         arrow)"
                    );
                }
                time(
                    &format!("NSCursor.set, {mode:?}, already the current cursor"),
                    N,
                    || unsafe { cursor.set() },
                );
                time(
                    &format!("NSCursor.set, {mode:?}, after the arrow (both sets together)"),
                    N / 2,
                    || unsafe {
                        arrow.set();
                        cursor.set();
                    },
                );
                time(&format!("mouseMoved: whole, {mode:?}, key window over the view"), N, || {
                    move_to(main, at)
                });
                time(&format!("mouseMoved: whole, {mode:?}, key window title bar"), N, || {
                    move_to(main, title_bar)
                });
                time(&format!("mouseMoved: whole, {mode:?}, window that isn't key"), N, || {
                    move_to(other, middle(other))
                });
            }
        }

        fn report(&mut self, id: WindowId) {
            let now =
                (id, kind(Some(&current()), &self.arrow), kind(system().as_deref(), &self.arrow));
            if self.seen.as_ref() != Some(&now) {
                let note = if now.1 == now.2 { "" } else { "   <-- they differ" };
                println!(
                    "over {:8} mode {:?}: application cursor {:?}, system cursor {:?}{note}",
                    self.name(id),
                    self.mode,
                    now.1,
                    now.2
                );
                self.seen = Some(now);
            }
        }
    }

    impl ApplicationHandler for App {
        fn resumed(&mut self, event_loop: &ActiveEventLoop) {
            if self.main.is_some() {
                return;
            }
            // A red square with a white middle, 40 points wide, hot spot in its middle.
            let side = usize::from(HOT) * 2;
            let mut rgba = Vec::with_capacity(side * side * 4);
            for y in 0..side {
                for x in 0..side {
                    let mid = (16..24).contains(&x) && (16..24).contains(&y);
                    rgba.extend_from_slice(if mid {
                        &[255, 255, 255, 255]
                    } else {
                        &[220, 30, 30, 255]
                    });
                }
            }
            let source = CustomCursor::from_rgba(rgba, HOT * 2, HOT * 2, HOT, HOT).unwrap();
            self.custom = Some(event_loop.create_custom_cursor(source));

            // The windows go on the half of the screen the real pointer is not on.
            let pointer = unsafe { NSEvent::mouseLocation() };
            let screen =
                event_loop.primary_monitor().map(|m| m.size().to_logical::<f64>(m.scale_factor()));
            let width = screen.map_or(1440.0, |s| s.width);
            let x = if pointer.x < width / 2.0 { width / 2.0 + 60.0 } else { 60.0 };
            let make = |title: &str, dx: f64, y: f64, w: f64, h: f64, level: WindowLevel| {
                let attributes = Window::default_attributes()
                    .with_title(title)
                    .with_position(LogicalPosition::new(x + dx, y))
                    .with_inner_size(LogicalSize::new(w, h))
                    .with_window_level(level);
                event_loop.create_window(attributes).unwrap()
            };
            self.other =
                Some(make("Second (not key)", 0.0, 470.0, 420.0, 180.0, WindowLevel::Normal));
            self.palette =
                Some(make("Palette", 250.0, 230.0, 150.0, 110.0, WindowLevel::AlwaysOnTop));
            let main = make("Main (key)", 0.0, 90.0, 420.0, 300.0, WindowLevel::Normal);
            main.focus_window();
            self.main = Some(main);
            self.set_mode(self.mode);
            if !self.auto {
                println!("mode {:?}", self.mode);
                println!(
                    "Keys, with the main window key: 1 arrow, 2 custom cursor, 3 hidden pointer, \
                     Q quits."
                );
                println!(
                    "The Palette window always shows the arrow. Click the main window to make it \
                     key."
                );
            }
        }

        fn new_events(&mut self, event_loop: &ActiveEventLoop, _cause: StartCause) {
            // Automatic run: half a second after the main window became key, check and quit.
            if self.auto
                && self.focused_at.is_some_and(|t| t.elapsed() >= Duration::from_millis(500))
            {
                self.focused_at = None;
                self.checks();
                event_loop.exit();
            }
        }

        fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
            match event {
                WindowEvent::CloseRequested => event_loop.exit(),
                WindowEvent::Focused(true) if self.auto && self.name(id) == "main" => {
                    self.focused_at = Some(Instant::now());
                    event_loop.set_control_flow(ControlFlow::WaitUntil(
                        Instant::now() + Duration::from_millis(600),
                    ));
                },
                WindowEvent::Focused(focused) if !self.auto => {
                    println!(
                        "{} window {}",
                        self.name(id),
                        if focused { "became key" } else { "is no longer key" }
                    );
                },
                WindowEvent::CursorMoved { .. } if !self.auto => self.report(id),
                WindowEvent::KeyboardInput { event, .. }
                    if !self.auto && event.state == ElementState::Pressed =>
                {
                    println!("key {:?} in the {} window", event.logical_key, self.name(id));
                    match event.logical_key.as_ref() {
                        Key::Character("1") => self.set_mode(Mode::Arrow),
                        Key::Character("2") => self.set_mode(Mode::Custom),
                        Key::Character("3") => self.set_mode(Mode::Hidden),
                        Key::Character("q") => event_loop.exit(),
                        _ => return,
                    }
                    println!("mode {:?}", self.mode);
                },
                _ => {},
            }
        }
    }

    pub fn run() {
        let auto = std::env::args().any(|a| a == "--auto");
        let event_loop = EventLoop::new().unwrap();
        let arrow = Shape::of(&NSCursor::arrowCursor());
        let mut app = App {
            auto,
            // `--mode hidden` or `--mode custom` starts in that mode, without the keys.
            mode: match std::env::args().skip_while(|a| a != "--mode").nth(1).as_deref() {
                Some("hidden") => Mode::Hidden,
                Some("custom") => Mode::Custom,
                _ => Mode::Arrow,
            },
            custom: None,
            main: None,
            other: None,
            palette: None,
            arrow,
            focused_at: None,
            seen: None,
            failures: 0,
        };
        event_loop.run_app(&mut app).unwrap();
        if app.failures > 0 {
            std::process::exit(1);
        }
    }
}
