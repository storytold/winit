//! Files dropped on an X11 window before their source has sent the list of them.
//!
//! It needs an X server:
//! `xvfb-run -a cargo test --test x11_late_file_list -- --ignored`.
#![cfg(x11_platform)]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::dpi::PhysicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::platform::pump_events::EventLoopExtPumpEvents;
use winit::platform::x11::EventLoopBuilderExtX11;
use winit::window::{Window, WindowId};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask, MapState,
    PropMode, SelectionNotifyEvent, SelectionRequestEvent, WindowClass, SELECTION_NOTIFY_EVENT,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

#[derive(Default)]
struct App {
    window: Option<Window>,
    hovered: Vec<PathBuf>,
    dropped: Vec<PathBuf>,
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let attributes = Window::default_attributes().with_inner_size(PhysicalSize::new(200, 200));
        self.window = Some(event_loop.create_window(attributes).unwrap());
    }

    fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::HoveredFile(path) => self.hovered.push(path),
            WindowEvent::DroppedFile(path) => self.dropped.push(path),
            _ => {},
        }
    }
}

/// The program the files are dragged from.
struct Source {
    connection: RustConnection,
    window: u32,
    target: u32,
    time: u32,
    requests: Vec<SelectionRequestEvent>,
    /// Whether each drop was accepted, as the target said once it was done with it.
    finished: Vec<bool>,
    /// Where its files are.
    folder: PathBuf,
}

impl Drop for Source {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

impl Source {
    fn new(target: u32) -> Self {
        let (connection, screen) = RustConnection::connect(None).unwrap();
        let root = connection.setup().roots[screen].root;
        let window = connection.generate_id().unwrap();
        let aux = CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE);
        connection
            .create_window(0, window, root, 0, 0, 1, 1, 0, WindowClass::INPUT_OUTPUT, 0, &aux)
            .unwrap();
        let folder = std::env::temp_dir().join(format!("winit-x11-drop-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        Self {
            connection,
            window,
            target,
            time: 0,
            requests: Vec::new(),
            finished: Vec::new(),
            folder,
        }
    }

    fn atom(&self, name: &str) -> u32 {
        self.connection.intern_atom(false, name.as_bytes()).unwrap().reply().unwrap().atom
    }

    fn tell(&self, message: &str, [b, c, d, e]: [u32; 4]) {
        let data = [self.window, b, c, d, e];
        let event = ClientMessageEvent::new(32, self.target, self.atom(message), data);
        self.connection.send_event(false, self.target, EventMask::NO_EVENT, event).unwrap();
        self.connection.flush().unwrap();
    }

    /// Bring a new drag over the window.
    fn enter(&mut self) {
        // Changing a property gives the server's time.
        self.connection
            .change_property8(PropMode::REPLACE, self.window, self.atom("T"), AtomEnum::STRING, &[])
            .unwrap();
        self.connection.flush().unwrap();
        self.time = loop {
            match self.connection.wait_for_event().unwrap() {
                Event::PropertyNotify(event) if event.time > self.time => break event.time,
                event => self.note(event),
            }
        };
        let selection = self.atom("XdndSelection");
        self.connection.set_selection_owner(self.window, selection, self.time).unwrap();
        self.tell("XdndEnter", [5 << 24, self.atom("text/uri-list"), 0, 0]);
        self.tell("XdndPosition", [0, 0, self.time, self.atom("XdndActionCopy")]);
    }

    fn let_go(&self) {
        self.tell("XdndDrop", [0, self.time, 0, 0]);
    }

    fn note(&mut self, event: Event) {
        match event {
            Event::SelectionRequest(request) => self.requests.push(request),
            Event::ClientMessage(event) if event.type_ == self.atom("XdndFinished") => {
                self.finished.push(event.data.as_data32()[1] & 1 == 1);
            },
            _ => {},
        }
    }

    fn read_events(&mut self) {
        while let Some(event) = self.connection.poll_for_event().unwrap() {
            self.note(event);
        }
    }

    /// Send the list of `files`, which are made: winit looks each up.
    fn answer(&self, request: SelectionRequestEvent, files: &[&str]) {
        let mut list = String::new();
        for file in files {
            let path = self.folder.join(file);
            std::fs::write(&path, file).unwrap();
            list += &format!("file://{}\r\n", path.display());
        }
        self.connection
            .change_property8(
                PropMode::REPLACE,
                request.requestor,
                request.property,
                request.target,
                list.as_bytes(),
            )
            .unwrap();
        let event = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: request.time,
            requestor: request.requestor,
            selection: request.selection,
            target: request.target,
            property: request.property,
        };
        self.connection.send_event(false, request.requestor, EventMask::NO_EVENT, event).unwrap();
        self.connection.flush().unwrap();
    }
}

struct Test {
    event_loop: EventLoop<()>,
    app: App,
    source: Source,
}

