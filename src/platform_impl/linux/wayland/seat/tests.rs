//! The seat handlers, driven through a real connection by a compositor just large enough for them.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};

use sctk::reexports::client::globals::registry_queue_init;
use sctk::reexports::client::protocol::wl_surface::WlSurface;
use sctk::reexports::client::{ConnectError, Connection, EventQueue, Proxy, QueueHandle};
use sctk::shell::xdg::window::WindowDecorations;
use sctk::shell::WaylandSurface;

use crate::dpi::{LogicalSize, PhysicalPosition};
use crate::event::{Event, TouchPhase, WindowEvent};
use crate::platform_impl::wayland::state::WinitState;
use crate::platform_impl::wayland::window::{Window, WindowState};

/// The globals the compositor has: the ones a window needs, the subcompositor winit's own frame is
/// made of, a seat, and server-side decorations.
const GLOBALS: [(&str, u32); 6] = [
    ("wl_compositor", 4),
    ("wl_subcompositor", 1),
    ("wl_shm", 1),
    ("xdg_wm_base", 2),
    ("wl_seat", 5),
    ("zxdg_decoration_manager_v1", 1),
];
/// `wl_seat.capability`.
const POINTER: u32 = 1;
const TOUCH: u32 = 4;
/// `xdg_toplevel.state.maximized`.
const MAXIMIZED: u32 = 1;
/// `zxdg_toplevel_decoration_v1.mode`.
const CLIENT_SIDE: u32 = 1;
const SERVER_SIDE: u32 = 2;
/// The opcodes of `xdg_toplevel`'s size limits.
const SET_MAX_SIZE: u32 = 7;
const SET_MIN_SIZE: u32 = 8;

/// The opcode of a size limit and its size.
type SizeLimit = (u32, [u32; 2]);

/// The compositor's end of the connection. It answers the requests that wait for an answer and
/// remembers the objects the client makes, so a test can send events to them.
#[derive(Clone)]
struct Compositor {
    stream: Arc<Mutex<UnixStream>>,
    objects: Arc<Mutex<Vec<(&'static str, u32)>>>,
    /// The size limits as they were sent, each with its toplevel.
    size_limits: Arc<Mutex<Vec<(u32, SizeLimit)>>>,
}

/// Hangs up when it goes, also when its thread panics: the client's next roundtrip then fails, and
/// the test with it, instead of waiting for an answer for good.
struct HangUp(UnixStream);

impl Drop for HangUp {
    fn drop(&mut self) {
        let _ = self.0.shutdown(Shutdown::Both);
    }
}

impl Compositor {
    /// Serves `stream` on a thread until the client hangs up.
    fn serve(mut stream: UnixStream) -> Self {
        let this = Self {
            stream: Arc::new(Mutex::new(stream.try_clone().unwrap())),
            objects: Default::default(),
            size_limits: Default::default(),
        };
        let compositor = this.clone();
        let hang_up = HangUp(stream.try_clone().unwrap());
        std::thread::spawn(move || {
            let _hang_up = hang_up;
            let mut interfaces = HashMap::from([(1, "wl_display")]);
            let mut header = [0; 8];
            while stream.read_exact(&mut header).is_ok() {
                let words = words(&header);
                let mut body = vec![0; (words[1] >> 16) as usize - header.len()];
                stream.read_exact(&mut body).unwrap();
                let interface = interfaces.get(&words[0]).copied().unwrap_or_default();
                let opcode = words[1] & 0xffff;
                if interface == "xdg_toplevel" && [SET_MAX_SIZE, SET_MIN_SIZE].contains(&opcode) {
                    let size = self::words(&body).try_into().unwrap();
                    compositor.size_limits.lock().unwrap().push((words[0], (opcode, size)));
                }
                compositor.request(&mut interfaces, interface, opcode, &body);
            }
        });
        this
    }

