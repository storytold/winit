//! The focused window is told the keyboard layout, without a key press.
//!
//! It needs `setxkbmap` and an X server, best one of its own because it changes the keyboard layout
//! while it runs:
//! `xvfb-run -a cargo test --test x11_keyboard_layout -- --ignored`.
#![cfg(x11_platform)]

use std::process::Command;
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::keyboard::{Key, KeyCode};
use winit::platform::pump_events::EventLoopExtPumpEvents;
use winit::platform::x11::EventLoopBuilderExtX11;
use winit::window::{Window, WindowId};
use x11rb::connection::Connection;
use x11rb::protocol::xkb::{ConnectionExt as _, Group, ID};
use x11rb::protocol::xproto::{
    self, ConnectionExt as _, EventMask, InputFocus, KeyButMask, KeyPressEvent, MapState, ModMask,
};
use x11rb::rust_connection::RustConnection;
use x11rb::CURRENT_TIME;

#[derive(Debug, PartialEq)]
enum Seen {
    Focused,
    /// What the key right of L types on the layout.
    Layout(String),
    Pressed,
}

#[derive(Default)]
struct App {
    windows: Vec<Window>,
    seen: Vec<(WindowId, Seen)>,
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        self.windows = [(); 2]
            .map(|()| event_loop.create_window(Window::default_attributes()).unwrap())
            .into();
    }

    fn window_event(&mut self, _: &ActiveEventLoop, window: WindowId, event: WindowEvent) {
        let seen = match event {
            WindowEvent::Focused(true) => Seen::Focused,
            WindowEvent::KeyboardLayoutChanged(layout) => {
                match layout.key(KeyCode::Semicolon, false) {
                    Some(Key::Character(text)) => Seen::Layout(text.to_string()),
                    other => panic!("{other:?}"),
                }
            },
            WindowEvent::KeyboardInput { event, .. } if event.state.is_pressed() => Seen::Pressed,
            _ => return,
        };
        self.seen.push((window, seen));
    }
}

struct Fixture {
    event_loop: EventLoop<()>,
    app: App,
    connection: RustConnection,
}

impl Fixture {
    fn pump_until(&mut self, what: &str, mut done: impl FnMut(&App, &RustConnection) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done(&self.app, &self.connection) {
            assert!(Instant::now() < deadline, "waited too long for {what}: {:?}", self.app.seen);
            self.event_loop.pump_app_events(Some(Duration::from_millis(10)), &mut self.app);
        }
    }

    fn xid(&self, window: usize) -> xproto::Window {
        u64::from(self.app.windows[window].id()) as xproto::Window
    }

    fn focus(&self, window: xproto::Window) {
        self.connection.set_input_focus(InputFocus::PARENT, window, CURRENT_TIME).unwrap();
        self.connection.flush().unwrap();
    }

    /// Switches to one of the layouts that `setxkbmap` set.
    fn lock_group(&self, group: Group) {
        let none = ModMask::default();
        self.connection
            .xkb_latch_lock_state(ID::USE_CORE_KBD.into(), none, none, true, group, none, false, 0)
            .unwrap();
        self.connection.flush().unwrap();
    }

    /// Checks that `window` is told exactly `expected`. A key press sent to it after the change
    /// marks the end; its state has no modifiers and the first layout.
    fn expect(&mut self, window: usize, expected: &[Seen], what: &str) {
        // The server has handled the changes before this reply, so their events come first.
        self.connection.get_input_focus().unwrap().reply().unwrap();
        self.pump_until(what, |app, _| app.seen.len() >= expected.len());

        let [event, root] = [self.xid(window), self.connection.setup().roots[0].root];
        let press = KeyPressEvent {
            response_type: xproto::KEY_PRESS_EVENT,
            detail: 24,
            sequence: 0,
            time: CURRENT_TIME,
            root,
            event,
            child: x11rb::NONE,
            root_x: 0,
            root_y: 0,
            event_x: 0,
            event_y: 0,
            state: KeyButMask::default(),
            same_screen: true,
        };
        self.connection.send_event(false, event, EventMask::KEY_PRESS, press).unwrap();
        self.connection.flush().unwrap();
        self.pump_until(what, |app, _| app.seen.iter().any(|(_, seen)| *seen == Seen::Pressed));

        let id = self.app.windows[window].id();
        let seen = std::mem::take(&mut self.app.seen);
        assert!(seen.iter().all(|(window, _)| *window == id), "{what}: {seen:?}");
        let seen: Vec<_> = seen.into_iter().map(|(_, seen)| seen).collect();
        assert_eq!(seen[..seen.len() - 1], *expected, "{what}");
    }
}

fn setxkbmap(args: &[&str]) -> String {
    let output = Command::new("setxkbmap").args(args).output().expect("setxkbmap isn't installed");
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap()
}

/// Puts the X server's layouts back when the test ends.
struct RestoreLayouts {
    layouts: String,
    variants: String,
}

impl RestoreLayouts {
    fn new() -> Self {
        let query = setxkbmap(&["-query"]);
        let value = |name: &str| {
            let value = query.lines().find_map(|line| line.strip_prefix(name));
            value.unwrap_or_default().trim().to_owned()
        };
        Self { layouts: value("layout:"), variants: value("variant:") }
    }
}

impl Drop for RestoreLayouts {
    fn drop(&mut self) {
        let args = ["-layout", &self.layouts, "-variant", &self.variants];
        let _ = Command::new("setxkbmap").args(args).status();
    }
}

#[test]
#[ignore = "needs an X server"]
fn the_focused_window_is_told_the_layout() {
    let layout = |text: &str| Seen::Layout(text.into());

    // Without a connection, the server would forget the layouts when `setxkbmap` exits.
    let (connection, _) = RustConnection::connect(None).unwrap();
    let _restore = RestoreLayouts::new();
    setxkbmap(&["-layout", "us,de,ru", "-variant", ""]);
    connection.xkb_use_extension(1, 0).unwrap().reply().unwrap();
    let event_loop = EventLoop::builder().with_x11().with_any_thread(true).build().unwrap();
    let mut test = Fixture { event_loop, app: App::default(), connection };
    test.pump_until("the windows", |app, _| !app.windows.is_empty());
    let windows = [test.xid(0), test.xid(1)];
    test.pump_until("the windows to be mapped", |_, connection| {
        windows.iter().all(|window| {
            let attributes = connection.get_window_attributes(*window).unwrap().reply().unwrap();
            attributes.map_state == MapState::VIEWABLE
        })
    });

    test.lock_group(Group::M2);
    test.focus(windows[0]);
    test.expect(0, &[Seen::Focused, layout("ö")], "the focus");

    test.lock_group(Group::M3);
    test.expect(0, &[layout("ж")], "a switch");

    test.lock_group(Group::M3);
    test.expect(0, &[], "a switch to the same layout");

    test.focus(windows[1]);
    test.expect(1, &[Seen::Focused, layout("ж")], "another window with the same layout");

    test.focus(x11rb::NONE);
    test.lock_group(Group::M1);
    test.focus(windows[1]);
    test.expect(1, &[Seen::Focused, layout(";")], "a switch without the focus");

    setxkbmap(&["-layout", "fr"]);
    test.expect(1, &[layout("m")], "other layouts");
}
