//! Native Wayland drag-and-drop (drop-in, drag-out, and cross-window) via
//! `wl_data_device` attached to eframe's `wl_display`.

use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::io::{Read as _, Write as _};
use std::os::fd::{AsFd as _, AsRawFd as _};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, OnceLock, PoisonError};

use wayland_client::backend::{Backend, ObjectId};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_data_device::{self, WlDataDevice};
use wayland_client::protocol::wl_data_device_manager::{DndAction, WlDataDeviceManager};
use wayland_client::protocol::wl_data_offer::{self, WlDataOffer};
use wayland_client::protocol::wl_data_source::{self, WlDataSource};
use wayland_client::protocol::wl_pointer::{self, WlPointer};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::{self, WlSeat};
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy as _, QueueHandle, WEnum};

use crate::app::file_ops::{ExternalHover, PendingExternalDrop};

const URI_LIST_MIME: &str = "text/uri-list";
const PLAIN_TEXT_MIME: &str = "text/plain;charset=utf-8";
const BTN_LEFT: u32 = 0x110;

enum WorkerCmd {
    StartDrag(Vec<PathBuf>),
    FinishOffer(ObjectId),
}

struct WorkerHandle {
    tx: Sender<WorkerCmd>,
    wake: Mutex<std::io::PipeWriter>,
}

static WORKER: OnceLock<Option<WorkerHandle>> = OnceLock::new();
static AVAILABLE: AtomicBool = AtomicBool::new(false);
static HOVER: Mutex<Option<ExternalHover>> = Mutex::new(None);
static DROPS: Mutex<VecDeque<PendingExternalDrop>> = Mutex::new(VecDeque::new());

