use std::io;
use std::os::raw::*;
use std::path::{Path, PathBuf};
use std::str::Utf8Error;
use std::sync::Arc;

use percent_encoding::percent_decode;
use x11rb::protocol::xproto::{self, ConnectionExt};

use super::atoms::AtomName::None as DndNone;
use super::atoms::*;
use super::{util, CookieResultExt, X11Error, XConnection};

#[derive(Debug, Clone, Copy)]
pub enum DndState {
    Accepted,
    Rejected,
}

#[derive(Debug)]
pub enum DndDataParseError {
    EmptyData,
    InvalidUtf8(#[allow(dead_code)] Utf8Error),
    HostnameSpecified(#[allow(dead_code)] String),
    UnexpectedProtocol(#[allow(dead_code)] String),
    UnresolvablePath(#[allow(dead_code)] io::Error),
}

impl From<Utf8Error> for DndDataParseError {
    fn from(e: Utf8Error) -> Self {
        DndDataParseError::InvalidUtf8(e)
    }
}

impl From<io::Error> for DndDataParseError {
    fn from(e: io::Error) -> Self {
        DndDataParseError::UnresolvablePath(e)
    }
}

/// The one request for a drag's files: they come in an answer of their own, which may be after the
/// drop, after the drag left, or never.
#[derive(Debug, Default)]
pub struct Transfer {
    /// The window they were asked for, the time the request was made with, and the property the
    /// answer goes in.
    asked: Option<(xproto::Window, xproto::Timestamp, xproto::Atom)>,
    /// They were dropped before they came: the drop is made once they do.
    pub dropped: bool,
}

impl Transfer {
    /// Whether to ask for the files now: once a drag, as each answer reports them again.
    pub fn ask(
        &mut self,
        window: xproto::Window,
        time: xproto::Timestamp,
        property: xproto::Atom,
    ) -> bool {
        let first = self.asked.is_none();
        self.asked.get_or_insert((window, time, property));
        first
    }

    /// Whether the files were asked for and haven't come yet.
    pub fn is_waiting(&self) -> bool {
        self.asked.is_some()
    }

    /// Whether an answer is to this drag's request, not to one before it. Each request has one
    /// answer. It names the request's property, or none when the source couldn't give the files;
    /// some sources leave out the time.
    pub fn take_answer(
        &mut self,
        window: xproto::Window,
        time: xproto::Timestamp,
        property: xproto::Atom,
    ) -> bool {
        let ours = self.asked.is_some_and(|(of, at, into)| {
            let given = property == into && (time == at || time == x11rb::CURRENT_TIME);
            let refused = property == x11rb::NONE && time == at;
            of == window && (given || refused)
        });
        if ours {
            self.asked = None;
        }
        ours
    }
}

/// How many requests in a row have a property of their own.
const PROPERTIES: usize = 8;

pub struct Dnd {
    xconn: Arc<XConnection>,
    // Populated by XdndEnter event handler
    pub version: Option<c_long>,
    pub type_list: Option<Vec<xproto::Atom>>,
    // Populated by XdndPosition event handler
    pub source_window: Option<xproto::Window>,
    // Populated by SelectionNotify event handler (triggered by XdndPosition event handler)
    pub result: Option<Result<Vec<PathBuf>, DndDataParseError>>,
    pub transfer: Transfer,
    /// Where the answers go, in turn: in one property, the late answer to a cancelled drag could
    /// replace the next drag's before it's read.
    properties: [xproto::Atom; PROPERTIES],
    requests: usize,
}

impl Dnd {
    pub fn new(xconn: Arc<XConnection>) -> Result<Self, X11Error> {
        let mut properties = [x11rb::NONE; PROPERTIES];
        for (i, property) in properties.iter_mut().enumerate() {
            let name = format!("_WINIT_DND_FILES_{i}");
            *property = xconn.xcb_connection().intern_atom(false, name.as_bytes())?.reply()?.atom;
        }
        Ok(Dnd {
            xconn,
            version: None,
            type_list: None,
            source_window: None,
            result: None,
            transfer: Transfer::default(),
            properties,
            requests: 0,
        })
    }

    pub fn reset(&mut self) {
        self.version = None;
        self.type_list = None;
        self.source_window = None;
        self.result = None;
        self.transfer = Transfer::default();
    }

    pub unsafe fn send_status(
        &self,
        this_window: xproto::Window,
        target_window: xproto::Window,
        state: DndState,
    ) -> Result<(), X11Error> {
        let atoms = self.xconn.atoms();
        let (accepted, action) = match state {
            DndState::Accepted => (1, atoms[XdndActionPrivate]),
            DndState::Rejected => (0, atoms[DndNone]),
        };
        self.xconn
            .send_client_msg(target_window, target_window, atoms[XdndStatus] as _, None, [
                this_window,
                accepted,
                0,
                0,
                action as _,
            ])?
            .ignore_error();

        Ok(())
    }

    pub unsafe fn send_finished(
        &self,
        this_window: xproto::Window,
        target_window: xproto::Window,
        state: DndState,
    ) -> Result<(), X11Error> {
        let atoms = self.xconn.atoms();
        let (accepted, action) = match state {
            DndState::Accepted => (1, atoms[XdndActionPrivate]),
            DndState::Rejected => (0, atoms[DndNone]),
        };
        self.xconn
            .send_client_msg(target_window, target_window, atoms[XdndFinished] as _, None, [
                this_window,
                accepted,
                action as _,
                0,
                0,
            ])?
            .ignore_error();

        Ok(())
    }

    pub unsafe fn get_type_list(
        &self,
        source_window: xproto::Window,
    ) -> Result<Vec<xproto::Atom>, util::GetPropertyError> {
        let atoms = self.xconn.atoms();
        self.xconn.get_property(
            source_window,
            atoms[XdndTypeList],
            xproto::Atom::from(xproto::AtomEnum::ATOM),
        )
    }

    /// Ask for the drag's files, unless they were asked for already.
    pub unsafe fn convert_selection(&mut self, window: xproto::Window, time: xproto::Timestamp) {
        let property = self.properties[self.requests % PROPERTIES];
        if !self.transfer.ask(window, time, property) {
            return;
        }
        self.requests = self.requests.wrapping_add(1);
        let atoms = self.xconn.atoms();
        self.xconn
            .xcb_connection()
            .convert_selection(window, atoms[XdndSelection], atoms[TextUriList], property, time)
            .expect_then_ignore_error("Failed to send XdndSelection event")
    }

    pub unsafe fn read_data(
        &self,
        window: xproto::Window,
        property: xproto::Atom,
    ) -> Result<Vec<c_uchar>, util::GetPropertyError> {
        let atoms = self.xconn.atoms();
        self.xconn.get_property(window, property, atoms[TextUriList])
    }

    pub fn parse_data(&self, data: &mut [c_uchar]) -> Result<Vec<PathBuf>, DndDataParseError> {
        if !data.is_empty() {
            let mut path_list = Vec::new();
            let decoded = percent_decode(data).decode_utf8()?.into_owned();
            for uri in decoded.split("\r\n").filter(|u| !u.is_empty()) {
                // The format is specified as protocol://host/path
                // However, it's typically simply protocol:///path
                let path_str = if uri.starts_with("file://") {
                    let path_str = uri.replace("file://", "");
                    if !path_str.starts_with('/') {
                        // A hostname is specified
                        // Supporting this case is beyond the scope of my mental health
                        return Err(DndDataParseError::HostnameSpecified(path_str));
                    }
                    path_str
                } else {
                    // Only the file protocol is supported
                    return Err(DndDataParseError::UnexpectedProtocol(uri.to_owned()));
                };

                let path = Path::new(&path_str).canonicalize()?;
                path_list.push(path);
            }
            Ok(path_list)
        } else {
            Err(DndDataParseError::EmptyData)
        }
    }
}

#[cfg(test)]
mod tests {
    use x11rb::{CURRENT_TIME, NONE};

    use super::Transfer;

    #[test]
    fn files_are_asked_for_once_a_drag() {
        let mut transfer = Transfer::default();
        assert!(transfer.ask(1, 10, 100));
        assert!(!transfer.ask(1, 11, 101));
        assert!(transfer.is_waiting());
        // It's the first request that's answered, once.
        assert!(!transfer.take_answer(1, 11, 101));
        assert!(transfer.take_answer(1, 10, 100));
        assert!(!transfer.is_waiting());
        assert!(!transfer.take_answer(1, 10, 100));
    }

    #[test]
    fn an_answer_to_another_drag_is_not_this_ones() {
        // The drag left before its files came: nothing is waiting for them.
        assert!(!Transfer::default().take_answer(1, 10, 100));
        // Or it went on to another window, or another drag began.
        let mut transfer = Transfer::default();
        transfer.ask(2, 20, 101);
        assert!(!transfer.take_answer(1, 10, 100));
        assert!(!transfer.take_answer(2, 10, 100));
        // It's known by its property when it has no time, and by its time when it has no property.
        assert!(!transfer.take_answer(2, CURRENT_TIME, 100));
        assert!(!transfer.take_answer(2, 10, NONE));
        assert!(!transfer.take_answer(2, CURRENT_TIME, NONE));
        assert!(transfer.is_waiting());
        assert!(transfer.take_answer(2, CURRENT_TIME, 101));
        transfer.ask(2, 30, 102);
        assert!(transfer.take_answer(2, 30, NONE));
    }
}
