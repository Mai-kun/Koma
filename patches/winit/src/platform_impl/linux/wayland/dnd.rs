//! Native Wayland drag-and-drop (`wl_data_device_manager`).
//!
//! Upstream winit 0.30.x does not implement `HoveredFile`/`DroppedFile` on
//! Wayland (winit 0.30.13 never emits them; see winit#3680), which made
//! drag-and-drop from file managers (Dolphin, Nautilus) silently dead on
//! native Wayland. This module fills the gap on top of
//! `smithay-client-toolkit`'s data device manager, which winit already
//! depends on.
//!
//! Protocol handling:
//! - On `enter` the drag offer is accepted for `text/uri-list` only, and the
//!   DnD action is **strictly `Copy`** (`set_actions(Copy, Copy)` + repeated
//!   accept feedback on `motion`/`source_actions`/`selected_action`). `Move`
//!   is never negotiated so file managers copy instead of moving/removing
//!   the dropped file.
//! - The offer's `ReadPipe` is read **asynchronously** via a calloop
//!   `Generic` source (`O_NONBLOCK`, level-triggered): blocking the event
//!   loop on the pipe could deadlock against the dragging application.
//! - A fast throw (drop before the pipe reached EOF) does not lose the file:
//!   `DroppedFile` is deferred until the pipe is fully drained (`EOF`), then
//!   emitted with the parsed URI list.
//! - Events emitted: [`WindowEvent::HoveredFile`] once the first complete
//!   `file://` URI is parsed, [`WindowEvent::HoveredFileCancelled`] on a
//!   `leave` without drop, [`WindowEvent::DroppedFile`] per file on drop.
//!
//! Selection offers (plain clipboard) are intentionally untouched here:
//! winit 0.30 does not implement Wayland clipboard through
//! `wl_data_device_manager`, and applications are expected to keep using
//! external clipboard solutions.

use std::io::{ErrorKind, Read};
use std::os::fd::AsFd;
use std::path::PathBuf;
#[cfg(test)]
use std::path::Path;

use ahash::AHashMap;
use sctk::data_device_manager::data_device::{DataDevice, DataDeviceHandler};
use sctk::data_device_manager::data_offer::{DataOfferHandler, DragOffer};
use sctk::data_device_manager::data_source::DataSourceHandler;
use sctk::data_device_manager::{DataDeviceManagerState, ReadPipe};
use sctk::reexports::calloop::{PostAction, RegistrationToken};
use sctk::reexports::client::protocol::wl_data_source::WlDataSource;
use sctk::data_device_manager::WritePipe;
use sctk::reexports::client::backend::ObjectId;
use sctk::reexports::client::protocol::wl_data_device::WlDataDevice;
use sctk::reexports::client::protocol::wl_data_device_manager::DndAction;
use sctk::reexports::client::protocol::wl_seat::WlSeat;
use sctk::reexports::client::protocol::wl_surface::WlSurface;
use sctk::reexports::client::{Connection, Proxy, QueueHandle};
use tracing::{debug, trace, warn};

use crate::event::WindowEvent;
use crate::platform_impl::wayland::WindowId;

use super::state::WinitState;

/// The only MIME type this backend accepts for drag-and-drop.
const URI_LIST_MIME: &str = "text/uri-list";

/// Per-seat data devices, plus the state of the active drag.
#[derive(Debug, Default)]
pub struct DndState {
    /// The data device manager, if the compositor advertises
    /// `wl_data_device_manager`.
    pub(crate) data_device_manager: Option<DataDeviceManagerState>,

    /// One data device per seat (for DnD originating on any seat).
    data_devices: AHashMap<ObjectId, DataDevice>,

    /// The active drag session, if any.
    drag: Option<DragState>,

    /// The calloop registration of the async pipe reader, if reading.
    reader: Option<RegistrationToken>,
}