    fn request(
        &self,
        interfaces: &mut HashMap<u32, &'static str>,
        interface: &str,
        opcode: u32,
        body: &[u8],
    ) {
        let args = words(body);
        let made = match (interface, opcode) {
            // sync: done, and the callback's id is free again.
            ("wl_display", 0) => {
                self.send(args[0], 0, &[0]);
                self.send(1, 1, &[args[0]]);
                return;
            },
            ("wl_display", 1) => {
                for (name, (interface, version)) in GLOBALS.iter().enumerate() {
                    let mut text = interface.as_bytes().to_vec();
                    text.resize(text.len() / 4 * 4 + 4, 0);
                    let mut global = vec![name as u32, interface.len() as u32 + 1];
                    global.extend(words(&text));
                    global.push(*version);
                    self.send(args[0], 0, &global);
                }
                "wl_registry"
            },
            // bind: the new id comes last.
            ("wl_registry", 0) => {
                let (interface, _) = GLOBALS[args[0] as usize];
                if interface == "wl_seat" {
                    self.send(args[args.len() - 1], 0, &[POINTER | TOUCH]);
                }
                interface
            },
            ("wl_compositor", 0) => "wl_surface",
            ("xdg_wm_base", 2) => "xdg_surface",
            ("xdg_surface", 1) => "xdg_toplevel",
            ("wl_seat", 0) => "wl_pointer",
            ("wl_seat", 2) => "wl_touch",
            ("zxdg_decoration_manager_v1", 1) => "zxdg_toplevel_decoration_v1",
            _ => return,
        };
        let id = if interface == "wl_registry" { args[args.len() - 1] } else { args[0] };
        interfaces.insert(id, made);
        self.objects.lock().unwrap().push((made, id));
    }

    fn send(&self, object: u32, opcode: u32, args: &[u32]) {
        let size = (8 + 4 * args.len()) as u32;
        let message = [object, size << 16 | opcode].into_iter().chain(args.iter().copied());
        let message: Vec<u8> = message.flat_map(u32::to_ne_bytes).collect();
        self.stream.lock().unwrap().write_all(&message).unwrap();
    }

    /// The `n`th object of `interface` the client made.
    fn object(&self, interface: &str, n: usize) -> u32 {
        let objects = self.objects.lock().unwrap();
        objects.iter().filter(|(made, _)| *made == interface).nth(n).unwrap().1
    }
}

fn words(bytes: &[u8]) -> Vec<u32> {
    bytes.chunks_exact(4).map(|word| u32::from_ne_bytes(word.try_into().unwrap())).collect()
}

/// `wl_fixed` of a whole number.
fn fixed(value: i32) -> u32 {
    (value * 256) as u32
}

/// A position an event told: the window, the touch point and its phase (`None` for the pointer),
/// and where on the window's surface.
type Told = (usize, Option<(u64, TouchPhase)>, (f64, f64));

/// The client's side: winit's state with two windows, and the events it queued.
struct Client {
    compositor: Compositor,
    queue: EventQueue<WinitState>,
    state: WinitState,
    windows: Vec<Window>,
    awakener: calloop::ping::Ping,
    _awakener_source: calloop::ping::PingSource,
    _event_loop: calloop::EventLoop<'static, WinitState>,
}

impl Client {
    /// `None` when libwayland-client is loaded at run time and isn't installed.
    fn new() -> Option<Self> {
        let (client, server) = UnixStream::pair().unwrap();
        let connection = match Connection::from_socket(client) {
            Ok(connection) => connection,
            Err(ConnectError::NoWaylandLib) => {
                eprintln!("skipped: libwayland-client is not installed");
                return None;
            },
            Err(error) => panic!("{error}"),
        };
        let compositor = Compositor::serve(server);
        let (globals, queue) = registry_queue_init(&connection).unwrap();
        let handle: QueueHandle<WinitState> = queue.handle();
        let event_loop = calloop::EventLoop::try_new().unwrap();
        let state = WinitState::new(&connection, &globals, &handle, event_loop.handle()).unwrap();
        let (awakener, awakener_source) = calloop::ping::make_ping().unwrap();
        let mut this = Self {
            compositor,
            queue,
            state,
            windows: Vec::new(),
            awakener,
            _awakener_source: awakener_source,
            _event_loop: event_loop,
        };
        this.take_events();
        for _ in 0..2 {
            this.open_window(&connection, &handle);
        }
        Some(this)
    }

