//! Drags that start in one of our windows, through the seat's `wl_data_device`.
//!
//! `wl_data_device.start_drag` takes the serial of the button press that began the pointer's
//! implicit grab. Compositors compare it with the grab they hold and do not look at its age, so
//! the press is remembered here for as long as the button is held. It is independent of the
//! clipboard's input serials, which expire and are replaced by any later input.
//!
//! The application answers each request for data through a [`DragDataRequest`], from any thread
//! and as late as it likes. The bytes are written on a thread of their own, never on the event
//! loop.

use std::fmt;
use std::io::{self, ErrorKind};
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tracing::warn;

use sctk::data_device_manager::data_source::DataSourceData;
use sctk::reexports::client::backend::ObjectId;
use sctk::reexports::client::protocol::wl_data_device::WlDataDevice;
use sctk::reexports::client::protocol::wl_data_device_manager::{DndAction, WlDataDeviceManager};
use sctk::reexports::client::protocol::wl_data_source::WlDataSource;
use sctk::reexports::client::protocol::wl_surface::WlSurface;
use sctk::reexports::client::{Connection, Proxy, QueueHandle};

use super::clipboard::{deadline_after, flush_queued, write_pipe_bytes};
use crate::platform_impl::wayland::state::WinitState;
use crate::window::WindowId;

/// Longest accepted MIME type. A Wayland message holds at most 4096 bytes.
const MAX_MIME_TYPE_BYTES: usize = 1024;
/// How many requests of one drag may wait for data or be written at once.
const MAX_LIVE_REQUESTS: usize = 8;
/// Bytes written before the reader's time limit starts again.
const WRITE_CHUNK_BYTES: usize = 64 * 1024;
/// How long a reader may take for one chunk.
const WRITE_CHUNK_TIMEOUT: Duration = Duration::from_secs(10);
/// The `wl_data_device_manager` version that added actions and the end-of-drag events.
const DND_ACTIONS_VERSION: u32 = 3;

/// Receives the events of one drag.
///
/// It runs inside winit's own event dispatch, so it must return quickly and must not call into
/// the event loop. Hand the event over and wake the event loop up instead, for example with an
/// `EventLoopProxy`.
pub type DragSourceHandler = Arc<dyn Fn(DragSourceEvent) + Send + Sync + 'static>;

/// What to drag, and from where.
pub struct DragSourceOptions {
    /// The window the held pointer button was pressed in.
    pub target_window: WindowId,
    /// The MIME types on offer, the preferred one first. At least one is needed. Each may appear
    /// once, holds 1 to 1024 bytes and no NUL.
    pub mime_types: Vec<String>,
    /// Receives the requests for data and the end of the drag.
    pub handler: DragSourceHandler,
}

impl fmt::Debug for DragSourceOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DragSourceOptions")
            .field("target_window", &self.target_window)
            .field("mime_types", &self.mime_types)
            .finish_non_exhaustive()
    }
}

/// An event of a drag started with [`Clipboard::start_drag`].
///
/// [`Clipboard::start_drag`]: crate::platform::wayland::Clipboard::start_drag
#[derive(Debug)]
pub enum DragSourceEvent {
    /// The program under the pointer wants the data in one of the offered types. It may ask
    /// before the drop, and more than once for the same type.
    DataRequested(DragDataRequest),
    /// The drag is over. This is sent once, and no request follows it.
    Ended(DragSourceEnd),
}

/// How a drag ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DragSourceEnd {
    /// The data was dropped, and the program that took it has finished with it.
    Dropped,
    /// Nothing took the data: the user cancelled, released over something that doesn't accept
    /// it, or the compositor didn't start the drag.
    Cancelled,
}

/// A request for the dragged data in one type.
///
/// Answer it with [`Self::respond`], from any thread. Dropping it answers with no data.
pub struct DragDataRequest {
    mime_type: String,
    pipe: OwnedFd,
    live: LiveRequest,
}

impl DragDataRequest {
    /// The requested type, one of those in [`DragSourceOptions::mime_types`].
    pub fn mime_type(&self) -> &str {
        &self.mime_type
    }

    /// Whether the drag was cancelled, so nothing reads the answer anymore.
    pub fn is_cancelled(&self) -> bool {
        self.live.transfers.is_cancelled()
    }

    /// Sends `bytes` to the program that asked, on a thread of its own.
    ///
    /// The write stops when the drag is cancelled, when the reader closes its end, or when the
    /// reader takes longer than ten seconds for 64 KiB. A failed write is logged. An error is
    /// returned when the drag has been cancelled already (`Interrupted`) or the thread can't be
    /// started; the reader gets no data then.
    pub fn respond(self, bytes: impl Into<Arc<[u8]>>) -> io::Result<()> {
        let Self { pipe, live, .. } = self;
        if live.transfers.is_cancelled() {
            return Err(io::Error::new(ErrorKind::Interrupted, "the drag was cancelled"));
        }
        let bytes = bytes.into();
        std::thread::Builder::new().name("winit-drag-writer".into()).spawn(move || {
            if let Err(error) = write_chunks(&pipe, &bytes, &live.transfers) {
                if error.kind() != ErrorKind::BrokenPipe && !live.transfers.is_cancelled() {
                    warn!("Failed to send dragged data: {error}");
                }
            }
        })?;
        Ok(())
    }
}