/// The state of a single drag-and-drop session.
#[derive(Debug)]
struct DragState {
    /// The window under the drag.
    window_id: WindowId,
    /// The `enter` serial (required by `accept`).
    serial: u32,
    /// The SCTK handle of the offer (accept/receive/finish).
    offer: DragOffer,
    /// `text/uri-list` was found and accepted (the mime list itself must not
    /// be re-read inside the offer action callbacks: SCTK calls them while
    /// holding the offer's inner mutex — see `source_actions`).
    accepted_uri: bool,
    /// `HoveredFile` has been emitted.
    hovered_emitted: bool,
    /// `drop_performed` has been received.
    dropped: bool,
    /// The pipe has been fully drained.
    eof: bool,
    /// `DroppedFile` has been emitted (or the drag was cancelled).
    finished: bool,
    /// The bytes accumulated so far.
    bytes: Vec<u8>,
}

impl DndState {
    /// Bind the data device manager and initialize data devices for the
    /// already-seen seats. Missing protocol support is non-fatal.
    pub(crate) fn new(
        globals: &sctk::reexports::client::globals::GlobalList,
        queue_handle: &QueueHandle<WinitState>,
    ) -> Self {
        let mut this = Self::default();

        match DataDeviceManagerState::bind(globals, queue_handle) {
            Ok(manager) => this.data_device_manager = Some(manager),
            Err(error) => {
                warn!("failed to bind wl_data_device_manager, Wayland DnD is unavailable: {error}");
                return this;
            },
        };

        this
    }

    /// Create a data device for a (new or pre-existing) seat.
    pub(crate) fn init_seat(&mut self, queue_handle: &QueueHandle<WinitState>, seat: &WlSeat) {
        let Some(manager) = self.data_device_manager.as_ref() else {
            return;
        };
        let device = manager.get_data_device(queue_handle, seat);
        self.data_devices.insert(seat.id(), device);
    }

    /// Drop the data device of a removed seat.
    pub(crate) fn remove_seat(&mut self, seat_id: &ObjectId) {
        self.data_devices.remove(seat_id);
    }
}

impl WinitState {
    /// Cancel the current drag (no drop): stop reading, notify the user.
    fn dnd_cancel(&mut self, notify_cancelled: bool) {
        if let Some(token) = self.dnd.reader.take() {
            self.loop_handle.remove(token);
        }

        if let Some(drag) = self.dnd.drag.take() {
            if notify_cancelled && drag.hovered_emitted {
                self.events_sink
                    .push_window_event(WindowEvent::HoveredFileCancelled, drag.window_id);
            }
        }
    }

    /// Emit `DroppedFile` if the drag was dropped and its data is fully read.
    fn dnd_maybe_emit_dropped(&mut self) {
        let Some(drag) = self.dnd.drag.as_mut() else {
            return;
        };
        if !drag.dropped || !drag.eof || drag.finished {
            return;
        }
        drag.finished = true;

        let paths = parse_uri_list(&drag.bytes);
        let window_id = drag.window_id;
        debug!("wayland DnD: drop complete, {} file(s)", paths.len());
        for path in paths {
            self.events_sink
                .push_window_event(WindowEvent::DroppedFile(path), window_id);
        }
    }

    /// (Re-)negotiate the `Copy` action and the `text/uri-list` acceptance on
    /// the active drag offer, and start the async pipe read once the mime
    /// type is available.
    ///
    /// Called on `enter`, `motion` and whenever the source advertises new
    /// actions; the mime types themselves may arrive AFTER `enter`
    /// (`wl_data_offer.source` events), so the acceptance and the read are
    /// re-tried on every synchronization point.
    fn dnd_sync_offer(&mut self) {
        let Some(drag) = self.dnd.drag.as_mut() else {
            return;
        };

        let mime = drag
            .offer
            .with_mime_types(|types| types.iter().find(|t| t.as_str() == URI_LIST_MIME).cloned());
        match mime {
            Some(mime) => {
                // Strictly Copy: never let the source move/delete the file.
                drag.offer.set_actions(DndAction::Copy, DndAction::Copy);
                drag.offer.accept_mime_type(drag.serial, Some(mime));
                drag.accepted_uri = true;
            },
            None => {
                drag.offer.accept_mime_type(drag.serial, None);
            },
        }
    }