    /// Opens an 800x600 window without decorations.
    fn open_window(&mut self, connection: &Connection, handle: &QueueHandle<WinitState>) {
        let surface: WlSurface = self.state.compositor_state.create_surface(handle);
        let decorations = WindowDecorations::RequestClient;
        let window = self.state.xdg_shell.create_window(surface, decorations, handle);
        let size = LogicalSize::new(800., 600.).into();
        let mut window_state =
            WindowState::new(connection.clone(), handle, &self.state, size, window.clone(), None);
        window_state.set_decorate(false);
        window.commit();

        self.windows.push(Window::over(
            window,
            Arc::new(Mutex::new(window_state)),
            &mut self.state,
            connection.display(),
            handle.clone(),
            self.awakener.clone(),
        ));
        self.take_events();
        self.configure(self.windows.len() - 1, &[]);
        self.take_events();
    }

    /// Takes in what the compositor sent, and returns the positions told since the last call, as
    /// the event loop delivers them.
    fn take_events(&mut self) -> Vec<Told> {
        self.queue.roundtrip(&mut self.state).unwrap();
        self.state.follow_window_origins();
        let events = std::mem::take(&mut self.state.events_sink.window_events);
        events
            .into_iter()
            .filter_map(|event| {
                let (Event::WindowEvent { window_id, event }, _) = event.into_deliverable()? else {
                    return None;
                };
                let window = self.windows.iter().position(|window| window.id() == window_id.0)?;
                let at = |position: PhysicalPosition<f64>| (position.x, position.y);
                match event {
                    WindowEvent::CursorMoved { position, .. } => Some((window, None, at(position))),
                    WindowEvent::Touch(touch) => {
                        Some((window, Some((touch.id, touch.phase)), at(touch.location)))
                    },
                    _ => None,
                }
            })
            .collect()
    }

    fn configure(&mut self, window: usize, states: &[u32]) {
        let mut args = vec![800, 600, 4 * states.len() as u32];
        args.extend(states);
        self.compositor.send(self.compositor.object("xdg_toplevel", window), 0, &args);
        self.compositor.send(self.compositor.object("xdg_surface", window), 0, &[1]);
    }

    /// The decorations the compositor settles on, and the configure that goes with them.
    fn decorate(&mut self, window: usize, mode: u32) {
        let decoration = self.compositor.object("zxdg_toplevel_decoration_v1", window);
        self.compositor.send(decoration, 0, &[mode]);
        self.configure(window, &[]);
    }

    /// The minimum and maximum sizes sent for a window since the last call.
    fn size_limits(&mut self, window: usize) -> Vec<SizeLimit> {
        self.queue.roundtrip(&mut self.state).unwrap();
        let toplevel = self.compositor.object("xdg_toplevel", window);
        let sent = std::mem::take(&mut *self.compositor.size_limits.lock().unwrap());
        sent.into_iter().filter(|(object, _)| *object == toplevel).map(|(_, limit)| limit).collect()
    }

    fn touch_down(&mut self, window: usize, id: u32, at: (i32, i32)) {
        let surface = self.surface(window);
        self.touch(0, &[1, 0, surface, id, fixed(at.0), fixed(at.1)]);
    }

    fn touch(&mut self, opcode: u32, args: &[u32]) {
        let touch = self.compositor.object("wl_touch", 0);
        self.compositor.send(touch, opcode, args);
        self.compositor.send(touch, 3, &[]);
    }