impl fmt::Debug for DragDataRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DragDataRequest")
            .field("mime_type", &self.mime_type)
            .field("cancelled", &self.is_cancelled())
            .finish_non_exhaustive()
    }
}

/// Writes `bytes`, giving the reader a fresh time limit for each chunk.
fn write_chunks(pipe: &OwnedFd, bytes: &[u8], transfers: &DragTransfers) -> io::Result<()> {
    for chunk in bytes.chunks(WRITE_CHUNK_BYTES) {
        let deadline = deadline_after(WRITE_CHUNK_TIMEOUT)?;
        write_pipe_bytes(pipe, chunk, deadline, || transfers.is_cancelled())?;
    }
    Ok(())
}

/// The state a drag shares with its requests.
#[derive(Debug, Default)]
struct DragTransfers {
    cancelled: AtomicBool,
    live: AtomicUsize,
}

impl DragTransfers {
    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// Counts one more request, unless [`MAX_LIVE_REQUESTS`] are live.
    fn admit(self: &Arc<Self>) -> Option<LiveRequest> {
        let already_live = self.live.fetch_add(1, Ordering::AcqRel);
        // Dropping the refused request takes it off the count again.
        let request = LiveRequest { transfers: Arc::clone(self) };
        (already_live < MAX_LIVE_REQUESTS).then_some(request)
    }
}

/// One counted request. Dropping it makes room for another.
struct LiveRequest {
    transfers: Arc<DragTransfers>,
}

impl Drop for LiveRequest {
    fn drop(&mut self) {
        self.transfers.live.fetch_sub(1, Ordering::AcqRel);
    }
}

/// The button press that began a pointer's implicit grab.
#[derive(Debug)]
struct Press {
    serial: u32,
    /// The window and surface pressed. `None` for a press on the decorations winit draws, and
    /// after the window has closed.
    origin: Option<(WindowId, WlSurface)>,
    /// Whether a drag was started from this press.
    used: bool,
}

#[derive(Debug)]
struct SeatPointer {
    seat: ObjectId,
    device: Option<WlDataDevice>,
    /// The buttons held, as Linux input event codes.
    held: Vec<u32>,
    /// Set while a button is held.
    press: Option<Press>,
}

/// A drag the compositor was asked to start.
struct Drag {
    source: WlDataSource,
    seat: ObjectId,
    window: WindowId,
    mime_types: Vec<String>,
    handler: DragSourceHandler,
    transfers: Arc<DragTransfers>,
    /// Whether the user has released the drag over something that takes it.
    dropped: bool,
}

impl Drag {
    /// Ends the drag. Call it without holding the lock, since the handler may start another.
    fn end(self, end: DragSourceEnd) {
        if end == DragSourceEnd::Cancelled {
            self.transfers.cancelled.store(true, Ordering::Release);
        }
        if self.source.is_alive() {
            self.source.destroy();
        }
        (self.handler)(DragSourceEvent::Ended(end));
    }
}

impl fmt::Debug for Drag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Drag")
            .field("source", &self.source)
            .field("window", &self.window)
            .field("mime_types", &self.mime_types)
            .field("dropped", &self.dropped)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Default)]
struct Inner {
    /// The seat whose grab began last comes last.
    seats: Vec<SeatPointer>,
    drags: Vec<Drag>,
}

impl Inner {
    /// Removes the drags matching `ends` that have not been dropped.
    fn take_undropped(&mut self, ends: impl Fn(&Drag) -> bool) -> Vec<Drag> {
        let (ended, kept) = std::mem::take(&mut self.drags)
            .into_iter()
            .partition(|drag| !drag.dropped && ends(drag));
        self.drags = kept;
        ended
    }
}

fn cancel_all(drags: Vec<Drag>) {
    for drag in drags {
        drag.end(DragSourceEnd::Cancelled);
    }
}

fn invalid_input(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, message)
}

fn unsupported(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::Unsupported, message)
}

fn validate_mime_types(mime_types: &[String]) -> io::Result<()> {
    if mime_types.is_empty() {
        return Err(invalid_input("a drag needs at least one MIME type"));
    }
    for (index, mime) in mime_types.iter().enumerate() {
        if mime.is_empty() || mime.len() > MAX_MIME_TYPE_BYTES || mime.contains('\0') {
            return Err(invalid_input("a dragged MIME type is empty, too long or contains NUL"));
        }
        if mime_types[..index].contains(mime) {
            return Err(invalid_input("a dragged MIME type is listed twice"));
        }
    }
    Ok(())
}

/// The held buttons of each seat's pointer and the drags started from them.
#[derive(Debug, Default)]
pub struct DragSources {
    inner: Mutex<Inner>,
}