    /// Ensure the async pipe reader is running for the active drag (no-op
    /// once spawned or after EOF).
    fn dnd_ensure_reader(&mut self) {
        let Some(drag) = self.dnd.drag.as_ref() else {
            return;
        };
        // Уже читаем (или дочитали): повторный receive на том же оффере
        // порождал бы второй источник чтения.
        if self.dnd.reader.is_some() || drag.eof {
            return;
        }
        let has_uri = drag
            .offer
            .with_mime_types(|types| types.iter().any(|t| t.as_str() == URI_LIST_MIME));
        if !has_uri {
            trace!("wayland DnD: no {} on the offer yet", URI_LIST_MIME);
            return;
        }
        match drag.offer.receive(URI_LIST_MIME.to_string()) {
            Ok(pipe) => {
                trace!("wayland DnD: pipe requested, spawning reader");
                self.dnd_spawn_reader(pipe);
            },
            Err(error) => {
                warn!("wayland DnD: failed to request {} data: {error}", URI_LIST_MIME)
            },
        }
    }

    /// Spawn an async calloop reader for the drag offer's pipe.
    ///
    /// `ReadPipe` is itself a calloop `EventSource` when SCTK's `calloop`
    /// feature is on (winit enables it). The pipe is switched to non-blocking
    /// and the source is level-triggered, so it keeps firing while data is
    /// available; EOF unregisters the source.
    fn dnd_spawn_reader(&mut self, pipe: ReadPipe) {
        // O_NONBLOCK on the read end (F_SETFL affects only this pipe
        // description; the dragging application's write end is unaffected).
        if let Err(error) = set_nonblocking(&pipe) {
            warn!("wayland DnD: failed to set the pipe non-blocking: {error}");
        }

        // NOTE: `Ok(PostAction::Continue)` — calloop 0.13 требует
        // `Result<PostAction, _>` от колбэка источника.
        match self.loop_handle.insert_source(
            pipe,
            // `file`: `&mut NoIoDrop<std::fs::File>` — чтение через ссылку
            // (`Read` реализован для `&File`); DerefMut у обёртки отсутствует
            // намеренно: fd нельзя дропнуть внутри колбэка.
            |_event, file, state: &mut WinitState| {
                state.dnd_read_pipe(&**file);
                // ReadPipe::Ret — сам PostAction (не Result, в отличие от
                // обобщённого Generic).
                PostAction::Continue
            },
        ) {
            Ok(token) => self.dnd.reader = Some(token),
            Err(error) => {
                warn!("wayland DnD: failed to register the pipe reader: {}", error.error);
            },
        }
    }

    /// Drain the drag pipe into the active drag state (called by calloop).
    fn dnd_read_pipe(&mut self, mut pipe: &std::fs::File) {
        // The drag may have been cancelled/replaced while the source was
        // registered; the source is removed eagerly, this is just a guard.
        let Some(drag) = self.dnd.drag.as_mut() else {
            return;
        };
        if drag.eof {
            return;
        }

        let mut buf = [0u8; 4096];
        let mut eof = false;
        loop {
            match pipe.read(&mut buf) {
                Ok(0) => {
                    eof = true;
                    break;
                },
                Ok(n) => {
                    trace!("wayland DnD: read {n} bytes");
                    drag.bytes.extend_from_slice(&buf[..n]);
                },
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => {
                    warn!("wayland DnD: pipe read failed: {error}");
                    eof = true;
                    break;
                },
            }
        }

        // Emit HoveredFile as soon as the first URI is fully parsed, mirroring
        // the X11 backend semantics (feedback before the actual drop).
        if !drag.hovered_emitted && !drag.finished {
            if let Some(path) = first_file_uri(&drag.bytes) {
                drag.hovered_emitted = true;
                trace!("wayland DnD: hovering {}", path.display());
                let window_id = drag.window_id;
                self.events_sink
                    .push_window_event(WindowEvent::HoveredFile(path), window_id);
            }
        }

        if eof {
            drag.eof = true;
            // The source is level-triggered on a closed fd: unregister it.
            if let Some(token) = self.dnd.reader.take() {
                self.loop_handle.remove(token);
            }
            // A fast throw may have dropped before EOF: emit now.
            self.dnd_maybe_emit_dropped();
        }
    }
}