    /// The surface of a window: the client makes others, for its cursors and its frame.
    fn surface(&self, window: usize) -> u32 {
        let id = self.windows[window].id();
        let window = self.state.windows.borrow()[&id].clone();
        let window = window.lock().unwrap();
        window.window.wl_surface().id().protocol_id()
    }
}

const MOVED: TouchPhase = TouchPhase::Moved;

#[test]
fn touch_points_and_the_pointer_follow_a_band_the_application_changes() {
    let Some(mut client) = Client::new() else { return };
    client.touch_down(0, 7, (100, 50));
    client.touch_down(1, 8, (100, 50));
    let pointer = client.compositor.object("wl_pointer", 0);
    let surface = client.surface(0);
    client.compositor.send(pointer, 0, &[1, surface, fixed(300), fixed(20)]);
    client.compositor.send(pointer, 5, &[]);
    let started = |window, id| (window, Some((id, TouchPhase::Started)), (100., 50.));
    assert_eq!(client.take_events(), [started(0, 7), started(1, 8), (0, None, (300., 20.))]);

    // On, to another width, and off: each moves the points on this window once, and only those.
    for (inset, touch, cursor) in [
        (26, (126., 76.), (326., 46.)),
        (12, (112., 62.), (312., 32.)),
        (0, (100., 50.), (300., 20.)),
    ] {
        client.windows[0].set_client_inset(inset);
        let moved = [(0, None, cursor), (0, Some((7, MOVED)), touch)];
        assert_eq!(client.take_events(), moved, "a band {inset} wide");
        assert_eq!(client.take_events(), [], "a band {inset} wide: moved once");
    }

    // The next event of a point without a position of its own tells where the point is now.
    client.windows[0].set_client_inset(26);
    client.touch(1, &[2, 0, 7]);
    client.touch(4, &[]);
    assert_eq!(client.take_events(), [
        (0, None, (326., 46.)),
        (0, Some((7, MOVED)), (126., 76.)),
        (0, Some((7, TouchPhase::Ended)), (126., 76.)),
        (1, Some((8, TouchPhase::Cancelled)), (100., 50.)),
    ]);
}

#[test]
fn a_configure_after_a_setter_moves_a_touch_point_by_its_own_change_only() {
    let Some(mut client) = Client::new() else { return };
    client.touch_down(0, 7, (100, 50));
    client.take_events();

    // Still floating: the configure has nothing left to move.
    client.windows[0].set_client_inset(26);
    client.configure(0, &[]);
    assert_eq!(client.take_events(), [(0, Some((7, MOVED)), (126., 76.))]);

    // Maximized, which takes the band off, before the event loop saw the setter's new width.
    client.windows[0].set_client_inset(12);
    client.configure(0, &[MAXIMIZED]);
    assert_eq!(client.take_events(), [(0, Some((7, MOVED)), (100., 50.))]);

    // Another width while there is no band changes nothing until it is back.
    client.windows[0].set_client_inset(30);
    assert_eq!(client.take_events(), []);
    client.configure(0, &[]);
    assert_eq!(client.take_events(), [(0, Some((7, MOVED)), (130., 80.))]);

    // A position the compositor sends after a setter is taken as it is.
    client.windows[0].set_client_inset(0);
    client.touch(2, &[0, 7, fixed(140), fixed(90)]);
    let touched = |x, y| (0, Some((7, MOVED)), (x, y));
    assert_eq!(client.take_events(), [touched(100., 50.), touched(140., 90.)]);
    assert_eq!(client.take_events(), []);
}

#[test]
fn touch_points_follow_a_band_that_winits_frame_takes_off_and_gives_back() {
    let Some(mut client) = Client::new() else { return };
    client.windows[0].set_client_inset(26);
    client.touch_down(0, 7, (126, 76));
    client.touch_down(1, 8, (100, 50));
    client.take_events();

    let moved = |x, y| [(0, Some((7, MOVED)), (x, y))];
    client.windows[0].set_decorations(true);
    assert_eq!(client.take_events(), moved(100., 50.), "the frame shows");
    client.configure(0, &[]);
    assert_eq!(client.take_events(), [], "nothing is left for the configure");
    client.windows[0].set_decorations(false);
    assert_eq!(client.take_events(), moved(126., 76.), "the frame is hidden");
}

#[test]
fn a_touch_screen_that_goes_away_takes_its_points_along() {
    let Some(mut client) = Client::new() else { return };
    client.touch_down(0, 7, (100, 50));
    client.take_events();
    client.compositor.send(client.compositor.object("wl_seat", 0), 0, &[POINTER]);
    client.windows[0].set_client_inset(26);
    assert_eq!(client.take_events(), []);
}

#[test]
fn the_size_limits_leave_out_the_band_in_effect() {
    let Some(mut client) = Client::new() else { return };
    client.windows[0].set_client_inset(26);
    client.windows[0].set_min_inner_size(Some(LogicalSize::new(452, 352).into()));
    client.windows[0].set_max_inner_size(Some(LogicalSize::new(952, 752).into()));
    client.size_limits(0);

    let whole = [(SET_MIN_SIZE, [452, 352]), (SET_MAX_SIZE, [952, 752])];
    let inside = [(SET_MIN_SIZE, [400, 300]), (SET_MAX_SIZE, [900, 700])];
    client.windows[0].set_decorations(true);
    assert_eq!(client.size_limits(0), whole, "winit's frame shows, without a band");
    client.configure(0, &[]);
    client.take_events();
    assert_eq!(client.size_limits(0), [], "sent already");
    client.windows[0].set_decorations(false);
    assert_eq!(client.size_limits(0), inside, "the frame is hidden, and the band is back");
    client.configure(0, &[MAXIMIZED]);
    client.take_events();
    assert_eq!(client.size_limits(0), whole, "maximized");
}

#[test]
fn a_size_without_a_limit_stays_without_one() {
    let Some(mut client) = Client::new() else { return };
    client.size_limits(0);
    // Without a band, each setter sends its own size, as it is; 0 is "no maximum".
    client.windows[0].set_max_inner_size(Some(LogicalSize::new(800, 0).into()));
    assert_eq!(client.size_limits(0), [(SET_MAX_SIZE, [800, 0])]);
    client.windows[0].set_min_inner_size(Some(LogicalSize::new(452, 352).into()));
    assert_eq!(client.size_limits(0), [(SET_MIN_SIZE, [452, 352])]);
    client.windows[0].set_client_inset(26);
    assert_eq!(client.size_limits(0), [(SET_MIN_SIZE, [400, 300]), (SET_MAX_SIZE, [748, 0])]);
}

#[test]
fn a_setter_that_moves_the_window_geometry_asks_for_a_redraw() {
    let Some(mut client) = Client::new() else { return };
    let id = client.windows[0].id();
    let requests = client.state.window_requests.get_mut()[&id].clone();
    requests.take_redraw_requested();
    // The geometry applies with the next commit, which the redraw makes.
    client.windows[0].set_client_inset(26);
    assert!(requests.take_redraw_requested(), "the band");
    client.windows[0].set_decorations(true);
    assert!(requests.take_redraw_requested(), "winit's frame in its place");
    client.windows[0].set_decorations(false);
    assert!(requests.take_redraw_requested(), "and the band back");
}

#[test]
fn a_window_the_compositor_decorates_has_no_band() {
    let Some(mut client) = Client::new() else { return };
    client.windows[0].set_client_inset(26);
    client.touch_down(0, 7, (126, 76));
    client.take_events();
    client.decorate(0, SERVER_SIDE);
    assert_eq!(client.take_events(), [(0, Some((7, MOVED)), (100., 50.))]);
    assert_eq!(client.windows[0].client_inset(), 0);
    client.decorate(0, CLIENT_SIDE);
    client.take_events();
    assert_eq!(client.windows[0].client_inset(), 26);
}