impl DragSources {
    pub fn add_seat(&self, seat: ObjectId, device: Option<WlDataDevice>) {
        let mut inner = self.inner.lock().unwrap();
        inner.seats.push(SeatPointer { seat, device, held: Vec::new(), press: None });
    }

    /// Forgets a seat and cancels the drag its pointer holds.
    pub fn remove_seat(&self, seat: &ObjectId) {
        let ended = {
            let mut inner = self.inner.lock().unwrap();
            inner.seats.retain(|entry| &entry.seat != seat);
            inner.take_undropped(|drag| &drag.seat == seat)
        };
        cancel_all(ended);
    }

    /// Cancels the drag that started in a closed window.
    pub fn remove_window(&self, window: WindowId) {
        let ended = {
            let mut inner = self.inner.lock().unwrap();
            for press in inner.seats.iter_mut().filter_map(|entry| entry.press.as_mut()) {
                if press.origin.as_ref().is_some_and(|(origin, _)| *origin == window) {
                    press.origin = None;
                }
            }
            inner.take_undropped(|drag| drag.window == window)
        };
        cancel_all(ended);
    }

    /// Records a button press or release on any of our surfaces. `origin` is the window's main
    /// surface, or `None` for the decorations.
    ///
    /// During a drag the compositor sends the pointer's buttons to no window. So when a grab
    /// begins or ends here while the seat has a drag that was not dropped, the compositor never
    /// started that drag, which some don't report. It is cancelled then.
    pub fn pointer_button(
        &self,
        seat: &ObjectId,
        serial: u32,
        button: u32,
        pressed: bool,
        origin: Option<(WindowId, &WlSurface)>,
    ) {
        let ended = {
            let mut inner = self.inner.lock().unwrap();
            let Some(position) = inner.seats.iter().position(|entry| &entry.seat == seat) else {
                return;
            };
            let mut entry = inner.seats.remove(position);
            let grab_changed = if pressed {
                let begins = entry.held.is_empty();
                if !entry.held.contains(&button) {
                    entry.held.push(button);
                }
                if begins {
                    let origin = origin.map(|(window, surface)| (window, surface.clone()));
                    entry.press = Some(Press { serial, origin, used: false });
                }
                begins
            } else {
                entry.held.retain(|held| *held != button);
                if entry.held.is_empty() {
                    entry.press = None;
                }
                entry.held.is_empty()
            };
            if pressed && grab_changed {
                inner.seats.push(entry);
            } else {
                inner.seats.insert(position, entry);
            }
            if grab_changed {
                inner.take_undropped(|drag| &drag.seat == seat)
            } else {
                Vec::new()
            }
        };
        cancel_all(ended);
    }