impl DataDeviceHandler for WinitState {
    fn enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        data_device: &WlDataDevice,
        _x: f64,
        _y: f64,
        surface: &WlSurface,
    ) {
        let window_id = super::make_wid(surface);
        if !self.windows.get_mut().contains_key(&window_id) {
            return;
        }

        // A stale session (drop without EOF) is cancelled by a new enter.
        self.dnd_cancel(false);

        let Some(offer) =
            data_device.data::<sctk::data_device_manager::data_device::DataDeviceData>().and_then(|data| data.drag_offer())
        else {
            return;
        };
        debug!("wayland DnD: enter on window {window_id:?}");

        let serial = offer.serial;
        self.dnd.drag = Some(DragState {
            window_id,
            serial,
            offer,
            accepted_uri: false,
            hovered_emitted: false,
            dropped: false,
            eof: false,
            finished: false,
            bytes: Vec::new(),
        });
        trace!("wayland DnD: enter: state stored");
        self.dnd_sync_offer();
        trace!("wayland DnD: enter: offer accepted (Copy)");
        // Preemptively read the URI list (allowed before the drop), so that
        // HoveredFile can be emitted and the drop completes without latency.
        // The mime types may not have arrived yet: motion/action events
        // re-run this until the pipe is spawned.
        self.dnd_ensure_reader();
        trace!("wayland DnD: enter: reader ensured");
    }

    fn leave(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _data_device: &WlDataDevice) {
        let Some(drag) = self.dnd.drag.as_ref() else {
            return;
        };
        if drag.dropped {
            // The drag session ended after a successful drop; DroppedFile is
            // owned by the EOF path now (a fast throw finishes on EOF).
            trace!("wayland DnD: leave after drop, deferring to the EOF path");
        } else {
            debug!("wayland DnD: drag cancelled");
            self.dnd_cancel(true);
        }
    }

    fn motion(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _data_device: &WlDataDevice,
        _x: f64,
        _y: f64,
    ) {
        // Acceptance feedback for the compositor/source on every motion; the
        // mime types may have arrived after `enter` — retry the read too.
        self.dnd_sync_offer();
        self.dnd_ensure_reader();
    }

    fn selection(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _data_device: &WlDataDevice,
    ) {
        // Clipboard selection offers are not handled here (winit 0.30 has no
        // Wayland clipboard through the data device); keeping this empty does
        // not affect the existing clipboard handling.
    }

    fn drop_performed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _data_device: &WlDataDevice,
    ) {
        debug!("wayland DnD: drop performed");
        if let Some(drag) = self.dnd.drag.as_mut() {
            drag.dropped = true;
        }
        // Emit right away if the data is already fully read; otherwise the
        // EOF path emits DroppedFile (a fast throw does not lose the file).
        self.dnd_maybe_emit_dropped();
    }
}

/// winit never acts as a drag/copy **source** on Wayland (no clipboard API in
/// 0.30); the empty impl only satisfies the dispatch bounds of the delegate.
impl DataSourceHandler for WinitState {
    fn accept_mime(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _source: &WlDataSource,
        _mime: Option<String>,
    ) {
    }

    fn send_request(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _source: &WlDataSource,
        _mime: String,
        _pipe: WritePipe,
    ) {
    }

    fn cancelled(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _source: &WlDataSource) {}

    fn dnd_dropped(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _source: &WlDataSource) {}

    fn dnd_finished(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _source: &WlDataSource) {}

    fn action(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _source: &WlDataSource,
        _action: DndAction,
    ) {
    }
}

impl DataOfferHandler for WinitState {
    fn source_actions(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        offer: &mut DragOffer,
        _actions: DndAction,
    ) {
        // DEADLOCK HAZARD: SCTK dispatches this event while holding the
        // offer's `DataDeviceOfferInner` mutex, so anything that reads the
        // mime list (`with_mime_types`/`receive`/`drag_offer`) would re-lock
        // the same mutex on this thread and hang the event loop forever.
        // Only repeat lock-free requests: action negotiation + acceptance
        // (the mime list is re-checked on `enter`/`motion`, which SCTK calls
        // with no locks held).
        let Some(drag) = self.dnd.drag.as_mut() else {
            return;
        };
        if drag.accepted_uri {
            offer.set_actions(DndAction::Copy, DndAction::Copy);
            offer.accept_mime_type(drag.serial, Some(URI_LIST_MIME.to_string()));
        }
    }

