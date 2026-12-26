//! Another X11 connection can take the pointer over from a held button, as an XDND source does.
//!
//! It needs an X server with the XTEST extension:
//! `xvfb-run -a cargo test --test x11_pointer_grab -- --ignored`.
#![cfg(x11_platform)]

use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::platform::pump_events::EventLoopExtPumpEvents;
use winit::platform::x11::{EventLoopBuilderExtX11, WindowExtX11};
use winit::window::{CursorGrabMode, Window, WindowId};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    self, ConnectionExt as _, EventMask, GrabMode, GrabStatus, MapState,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;
use x11rb::CURRENT_TIME;

#[derive(Default)]
struct App {
    window: Option<Window>,
    other: Option<Window>,
    buttons: Vec<(MouseButton, ElementState)>,
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        // Side by side, so neither covers the other.
        let create = |x| {
            let attributes = Window::default_attributes()
                .with_inner_size(PhysicalSize::new(200, 200))
                .with_position(PhysicalPosition::new(x, 0));
            Some(event_loop.create_window(attributes).unwrap())
        };
        self.window = create(0);
        self.other = create(300);
    }

    fn window_event(&mut self, _: &ActiveEventLoop, window: WindowId, event: WindowEvent) {
        if let WindowEvent::MouseInput { state, button, .. } = event {
            assert_eq!(Some(window), self.window.as_ref().map(Window::id));
            self.buttons.push((button, state));
        }
    }
}

fn grab(connection: &RustConnection, root: xproto::Window) -> GrabStatus {
    connection
        .grab_pointer(
            false,
            root,
            EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
            x11rb::NONE,
            x11rb::NONE,
            CURRENT_TIME,
        )
        .unwrap()
        .reply()
        .unwrap()
        .status
}

/// Runs the event loop until `done`, failing after ten seconds.
fn pump_until(
    event_loop: &mut EventLoop<()>,
    app: &mut App,
    what: &str,
    mut done: impl FnMut(&App) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done(app) {
        assert!(Instant::now() < deadline, "waited too long for {what}");
        event_loop.pump_app_events(Some(Duration::from_millis(10)), app);
    }
}

#[test]
#[ignore = "needs an X server"]
fn another_connection_can_grab_the_pointer_from_a_held_button() {
    let mut event_loop = EventLoop::builder().with_x11().with_any_thread(true).build().unwrap();
    let mut app = App::default();
    pump_until(&mut event_loop, &mut app, "the window", |app| app.window.is_some());
    let window = app.window.as_ref().unwrap();
    let other = app.other.as_ref().unwrap();
    let [xid, other_xid] = [window, other].map(|window| u64::from(window.id()) as xproto::Window);

    let (connection, screen) = RustConnection::connect(None).unwrap();
    let root = connection.setup().roots[screen].root;
    pump_until(&mut event_loop, &mut app, "the windows to be mapped", |_| {
        [xid, other_xid].iter().all(|window| {
            let attributes = connection.get_window_attributes(*window).unwrap().reply().unwrap();
            attributes.map_state == MapState::VIEWABLE
        })
    });

    connection.warp_pointer(x11rb::NONE, xid, 0, 0, 0, 0, 20, 20).unwrap();
    connection.xtest_fake_input(xproto::BUTTON_PRESS_EVENT, 1, 0, root, 0, 0, 0).unwrap();
    connection.flush().unwrap();
    pump_until(&mut event_loop, &mut app, "the button press", |app| {
        app.buttons == [(MouseButton::Left, ElementState::Pressed)]
    });

    assert_eq!(grab(&connection, root), GrabStatus::ALREADY_GRABBED);
    app.window.as_ref().unwrap().release_pointer_grab().unwrap();
    assert_eq!(grab(&connection, root), GrabStatus::SUCCESS);

    // The release goes to the new holder. The click after it reaches the window again.
    connection.xtest_fake_input(xproto::BUTTON_RELEASE_EVENT, 1, 0, root, 0, 0, 0).unwrap();
    connection.ungrab_pointer(CURRENT_TIME).unwrap();
    connection.xtest_fake_input(xproto::BUTTON_PRESS_EVENT, 3, 0, root, 0, 0, 0).unwrap();
    connection.xtest_fake_input(xproto::BUTTON_RELEASE_EVENT, 3, 0, root, 0, 0, 0).unwrap();
    connection.flush().unwrap();
    pump_until(&mut event_loop, &mut app, "the second click", |app| app.buttons.len() >= 3);
    assert_eq!(app.buttons, [
        (MouseButton::Left, ElementState::Pressed),
        (MouseButton::Right, ElementState::Pressed),
        (MouseButton::Right, ElementState::Released),
    ]);

    // Another window ends the confinement. The first one then confines the cursor again.
    let confined = app.window.as_ref().unwrap();
    let other = app.other.as_ref().unwrap();
    for release in [Window::release_pointer_grab, |window: &Window| {
        window.set_cursor_grab(CursorGrabMode::Confined)?;
        window.set_cursor_grab(CursorGrabMode::None)?;
        // The request above is only flushed. This reply comes after it was handled.
        window.inner_size();
        Ok(())
    }] {
        confined.set_cursor_grab(CursorGrabMode::Confined).unwrap();
        assert_eq!(grab(&connection, root), GrabStatus::ALREADY_GRABBED);
        release(other).unwrap();
        assert_eq!(grab(&connection, root), GrabStatus::SUCCESS);
        connection.ungrab_pointer(CURRENT_TIME).unwrap().check().unwrap();
    }
    confined.set_cursor_grab(CursorGrabMode::Confined).unwrap();
    assert_eq!(grab(&connection, root), GrabStatus::ALREADY_GRABBED);
}