    /// Records that the pointer entered or left one of our surfaces. It can't while a button is
    /// held there, so the grab is over: the compositor has taken the pointer, for a drag of ours
    /// or for itself, or the pressed surface is gone.
    pub fn pointer_crossed(&self, seat: &ObjectId) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(entry) = inner.seats.iter_mut().find(|entry| &entry.seat == seat) {
            entry.held.clear();
            entry.press = None;
        }
    }

    /// Records that the seat lost its pointer, which ends the drag it holds.
    pub fn pointer_removed(&self, seat: &ObjectId) {
        self.pointer_crossed(seat);
        let ended = self.inner.lock().unwrap().take_undropped(|drag| &drag.seat == seat);
        cancel_all(ended);
    }

    /// Asks the compositor to start a drag from the press held in the target window.
    pub fn start(
        &self,
        connection: &Connection,
        queue_handle: &QueueHandle<WinitState>,
        manager: Option<&WlDataDeviceManager>,
        options: DragSourceOptions,
    ) -> io::Result<()> {
        let DragSourceOptions { target_window, mime_types, handler } = options;
        validate_mime_types(&mime_types)?;
        let manager = manager
            .filter(|manager| manager.version() >= DND_ACTIONS_VERSION)
            .ok_or_else(|| unsupported("the compositor has no wl_data_device_manager 3"))?;

        let source = {
            let mut inner = self.inner.lock().unwrap();
            let Inner { seats, drags } = &mut *inner;
            let (seat, device, press, surface) = seats
                .iter_mut()
                .rev()
                .find_map(|entry| {
                    let press = entry.press.as_mut()?;
                    let (window, surface) = press.origin.as_ref()?;
                    let surface = surface.clone();
                    (*window == target_window && surface.is_alive()).then_some((
                        &entry.seat,
                        &entry.device,
                        press,
                        surface,
                    ))
                })
                .ok_or_else(|| {
                    invalid_input("no pointer button pressed in the target window is held")
                })?;
            if press.used {
                return Err(invalid_input("this button press has already started a drag"));
            }
            let device =
                device.as_ref().ok_or_else(|| unsupported("the seat has no data device"))?;

            let source = manager.create_data_source(queue_handle, DataSourceData::default());
            for mime in &mime_types {
                source.offer(mime.clone());
            }
            source.set_actions(DndAction::Copy);
            device.start_drag(Some(&source), &surface, None, press.serial);
            press.used = true;
            drags.push(Drag {
                source: source.clone(),
                seat: seat.clone(),
                window: target_window,
                mime_types,
                handler,
                transfers: Arc::default(),
                dropped: false,
            });
            source
        };

        if let Err(error) = flush_queued(connection.flush()) {
            // The caller gets this error in place of the drag's end.
            self.inner.lock().unwrap().drags.retain(|drag| drag.source != source);
            source.destroy();
            return Err(error);
        }
        Ok(())
    }

    /// Hands a request for data to the application, returning the pipe when `source` is not one
    /// of our drags.
    pub fn send(
        &self,
        source: &WlDataSource,
        mime_type: &str,
        pipe: impl Into<OwnedFd>,
    ) -> Option<OwnedFd> {
        let pipe = pipe.into();
        let (handler, live) = {
            let inner = self.inner.lock().unwrap();
            let Some(drag) = inner.drags.iter().find(|drag| &drag.source == source) else {
                return Some(pipe);
            };
            // Dropping the pipe tells the reader that there is no data.
            if !drag.mime_types.iter().any(|mime| mime == mime_type) {
                return None;
            }
            let Some(live) = drag.transfers.admit() else {
                warn!("Too many requests for dragged data are waiting");
                return None;
            };
            (Arc::clone(&drag.handler), live)
        };
        let request = DragDataRequest { mime_type: mime_type.to_owned(), pipe, live };
        handler(DragSourceEvent::DataRequested(request));
        None
    }

    /// Records that the drag was released over something that takes it. The data may still be
    /// asked for until [`Self::finished`].
    pub fn dropped(&self, source: &WlDataSource) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(drag) = inner.drags.iter_mut().find(|drag| &drag.source == source) {
            drag.dropped = true;
        }
    }

    /// Ends a drag whose data was taken.
    pub fn finished(&self, source: &WlDataSource) {
        self.end(source, DragSourceEnd::Dropped);
    }

    /// Ends a drag that nothing took, returning whether `source` was one of our drags.
    pub fn cancelled(&self, source: &WlDataSource) -> bool {
        self.end(source, DragSourceEnd::Cancelled)
    }

    fn end(&self, source: &WlDataSource, end: DragSourceEnd) -> bool {
        let drag = {
            let mut inner = self.inner.lock().unwrap();
            match inner.drags.iter().position(|drag| &drag.source == source) {
                Some(position) => inner.drags.remove(position),
                None => return false,
            }
        };
        drag.end(end);
        true
    }

    /// Cancels every drag when the event loop ends, the dropped ones included.
    pub fn shutdown(&self) {
        let drags = {
            let mut inner = self.inner.lock().unwrap();
            inner.seats.clear();
            std::mem::take(&mut inner.drags)
        };
        cancel_all(drags);
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::os::unix::net::UnixStream;

    use rustix::pipe::{pipe_with, PipeFlags};
    use sctk::reexports::client::protocol::wl_compositor::WlCompositor;
    use sctk::reexports::client::protocol::wl_registry::{self, WlRegistry};
    use sctk::reexports::client::protocol::wl_seat::WlSeat;
    use sctk::reexports::client::{
        delegate_noop, ConnectError, Dispatch, EventQueue, Proxy, QueueHandle,
    };

    use super::*;
    use crate::platform_impl::wayland::{make_wid, ClipboardState};

    const LEFT: u32 = 0x110;
    const RIGHT: u32 = 0x111;

    /// Creates the client's objects. No test sends it an event.
    struct Client;

    impl Dispatch<WlRegistry, ()> for Client {
        fn event(
            _: &mut Self,
            _: &WlRegistry,
            _: wl_registry::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }
    delegate_noop!(Client: WlCompositor);
    delegate_noop!(Client: WlDataDeviceManager);
    delegate_noop!(Client: ignore WlDataDevice);
    delegate_noop!(Client: ignore WlSeat);
    delegate_noop!(Client: ignore WlSurface);

    /// One request the client sent, as the compositor reads it.
    #[derive(Debug)]
    struct Request {
        object: u32,
        opcode: u16,
        words: Vec<u32>,
    }

    impl Request {
        /// The string argument at the start of the request.
        fn text(&self) -> String {
            let bytes: Vec<u8> =
                self.words[1..].iter().flat_map(|word| word.to_ne_bytes()).collect();
            String::from_utf8(bytes[..self.words[0] as usize - 1].to_vec()).unwrap()
        }
    }

    /// A client whose connection ends in a socket the test reads, in place of a compositor.
    struct Fixture {
        connection: Connection,
        compositor_end: UnixStream,
        client: EventQueue<Client>,
        _winit: EventQueue<WinitState>,
        compositor: WlCompositor,
        seat: WlSeat,
        device: WlDataDevice,
        surface: WlSurface,
        clipboard: Arc<ClipboardState>,
        events: Arc<Mutex<Vec<DragSourceEvent>>>,
    }

    impl Fixture {
        fn new() -> Option<Self> {
            Self::with_manager_version(DND_ACTIONS_VERSION)
        }

        /// `None` when libwayland-client is loaded at run time and isn't installed.
        fn with_manager_version(version: u32) -> Option<Self> {
            let (client_end, compositor_end) = UnixStream::pair().unwrap();
            compositor_end.set_nonblocking(true).unwrap();
            let connection = match Connection::from_socket(client_end) {
                Ok(connection) => connection,
                Err(ConnectError::NoWaylandLib) => {
                    eprintln!("skipped: libwayland-client is not installed");
                    return None;
                },
                Err(error) => panic!("{error}"),
            };
            let client = connection.new_event_queue::<Client>();
            let handle = client.handle();
            let winit = connection.new_event_queue::<WinitState>();
            let registry = connection.display().get_registry(&handle, ());
            let compositor: WlCompositor = registry.bind(1, 4, &handle, ());
            let seat: WlSeat = registry.bind(2, 5, &handle, ());
            let manager: WlDataDeviceManager = registry.bind(3, version, &handle, ());
            let device = manager.get_data_device(&seat, &handle, ());
            let surface = compositor.create_surface(&handle, ());

            let clipboard = ClipboardState::new(&connection, &winit.handle(), Some(manager), None);
            clipboard.add_seat(&seat, Some(device.clone()), &winit.handle());
            let mut fixture = Self {
                connection,
                compositor_end,
                client,
                _winit: winit,
                compositor,
                seat,
                device,
                surface,
                clipboard,
                events: Arc::default(),
            };
            fixture.requests();
            Some(fixture)
        }

        /// The requests sent since the last call.
        fn requests(&mut self) -> Vec<Request> {
            self.connection.flush().unwrap();
            let mut bytes = Vec::new();
            let mut chunk = [0; 4096];
            loop {
                match self.compositor_end.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(read) => bytes.extend_from_slice(&chunk[..read]),
                    Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                    Err(error) => panic!("{error}"),
                }
            }
            let words: Vec<u32> = bytes
                .chunks_exact(4)
                .map(|word| u32::from_ne_bytes(word.try_into().unwrap()))
                .collect();
            let mut requests = Vec::new();
            let mut rest = words.as_slice();
            while let [object, header, ..] = *rest {
                let (request, next) = rest.split_at((header >> 16) as usize / 4);
                requests.push(Request {
                    object,
                    opcode: header as u16,
                    words: request[2..].to_vec(),
                });
                rest = next;
            }
            requests
        }

        fn window(&self) -> WindowId {
            WindowId(make_wid(&self.surface))
        }

        fn button(&self, serial: u32, button: u32, pressed: bool) {
            self.clipboard.drags.pointer_button(
                &self.seat.id(),
                serial,
                button,
                pressed,
                Some((self.window(), &self.surface)),
            );
        }

        fn start(&self, mime_types: &[&str]) -> io::Result<()> {
            self.start_in(self.window(), mime_types)
        }

        fn start_in(&self, target_window: WindowId, mime_types: &[&str]) -> io::Result<()> {
            let events = Arc::clone(&self.events);
            self.clipboard.start_drag(DragSourceOptions {
                target_window,
                mime_types: mime_types.iter().map(|mime| (*mime).to_owned()).collect(),
                handler: Arc::new(move |event| events.lock().unwrap().push(event)),
            })
        }

        /// Presses the left button, starts a drag and returns its source.
        fn started(&self) -> WlDataSource {
            self.button(7, LEFT, true);
            self.start(&["image/png"]).unwrap();
            self.source()
        }

        /// The source of the drag started last.
        fn source(&self) -> WlDataSource {
            self.clipboard.drags.inner.lock().unwrap().drags.last().unwrap().source.clone()
        }

        /// Asks for the data as the compositor does, returning the reader's end of the pipe.
        fn ask(&self, source: &WlDataSource, mime: &str) -> std::fs::File {
            let (reader, writer) = pipe_with(PipeFlags::CLOEXEC).unwrap();
            self.clipboard.send(source, mime, writer.into());
            reader.into()
        }

        fn take_request(&self) -> DragDataRequest {
            match self.events.lock().unwrap().pop() {
                Some(DragSourceEvent::DataRequested(request)) => request,
                event => panic!("expected a request for data, got {event:?}"),
            }
        }

        /// The ends reported since the last call. Panics on any other event.
        fn take_ends(&self) -> Vec<DragSourceEnd> {
            let events = std::mem::take(&mut *self.events.lock().unwrap());
            events
                .into_iter()
                .map(|event| match event {
                    DragSourceEvent::Ended(end) => end,
                    event => panic!("expected the end of a drag, got {event:?}"),
                })
                .collect()
        }
    }

    fn read_all(mut pipe: std::fs::File) -> Vec<u8> {
        let mut bytes = Vec::new();
        pipe.read_to_end(&mut bytes).unwrap();
        bytes
    }

    fn start_drag_requests(fixture: &mut Fixture) -> Vec<Request> {
        let device = fixture.device.id().protocol_id();
        let mut requests = fixture.requests();
        requests.retain(|request| request.object == device && request.opcode == 0);
        requests
    }

    fn was_destroyed(fixture: &mut Fixture, source: u32) -> bool {
        fixture.requests().iter().any(|request| request.object == source && request.opcode == 1)
    }

    #[test]
    fn a_drag_starts_from_the_first_held_press_and_offers_the_types_in_order() {
        let Some(mut fixture) = Fixture::new() else { return };
        fixture.button(41, LEFT, true);
        // Another button and a key come after the press. The compositor's grab keeps its serial.
        fixture.button(42, RIGHT, true);
        fixture.button(43, RIGHT, false);
        fixture.clipboard.keyboard_key(&fixture.seat.id(), 44, fixture.window());
        fixture.start(&["image/svg+xml", "image/png"]).unwrap();

        let source = fixture.source().id().protocol_id();
        let surface = fixture.surface.id().protocol_id();
        let device = fixture.device.id().protocol_id();
        let requests = fixture.requests();
        let on_source: Vec<&Request> =
            requests.iter().filter(|request| request.object == source).collect();
        // `offer`, `offer`, `set_actions(copy)`.
        assert_eq!(on_source.iter().map(|request| request.opcode).collect::<Vec<_>>(), [0, 0, 2]);
        assert_eq!(on_source[0].text(), "image/svg+xml");
        assert_eq!(on_source[1].text(), "image/png");
        assert_eq!(on_source[2].words, [1]);
        // `start_drag(source, origin, no icon, serial)`, after the offers.
        let last = requests.last().unwrap();
        assert_eq!((last.object, last.opcode), (device, 0));
        assert_eq!(last.words, [source, surface, 0, 41]);
    }

    #[test]
    fn a_drag_needs_a_button_held_in_its_window() {
        let Some(mut fixture) = Fixture::new() else { return };
        let refused = |fixture: &Fixture| {
            fixture.start(&["image/png"]).unwrap_err().kind() == ErrorKind::InvalidInput
        };
        assert!(refused(&fixture), "nothing was pressed");

        fixture.button(1, LEFT, true);
        fixture.button(2, LEFT, false);
        assert!(refused(&fixture), "the button was released");

        fixture.button(3, LEFT, true);
        fixture.clipboard.drags.pointer_crossed(&fixture.seat.id());
        assert!(refused(&fixture), "the compositor took the pointer");

        fixture.clipboard.drags.pointer_button(&fixture.seat.id(), 4, LEFT, true, None);
        fixture.button(5, RIGHT, true);
        assert!(refused(&fixture), "the grab began on the decorations");
        fixture.button(6, RIGHT, false);
        fixture.button(7, LEFT, false);

        fixture.button(8, LEFT, true);
        let other = fixture.compositor.create_surface(&fixture.client.handle(), ());
        let error = fixture.start_in(WindowId(make_wid(&other)), &["image/png"]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidInput, "another window was pressed");

        fixture.clipboard.remove_window(fixture.window());
        assert!(refused(&fixture), "the window closed");

        assert!(start_drag_requests(&mut fixture).is_empty());
        assert!(fixture.take_ends().is_empty());

        // The closed window's button is never released. The next window is entered and pressed.
        fixture.surface = other;
        fixture.clipboard.drags.pointer_crossed(&fixture.seat.id());
        fixture.button(9, LEFT, true);
        fixture.start(&["image/png"]).unwrap();
        assert_eq!(start_drag_requests(&mut fixture)[0].words[3], 9);
    }

    #[test]
    fn a_press_starts_one_drag() {
        let Some(mut fixture) = Fixture::new() else { return };
        let source = fixture.started();
        let error = fixture.start(&["image/png"]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
        fixture.clipboard.source_cancelled(&source);
        fixture.button(8, LEFT, false);
        fixture.button(9, LEFT, true);
        fixture.start(&["image/png"]).unwrap();
        let serials: Vec<u32> =
            start_drag_requests(&mut fixture).iter().map(|request| request.words[3]).collect();
        assert_eq!(serials, [7, 9]);
    }

    #[test]
    fn the_seat_pressed_last_drags() {
        let Some(mut fixture) = Fixture::new() else { return };
        let seat = fixture.seat.clone();
        let handle = fixture.client.handle();
        let registry = fixture.connection.display().get_registry(&handle, ());
        let second: WlSeat = registry.bind(4, 5, &handle, ());
        let manager: WlDataDeviceManager = registry.bind(3, DND_ACTIONS_VERSION, &handle, ());
        let device = manager.get_data_device(&second, &handle, ());
        fixture.clipboard.add_seat(&second, Some(device), &fixture._winit.handle());
        for (seat, serial) in [(&second, 20), (&seat, 21)] {
            fixture.clipboard.drags.pointer_button(
                &seat.id(),
                serial,
                LEFT,
                true,
                Some((fixture.window(), &fixture.surface)),
            );
        }
        fixture.start(&["image/png"]).unwrap();
        // This reads only what was sent to the first seat's device.
        assert_eq!(start_drag_requests(&mut fixture)[0].words[3], 21);
        // The other seat's button has nothing to do with this drag.
        fixture.clipboard.drags.pointer_button(&second.id(), 22, LEFT, false, None);
        assert!(fixture.take_ends().is_empty());
    }

    #[test]
    fn mime_types_the_protocol_cannot_carry_are_rejected() {
        let Some(mut fixture) = Fixture::new() else { return };
        fixture.button(1, LEFT, true);
        let long = "a".repeat(MAX_MIME_TYPE_BYTES + 1);
        for mime_types in
            [&[][..], &[""], &["image/png\0"], &[long.as_str()], &["image/png", "image/png"]]
        {
            let error = fixture.start(mime_types).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidInput, "{mime_types:?}");
        }
        assert!(start_drag_requests(&mut fixture).is_empty());
        fixture.start(&[&long[1..]]).unwrap();
    }

    #[test]
    fn a_compositor_that_reports_no_end_of_drag_is_unsupported() {
        let Some(mut fixture) = Fixture::with_manager_version(2) else { return };
        fixture.button(1, LEFT, true);
        let error = fixture.start(&["image/png"]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported);
        assert!(start_drag_requests(&mut fixture).is_empty());
    }

    #[test]
    fn a_seat_without_a_data_device_is_unsupported() {
        let Some(fixture) = Fixture::new() else { return };
        fixture.clipboard.remove_seat(&fixture.seat.id());
        fixture.clipboard.add_seat(&fixture.seat, None, &fixture._winit.handle());
        fixture.button(1, LEFT, true);
        let error = fixture.start(&["image/png"]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported);
    }

    #[test]
    fn a_lost_connection_is_an_error_and_leaves_no_drag() {
        let Some(mut fixture) = Fixture::new() else { return };
        fixture.button(1, LEFT, true);
        // Closes the compositor's end.
        fixture.compositor_end = UnixStream::pair().unwrap().0;
        fixture.start(&["image/png"]).unwrap_err();
        fixture.button(2, LEFT, false);
        assert!(fixture.take_ends().is_empty());
    }

    #[test]
    fn requests_are_answered_later_from_another_thread() {
        let Some(fixture) = Fixture::new() else { return };
        let source = fixture.started();
        let before_drop = fixture.ask(&source, "image/png");
        let request = fixture.take_request();
        assert_eq!(request.mime_type(), "image/png");
        fixture.clipboard.drags.dropped(&source);
        let after_drop = fixture.ask(&source, "image/png");
        let second = fixture.take_request();

        // Larger than a pipe holds, so the writes wait for the reader.
        let data: Arc<[u8]> = (0..WRITE_CHUNK_BYTES * 3 + 5).map(|byte| byte as u8).collect();
        let shared = Arc::clone(&data);
        std::thread::spawn(move || {
            request.respond(Arc::clone(&shared)).unwrap();
            second.respond(shared).unwrap();
        });
        assert!(read_all(before_drop) == data[..]);
        assert!(read_all(after_drop) == data[..]);
        assert!(fixture.take_ends().is_empty());
    }

    #[test]
    fn a_request_without_an_answer_gets_no_data() {
        let Some(fixture) = Fixture::new() else { return };
        let source = fixture.started();
        let unanswered = fixture.ask(&source, "image/png");
        drop(fixture.take_request());
        assert!(read_all(unanswered).is_empty());
        // A type that was not offered is not passed on.
        let refused = fixture.ask(&source, "text/plain");
        assert!(fixture.events.lock().unwrap().is_empty());
        assert!(read_all(refused).is_empty());
    }

    #[test]
    fn waiting_requests_are_limited() {
        let Some(fixture) = Fixture::new() else { return };
        let source = fixture.started();
        let mut readers: Vec<_> =
            (0..MAX_LIVE_REQUESTS).map(|_| fixture.ask(&source, "image/png")).collect();
        let refused = fixture.ask(&source, "image/png");
        assert_eq!(fixture.events.lock().unwrap().len(), MAX_LIVE_REQUESTS);
        assert!(read_all(refused).is_empty());

        drop(fixture.take_request());
        readers.push(fixture.ask(&source, "image/png"));
        assert_eq!(fixture.events.lock().unwrap().len(), MAX_LIVE_REQUESTS);
    }

    #[test]
    fn a_taken_drop_ends_the_drag_once() {
        let Some(mut fixture) = Fixture::new() else { return };
        let source = fixture.started();
        let id = source.id().protocol_id();
        fixture.clipboard.drags.dropped(&source);
        // The pointer is back in our window before the other program has finished.
        fixture.button(10, LEFT, true);
        fixture.button(11, LEFT, false);
        assert!(fixture.take_ends().is_empty());
        assert!(!was_destroyed(&mut fixture, id));

        let reader = fixture.ask(&source, "image/png");
        let request = fixture.take_request();
        fixture.clipboard.drags.finished(&source);
        assert_eq!(fixture.take_ends(), [DragSourceEnd::Dropped]);
        assert!(was_destroyed(&mut fixture, id));
        // Data asked for before the end is still sent.
        assert!(!request.is_cancelled());
        request.respond(&b"late"[..]).unwrap();
        assert_eq!(read_all(reader), b"late");

        fixture.clipboard.drags.finished(&source);
        fixture.clipboard.source_cancelled(&source);
        assert!(fixture.take_ends().is_empty());
    }

    #[test]
    fn a_cancelled_drag_refuses_late_answers_and_stops_writing() {
        let Some(mut fixture) = Fixture::new() else { return };
        let source = fixture.started();
        let id = source.id().protocol_id();
        let writing = fixture.ask(&source, "image/png");
        let data = vec![1; 4 * 1024 * 1024];
        fixture.take_request().respond(data.clone()).unwrap();
        let waiting = fixture.ask(&source, "image/png");
        let request = fixture.take_request();
        assert!(!request.is_cancelled());

        fixture.clipboard.source_cancelled(&source);
        assert_eq!(fixture.take_ends(), [DragSourceEnd::Cancelled]);
        assert!(was_destroyed(&mut fixture, id));
        assert!(request.is_cancelled());
        assert_eq!(request.respond(&b"late"[..]).unwrap_err().kind(), ErrorKind::Interrupted);
        assert!(read_all(waiting).is_empty());
        assert!(read_all(writing).len() < data.len());
    }

    #[test]
    fn a_drag_the_compositor_never_started_ends_with_the_button() {
        let Some(mut fixture) = Fixture::new() else { return };
        let source = fixture.started();
        let id = source.id().protocol_id();
        // Another button of the same grab says nothing about the drag.
        fixture.button(8, RIGHT, true);
        fixture.button(9, RIGHT, false);
        assert!(fixture.take_ends().is_empty());
        fixture.button(10, LEFT, false);
        assert_eq!(fixture.take_ends(), [DragSourceEnd::Cancelled]);
        assert!(was_destroyed(&mut fixture, id));
    }

    #[test]
    fn losing_the_pointer_the_seat_the_window_or_the_loop_cancels_the_drag() {
        type End = fn(&mut Fixture);
        let ends: [(&str, End); 4] = [
            ("pointer", |fixture| fixture.clipboard.drags.pointer_removed(&fixture.seat.id())),
            ("seat", |fixture| fixture.clipboard.remove_seat(&fixture.seat.id())),
            ("window", |fixture| fixture.clipboard.remove_window(fixture.window())),
            ("loop", |fixture| {
                fixture.clipboard =
                    ClipboardState::new(&fixture.connection, &fixture._winit.handle(), None, None)
            }),
        ];
        for (lost, end) in ends {
            let Some(mut fixture) = Fixture::new() else { return };
            let source = fixture.started();
            end(&mut fixture);
            assert_eq!(fixture.take_ends(), [DragSourceEnd::Cancelled], "{lost}");
            assert!(was_destroyed(&mut fixture, source.id().protocol_id()), "{lost}");
        }
    }

    #[test]
    fn a_dropped_drag_outlives_its_pointer_window_and_seat() {
        let Some(fixture) = Fixture::new() else { return };
        let source = fixture.started();
        fixture.clipboard.drags.dropped(&source);
        fixture.clipboard.drags.pointer_removed(&fixture.seat.id());
        fixture.clipboard.remove_window(fixture.window());
        fixture.clipboard.remove_seat(&fixture.seat.id());
        let reader = fixture.ask(&source, "image/png");
        fixture.take_request().respond(&b"data"[..]).unwrap();
        assert_eq!(read_all(reader), b"data");
        fixture.clipboard.drags.finished(&source);
        assert_eq!(fixture.take_ends(), [DragSourceEnd::Dropped]);
    }

    #[test]
    fn the_handler_may_start_another_drag() {
        let Some(mut fixture) = Fixture::new() else { return };
        fixture.button(1, LEFT, true);
        let restarted = Arc::new(Mutex::new(None));
        let (clipboard, window) = (Arc::downgrade(&fixture.clipboard), fixture.window());
        let result = Arc::clone(&restarted);
        let options = |handler: DragSourceHandler| DragSourceOptions {
            target_window: window,
            mime_types: vec!["image/png".to_owned()],
            handler,
        };
        let again = options(Arc::new(|_| {}));
        let again = Mutex::new(Some(again));
        fixture
            .clipboard
            .start_drag(options(Arc::new(move |_| {
                let options = again.lock().unwrap().take().unwrap();
                *result.lock().unwrap() =
                    Some(clipboard.upgrade().unwrap().start_drag(options).is_ok());
            })))
            .unwrap();
        // The next press ends the drag that never started, and holds a new grab.
        fixture.clipboard.drags.pointer_crossed(&fixture.seat.id());
        fixture.button(2, LEFT, true);
        assert_eq!(*restarted.lock().unwrap(), Some(true));
        assert_eq!(start_drag_requests(&mut fixture).len(), 2);
    }
}