    fn selected_action(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        offer: &mut DragOffer,
        _actions: DndAction,
    ) {
        // Same as `source_actions`: SCTK holds the offer's inner mutex here.
        let Some(drag) = self.dnd.drag.as_mut() else {
            return;
        };
        if drag.accepted_uri {
            offer.set_actions(DndAction::Copy, DndAction::Copy);
            offer.accept_mime_type(drag.serial, Some(URI_LIST_MIME.to_string()));
        }
    }
}

/// Switch the pipe read end to non-blocking (`F_SETFL O_NONBLOCK`).
fn set_nonblocking(pipe: &ReadPipe) -> std::io::Result<()> {
    use rustix::fs::{fcntl_getfl, fcntl_setfl, OFlags};

    let flags = fcntl_getfl(pipe.as_fd()).map_err(std::io::Error::from)?;
    fcntl_setfl(pipe.as_fd(), flags | OFlags::NONBLOCK).map_err(std::io::Error::from)
}

/// The first complete `file://` URI from a (possibly partial) URI list.
fn first_file_uri(bytes: &[u8]) -> Option<PathBuf> {
    let text = std::str::from_utf8(bytes).ok()?;
    let (complete, _) = text.rsplit_once('\n')?;
    complete.lines().find_map(uri_to_path)
}

/// Parse the whole URI list: `file://` URIs only, `#` comments skipped.
fn parse_uri_list(bytes: &[u8]) -> Vec<PathBuf> {
    let Ok(text) = std::str::from_utf8(bytes) else { return Vec::new() };
    text.lines().filter_map(uri_to_path).collect()
}

/// Convert a single URI line to a local path (`None` for non-file URIs).
fn uri_to_path(line: &str) -> Option<PathBuf> {
    let line = line.trim().trim_end_matches('\r');
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let rest = line.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    if !rest.starts_with('/') {
        return None;
    }
    percent_decode(rest).map(PathBuf::from)
}

/// Minimal percent-decoding for URI paths (`%XX` -> byte; invalid sequences
/// are kept as-is).
fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]));
            if let (Some(hi), Some(lo)) = hex {
                out.push(hi * 16 + lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok().filter(|s| !s.contains('\0'))
}

/// Hex digit value, `None` for non-hex characters.
fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_list_parsing() {
        let list = b"# comment\r\nfile:///tmp/some%20file.mp4\r\nhttp://example.com/x\r\n\r\nfile://localhost/tmp/b.mkv";
        let paths = parse_uri_list(list);
        assert_eq!(paths.len(), 2, "http:// and comments are skipped");
        assert_eq!(paths[0], Path::new("/tmp/some file.mp4"));
        assert_eq!(paths[1], Path::new("/tmp/b.mkv"));
    }

    #[test]
    fn partial_list_first_uri() {
        // HoveredFile fires on the first complete line of a partial read.
        let partial = b"# dolphin\r\nfile:///home/u/vid%2Feo.mkv\r\nfile:///incomplete";
        let first = first_file_uri(partial).expect("first complete uri parsed");
        assert_eq!(first, Path::new("/home/u/vid/eo.mkv"));
    }

    #[test]
    fn local_utf8_only() {
        assert!(parse_uri_list(b"file://remote/tmp/x\nfile:///tmp/%ff\n").is_empty());
        assert!(parse_uri_list(b"file:///tmp/\xff").is_empty());
        assert!(first_file_uri(b"file:///tmp/partial").is_none());
    }

    #[test]
    fn invalid_escapes_kept_verbatim() {
        assert_eq!(percent_decode("/a%zzb").unwrap(), "/a%zzb");
        assert_eq!(percent_decode("/a%2").unwrap(), "/a%2");
        assert_eq!(percent_decode("/100%25.mkv").unwrap(), "/100%.mkv");
    }
}