/// Initializes the Wayland drag-and-drop worker once using eframe's `wl_display` pointer.
pub fn init(display_ptr: *mut c_void, ctx: egui::Context) {
    let addr = display_ptr as usize;
    let _ = WORKER.get_or_init(|| {
        if addr == 0 {
            return None;
        }
        let (tx, rx) = mpsc::channel();
        let (wake_read, wake_write) = std::io::pipe().ok()?;
        let (ready_tx, ready_rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("lwa_fm_wayland_dnd".to_owned())
            .spawn(move || {
                run_worker(addr as *mut c_void, ctx, &rx, wake_read, &ready_tx);
            })
            .ok()?;
        let ok = ready_rx.recv().unwrap_or(false);
        AVAILABLE.store(ok, Ordering::Release);
        ok.then(|| WorkerHandle {
            tx,
            wake: Mutex::new(wake_write),
        })
    });
}

/// Whether Wayland native drag-and-drop initialized cleanly.
pub fn is_available() -> bool {
    AVAILABLE.load(Ordering::Acquire)
}

/// Current external drag hover position and action, if over a `DirFleet` surface.
pub fn hover_state() -> Option<ExternalHover> {
    *HOVER.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Pops the oldest completed incoming Wayland file drop, if any.
pub fn take_next_drop() -> Option<PendingExternalDrop> {
    DROPS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .pop_front()
}

/// Starts a Wayland drag offering `paths` as `text/uri-list`.
pub fn start_drag(paths: &[PathBuf]) -> anyhow::Result<()> {
    let Some(Some(handle)) = WORKER.get() else {
        anyhow::bail!("Wayland drag-and-drop isn't available");
    };
    send_cmd(handle, WorkerCmd::StartDrag(paths.to_vec()))
}

fn send_cmd(handle: &WorkerHandle, cmd: WorkerCmd) -> anyhow::Result<()> {
    handle
        .tx
        .send(cmd)
        .map_err(|_| anyhow::anyhow!("Wayland drag-and-drop worker stopped"))?;
    let mut wake = handle.wake.lock().unwrap_or_else(PoisonError::into_inner);
    let _ = wake.write(&[1]);
    drop(wake);
    Ok(())
}

fn send_finish(offer_id: ObjectId) {
    if let Some(Some(handle)) = WORKER.get() {
        let _ = send_cmd(handle, WorkerCmd::FinishOffer(offer_id));
    }
}

/// Encodes `paths` as an CRLF-separated RFC 2483 `text/uri-list`.
fn encode_uri_list(paths: &[PathBuf]) -> Vec<u8> {
    let mut out = String::new();
    for path in paths {
        out.push_str(&crate::linux_tools::file_uri(path));
        out.push_str("\r\n");
    }
    out.into_bytes()
}

/// Parses an incoming `text/uri-list` payload into local file paths.
fn decode_uri_list(bytes: &[u8]) -> Vec<PathBuf> {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(crate::linux_tools::decode_file_uri)
        .collect()
}

#[allow(unsafe_code)]
fn connect_foreign_display(display_ptr: *mut c_void) -> Connection {
    // SAFETY: `display_ptr` comes from eframe's live Wayland `DisplayHandle`, which
    // outlives this process's event loop.
    let backend = unsafe { Backend::from_foreign_display(display_ptr.cast()) };
    Connection::from_backend(backend)
}

#[allow(unsafe_code)]
fn poll_two_fds(wayland_fd: i32, wake_fd: i32) -> (bool, bool) {
    let mut fds = [
        libc::pollfd {
            fd: wayland_fd,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: wake_fd,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    // SAFETY: `fds` is a valid 2-element stack array and both fds stay open for the call.
    let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
    if ready <= 0 {
        return (false, false);
    }
    let readable = |revents: i16| revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP) != 0;
    (readable(fds[0].revents), readable(fds[1].revents))
}

struct OfferData {
    offer: WlDataOffer,
    mimes: Vec<String>,
    selected_action: DndAction,
}

struct ActiveOffer {
    id: ObjectId,
    pos: egui::Pos2,
}

struct DndState {
    ctx: egui::Context,
    ddm: WlDataDeviceManager,
    data_device: WlDataDevice,
    last_surface: Option<WlSurface>,
    last_press_serial: Option<u32>,
    offers: HashMap<ObjectId, OfferData>,
    active_offer: Option<ActiveOffer>,
    sources: HashMap<ObjectId, (WlDataSource, Vec<u8>)>,
}

impl DndState {
    fn clear_hover(&self) {
        let mut hover = HOVER.lock().unwrap_or_else(PoisonError::into_inner);
        if hover.take().is_some() {
            drop(hover);
            self.ctx.request_repaint();
        }
    }

    fn set_hover(&self, pos: egui::Pos2, moving: bool) {
        let mut hover = HOVER.lock().unwrap_or_else(PoisonError::into_inner);
        *hover = Some(ExternalHover { pos, moving });
        drop(hover);
        self.ctx.request_repaint();
    }

    fn start_drag(&mut self, qh: &QueueHandle<Self>, paths: &[PathBuf]) {
        if paths.is_empty() {
            return;
        }
        let (Some(surface), Some(serial)) = (&self.last_surface, self.last_press_serial) else {
            log::warn!("Wayland drag skipped: no active pointer press");
            return;
        };
        let payload = encode_uri_list(paths);
        let source = self.ddm.create_data_source(qh, ());
        source.offer(URI_LIST_MIME.to_owned());
        source.offer(PLAIN_TEXT_MIME.to_owned());
        if source.version() >= 3 {
            source.set_actions(DndAction::Copy | DndAction::Move);
        }
        self.data_device
            .start_drag(Some(&source), surface, None, serial);
        self.sources.insert(source.id(), (source, payload));
    }

    fn finish_offer(&mut self, id: &ObjectId) {
        if let Some(data) = self.offers.remove(id) {
            if data.offer.version() >= 3 {
                data.offer.finish();
            }
            data.offer.destroy();
        }
    }
}

fn run_worker(
    display_ptr: *mut c_void,
    ctx: egui::Context,
    rx: &Receiver<WorkerCmd>,
    mut wake_read: std::io::PipeReader,
    ready_tx: &Sender<bool>,
) {
    let conn = connect_foreign_display(display_ptr);
    let Ok((globals, mut queue)) = registry_queue_init::<BootstrapState>(&conn) else {
        let _ = ready_tx.send(false);
        return;
    };
    let qh = queue.handle();
    let mut bootstrap = BootstrapState;
    let Ok(ddm) = globals.bind::<WlDataDeviceManager, _, _>(&qh, 1..=3, ()) else {
        let _ = ready_tx.send(false);
        return;
    };
    let Ok(seat) = globals.bind::<WlSeat, _, _>(&qh, 1..=9, ()) else {
        let _ = ready_tx.send(false);
        return;
    };
    let _ = queue.roundtrip(&mut bootstrap);

    let mut dnd_queue: EventQueue<DndState> = conn.new_event_queue();
    let dnd_qh = dnd_queue.handle();
    let _pointer = seat.get_pointer(&dnd_qh, ());
    let data_device = ddm.get_data_device(&seat, &dnd_qh, ());
    let mut state = DndState {
        ctx,
        ddm,
        data_device,
        last_surface: None,
        last_press_serial: None,
        offers: HashMap::new(),
        active_offer: None,
        sources: HashMap::new(),
    };
    let _ = ready_tx.send(true);
    let wake_fd = wake_read.as_raw_fd();

    loop {
        let _ = dnd_queue.dispatch_pending(&mut state);
        let _ = conn.flush();
        let Some(guard) = conn.prepare_read() else {
            continue;
        };
        let wayland_fd = guard.connection_fd().as_raw_fd();
        let (wl_ready, wake_ready) = poll_two_fds(wayland_fd, wake_fd);
        if wl_ready {
            if guard.read().is_err() {
                break;
            }
        } else {
            drop(guard);
        }
        if wake_ready {
            let mut byte = [0u8; 1];
            if wake_read.read(&mut byte).is_err() {
                break;
            }
            while let Ok(cmd) = rx.try_recv() {
                match cmd {
                    WorkerCmd::StartDrag(paths) => state.start_drag(&dnd_qh, &paths),
                    WorkerCmd::FinishOffer(id) => state.finish_offer(&id),
                }
            }
        }
        let _ = dnd_queue.dispatch_pending(&mut state);
        let _ = conn.flush();
    }
    AVAILABLE.store(false, Ordering::Release);
}

struct BootstrapState;

impl Dispatch<WlRegistry, GlobalListContents> for BootstrapState {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlDataDeviceManager, ()> for BootstrapState {
    fn event(
        _: &mut Self,
        _: &WlDataDeviceManager,
        _: wayland_client::protocol::wl_data_device_manager::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlSeat, ()> for BootstrapState {
    fn event(
        _: &mut Self,
        _: &WlSeat,
        _: wl_seat::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlPointer, ()> for DndState {
    fn event(
        state: &mut Self,
        _: &WlPointer,
        event: wl_pointer::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter { surface, .. } => {
                state.last_surface = Some(surface);
            }
            wl_pointer::Event::Button {
                serial,
                button: BTN_LEFT,
                state: WEnum::Value(wl_pointer::ButtonState::Pressed),
                ..
            } => {
                state.last_press_serial = Some(serial);
            }
            _ => {}
        }
    }
}

impl Dispatch<WlDataOffer, ()> for DndState {
    fn event(
        state: &mut Self,
        offer: &WlDataOffer,
        event: wl_data_offer::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(data) = state.offers.get_mut(&offer.id()) else {
            return;
        };
        match event {
            wl_data_offer::Event::Offer { mime_type } => data.mimes.push(mime_type),
            wl_data_offer::Event::Action {
                dnd_action: WEnum::Value(action),
            } => data.selected_action = action,
            _ => {}
        }
    }
}

impl Dispatch<WlDataSource, ()> for DndState {
    fn event(
        state: &mut Self,
        source: &WlDataSource,
        event: wl_data_source::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let id = source.id();
        match event {
            wl_data_source::Event::Send { fd, .. } => {
                let Some((_, payload)) = state.sources.get(&id) else {
                    return;
                };
                let bytes = payload.clone();
                std::thread::spawn(move || {
                    let mut file = std::fs::File::from(fd);
                    let _ = file.write_all(&bytes);
                });
            }
            wl_data_source::Event::DndDropPerformed => {
                // Keep the source alive until `DndFinished` / `Cancelled` so the
                // receiving app can still read via `Send`.
                state.ctx.request_repaint();
            }
            wl_data_source::Event::DndFinished | wl_data_source::Event::Cancelled => {
                if let Some((src, _)) = state.sources.remove(&id) {
                    src.destroy();
                }
                state.ctx.request_repaint();
            }
            _ => {}
        }
    }
}

impl Dispatch<WlDataDevice, ()> for DndState {
    fn event(
        state: &mut Self,
        _: &WlDataDevice,
        event: wl_data_device::Event,
        (): &(),
        conn: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_device::Event::DataOffer { id } => {
                state.offers.insert(
                    id.id(),
                    OfferData {
                        offer: id,
                        mimes: Vec::new(),
                        selected_action: DndAction::Copy,
                    },
                );
            }
            wl_data_device::Event::Selection { id: Some(offer) } => {
                // Clipboard offers belong to smithay-clipboard; drop our local handle.
                if let Some(data) = state.offers.remove(&offer.id()) {
                    data.offer.destroy();
                }
            }
            wl_data_device::Event::Enter {
                serial,
                x,
                y,
                id: Some(offer),
                ..
            } => {
                let offer_id = offer.id();
                let accepted = state
                    .offers
                    .get(&offer_id)
                    .is_some_and(|data| data.mimes.iter().any(|mime| mime == URI_LIST_MIME));
                if accepted {
                    offer.accept(serial, Some(URI_LIST_MIME.to_owned()));
                    if offer.version() >= 3 {
                        offer.set_actions(DndAction::Copy | DndAction::Move, DndAction::Copy);
                    }
                    let pos = egui::pos2(x as f32, y as f32);
                    let moving = state
                        .offers
                        .get(&offer_id)
                        .is_some_and(|data| data.selected_action == DndAction::Move);
                    state.active_offer = Some(ActiveOffer { id: offer_id, pos });
                    state.set_hover(pos, moving);
                } else {
                    offer.accept(serial, None);
                    state.active_offer = None;
                    state.clear_hover();
                }
            }
            wl_data_device::Event::Motion { x, y, .. } => {
                if let Some(active) = state.active_offer.as_mut() {
                    let pos = egui::pos2(x as f32, y as f32);
                    active.pos = pos;
                    let moving = state
                        .offers
                        .get(&active.id)
                        .is_some_and(|data| data.selected_action == DndAction::Move);
                    state.set_hover(pos, moving);
                }
            }
            wl_data_device::Event::Leave => {
                if let Some(active) = state.active_offer.take()
                    && let Some(data) = state.offers.remove(&active.id)
                {
                    data.offer.destroy();
                }
                state.clear_hover();
            }
            wl_data_device::Event::Drop => {
                state.clear_hover();
                let Some(active) = state.active_offer.take() else {
                    return;
                };
                let Some(data) = state.offers.get(&active.id) else {
                    return;
                };
                let Ok((mut reader, writer)) = std::io::pipe() else {
                    state.finish_offer(&active.id);
                    return;
                };
                let moving = data.selected_action == DndAction::Move;
                data.offer.receive(URI_LIST_MIME.to_owned(), writer.as_fd());
                drop(writer);
                let _ = conn.flush();
                let ctx = state.ctx.clone();
                let offer_id = active.id;
                let pos = active.pos;
                std::thread::spawn(move || {
                    let mut bytes = Vec::new();
                    let _ = reader.read_to_end(&mut bytes);
                    let paths = decode_uri_list(&bytes);
                    if !paths.is_empty() {
                        DROPS
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push_back(PendingExternalDrop { paths, pos, moving });
                        ctx.request_repaint();
                    }
                    send_finish(offer_id);
                });
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(DndState, WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, ()),
    ]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_and_decodes_uri_list() {
        let paths = vec![
            PathBuf::from("/tmp/hello world.txt"),
            PathBuf::from("/tmp/zażółć.mp4"),
        ];
        let encoded = encode_uri_list(&paths);
        assert_eq!(decode_uri_list(&encoded), paths);
        assert_eq!(
            decode_uri_list(b"# comment\r\n\r\nfile:///tmp/a%20b.txt\r\n"),
            vec![PathBuf::from("/tmp/a b.txt")]
        );
    }
}