impl Test {
    /// Runs the event loop until `done`, failing after five seconds.
    fn until(&mut self, what: &str, done: impl Fn(&App, &Source) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done(&self.app, &self.source) {
            assert!(
                Instant::now() < deadline,
                "waited too long for {what}: dropped {:?}, finished {:?}",
                self.app.dropped,
                self.source.finished
            );
            self.event_loop.pump_app_events(Some(Duration::from_millis(10)), &mut self.app);
            self.source.read_events();
        }
    }

    /// Lets everything already sent be handled.
    fn settle(&mut self) {
        let deadline = Instant::now() + Duration::from_millis(200);
        while Instant::now() < deadline {
            self.event_loop.pump_app_events(Some(Duration::from_millis(10)), &mut self.app);
            self.source.read_events();
        }
    }

    /// A drag comes over the window, and its files are asked for.
    fn enter(&mut self) -> SelectionRequestEvent {
        self.source.requests.clear();
        self.source.enter();
        self.until("the files to be asked for", |_, source| !source.requests.is_empty());
        self.source.requests[0]
    }

    /// The names of the files dropped since the last call.
    fn dropped(&mut self) -> Vec<String> {
        self.app.hovered.clear();
        let name = |path: PathBuf| path.file_name().unwrap().to_str().unwrap().to_owned();
        self.app.dropped.drain(..).map(name).collect()
    }
}

#[test]
#[ignore = "needs an X server"]
fn files_go_with_their_own_drop_whenever_their_list_comes() {
    let mut event_loop = EventLoop::builder().with_x11().with_any_thread(true).build().unwrap();
    let mut app = App::default();
    while app.window.is_none() {
        event_loop.pump_app_events(Some(Duration::from_millis(10)), &mut app);
    }
    let target = u64::from(app.window.as_ref().unwrap().id()) as u32;
    let mut test = Test { event_loop, app, source: Source::new(target) };
    test.until("the window to be mapped", |_, source| {
        let attributes = source.connection.get_window_attributes(target).unwrap();
        attributes.reply().unwrap().map_state == MapState::VIEWABLE
    });

    // The list comes before the drop.
    let request = test.enter();
    test.source.answer(request, &["early-a", "early-b"]);
    test.until("the files to hover", |app, _| app.hovered.len() == 2);
    test.source.let_go();
    test.until("the drop", |_, source| source.finished == [true]);
    assert_eq!(test.dropped(), ["early-a", "early-b"]);

    // It comes after the drop, twice in a row: each drop has all of its own files, and the source
    // is told that it's done only then.
    for files in [["late-a", "late-b", "late-c"], ["next-a", "next-b", "next-c"]] {
        test.source.finished.clear();
        let request = test.enter();
        test.source.let_go();
        test.settle();
        assert_eq!(test.source.finished, [], "finished before the files came");
        test.source.answer(request, &files);
        test.until("the late files", |_, source| source.finished == [true]);
        assert_eq!(test.dropped(), files);
    }

    // The list of a cancelled drag comes once another drag has begun: it isn't that one's.
    test.source.finished.clear();
    let cancelled = test.enter();
    test.source.tell("XdndLeave", [0; 4]);
    test.settle();
    let request = test.enter();
    test.source.answer(cancelled, &["cancelled"]);
    test.settle();
    test.source.let_go();
    test.settle();
    test.source.answer(request, &["wanted"]);
    test.until("the files after a cancelled drag", |_, source| source.finished == [true]);
    assert_eq!(test.dropped(), ["wanted"]);

    // Nor is it when it comes without a time, or right behind the list that is wanted, before that
    // one has been read.
    for untimed in [true, false] {
        test.source.finished.clear();
        let cancelled = test.enter();
        test.source.tell("XdndLeave", [0; 4]);
        test.settle();
        let request = test.enter();
        test.source.let_go();
        test.settle();
        if untimed {
            let cancelled = SelectionRequestEvent { time: x11rb::CURRENT_TIME, ..cancelled };
            test.source.answer(cancelled, &["cancelled"]);
            test.settle();
            test.source.answer(request, &["wanted"]);
        } else {
            test.source.answer(request, &["wanted"]);
            test.source.answer(cancelled, &["cancelled"]);
        }
        test.until("the files wanted", |_, source| !source.finished.is_empty());
        test.settle();
        assert_eq!(test.dropped(), ["wanted"], "untimed: {untimed}");
        assert_eq!(test.source.finished, [true]);
    }

    // A drop whose list never comes is given up when the next drag begins.
    test.source.finished.clear();
    test.enter();
    test.source.let_go();
    test.settle();
    let request = test.enter();
    test.until("the drop without files to end", |_, source| source.finished == [false]);
    test.source.answer(request, &["after"]);
    test.until("the files to hover", |app, _| app.hovered.len() == 1);
    test.source.let_go();
    test.until("the last drop", |_, source| source.finished == [false, true]);
    assert_eq!(test.dropped(), ["after"]);
}
