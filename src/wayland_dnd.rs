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
use wayland_client::protocol::wl_keyboard::{self, WlKeyboard};
use wayland_client::protocol::wl_pointer::{self, WlPointer};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::{self, Capability, WlSeat};
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy as _, QueueHandle, WEnum};

use crate::app::dock::WindowId;
use crate::app::file_ops::{ExternalHover, PendingExternalDrop};
use crate::file_transfer::{self, FileTransfer};
use crate::linux_tools::parse_uri_list;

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

struct HoverEntry {
    surface_id: u32,
    hover: ExternalHover,
}

struct DropEntry {
    surface_id: u32,
    drop: PendingExternalDrop,
}

#[derive(Default)]
struct SurfaceMap {
    main_surface: Option<u32>,
    pointer_surface: Option<u32>,
    focused_surface: Option<u32>,
    by_surface: HashMap<u32, WindowId>,
    open_windows: Vec<WindowId>,
}

static WORKER: OnceLock<Option<WorkerHandle>> = OnceLock::new();
static AVAILABLE: AtomicBool = AtomicBool::new(false);
static HOVER: Mutex<Option<HoverEntry>> = Mutex::new(None);
static DROPS: Mutex<VecDeque<DropEntry>> = Mutex::new(VecDeque::new());
static SURFACES: OnceLock<Mutex<SurfaceMap>> = OnceLock::new();

fn surfaces() -> &'static Mutex<SurfaceMap> {
    SURFACES.get_or_init(|| Mutex::new(SurfaceMap::default()))
}

/// Initializes the Wayland drag-and-drop worker once using eframe's `wl_display`
/// and optional main `wl_surface` pointer.
pub fn init(display_ptr: *mut c_void, main_surface_ptr: Option<*mut c_void>, ctx: egui::Context) {
    let addr = display_ptr as usize;
    let main_surface = main_surface_ptr.and_then(surface_id_from_ptr);
    if let Some(main_id) = main_surface {
        let mut map = surfaces().lock().unwrap_or_else(PoisonError::into_inner);
        map.main_surface = Some(main_id);
        map.by_surface.insert(main_id, WindowId::MAIN);
    }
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

/// Records the currently open windows and prunes closed mappings. The main
/// window's surface changes when it goes on in the OS window of another.
pub fn sync_windows(windows: &[WindowId], main_surface: Option<*mut c_void>) {
    let mut map = surfaces().lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(main_id) = main_surface.and_then(surface_id_from_ptr)
        && let Some(old) = map.main_surface.replace(main_id)
        && old != main_id
    {
        // Another window may get the old surface's id.
        map.by_surface.remove(&old);
    }
    map.open_windows.clear();
    map.open_windows.extend_from_slice(windows);
    map.by_surface.retain(|_, id| windows.contains(id));
    if let Some(main_id) = map.main_surface
        && windows.contains(&WindowId::MAIN)
    {
        map.by_surface.insert(main_id, WindowId::MAIN);
    }
}

/// Associates the Wayland surface currently under the pointer with `window`.
pub fn note_window_pointer(window: WindowId) {
    let mut map = surfaces().lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(surface_id) = map.pointer_surface {
        map.by_surface.insert(surface_id, window);
    }
}

/// Associates the Wayland surface that has keyboard focus with `window`.
pub fn note_window_focused(window: WindowId) {
    let mut map = surfaces().lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(surface_id) = map.focused_surface {
        map.by_surface.insert(surface_id, window);
    }
}

/// Whether Wayland native drag-and-drop initialized cleanly.
pub fn is_available() -> bool {
    AVAILABLE.load(Ordering::Acquire)
}

/// External drag hover state targeting `window`, if any.
pub fn hover_for_window(window: WindowId, open_windows: &[WindowId]) -> Option<ExternalHover> {
    let (surface_id, hover) = HOVER
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .map(|entry| (entry.surface_id, entry.hover))?;
    let target = {
        let map = surfaces().lock().unwrap_or_else(PoisonError::into_inner);
        resolve_window(surface_id, map.main_surface, &map.by_surface, open_windows)
    };
    (target == Some(window)).then_some(hover)
}

/// Pops the oldest completed incoming Wayland drop targeting `window`, if any.
pub fn take_drop_for_window(
    window: WindowId,
    open_windows: &[WindowId],
) -> Option<PendingExternalDrop> {
    let (main_surface, by_surface) = {
        let map = surfaces().lock().unwrap_or_else(PoisonError::into_inner);
        (map.main_surface, map.by_surface.clone())
    };
    let mut drops = DROPS.lock().unwrap_or_else(PoisonError::into_inner);
    let mut index = 0;
    while index < drops.len() {
        let target = resolve_window(
            drops[index].surface_id,
            main_surface,
            &by_surface,
            open_windows,
        );
        if target == Some(window) {
            return drops.remove(index).map(|entry| entry.drop);
        }
        // Discard orphaned drops only when every open window is already mapped.
        if target.is_none()
            && open_windows
                .iter()
                .all(|open| by_surface.values().any(|mapped| mapped == open))
        {
            drops.remove(index);
            continue;
        }
        index += 1;
    }
    drop(drops);
    None
}

fn resolve_window(
    surface_id: u32,
    main_surface: Option<u32>,
    by_surface: &HashMap<u32, WindowId>,
    open_windows: &[WindowId],
) -> Option<WindowId> {
    if let Some(&mapped) = by_surface.get(&surface_id)
        && open_windows.contains(&mapped)
    {
        return Some(mapped);
    }
    if open_windows.len() == 1 {
        return Some(open_windows[0]);
    }
    if main_surface == Some(surface_id) && open_windows.contains(&WindowId::MAIN) {
        return Some(WindowId::MAIN);
    }
    // Never let the main window steal a drop meant for a newly-opened secondary window.
    open_windows
        .iter()
        .copied()
        .find(|&id| id != WindowId::MAIN && !by_surface.values().any(|&mapped| mapped == id))
}

fn request_repaint_all(ctx: &egui::Context) {
    ctx.request_repaint();
    let windows: Vec<WindowId> = surfaces()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .open_windows
        .clone();
    for id in windows {
        ctx.request_repaint_of(id.viewport());
    }
}

/// Starts a Wayland drag offering `paths` as `text/uri-list`, and through the
/// `FileTransfer` portal for sandboxed apps.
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

/// What the receiving app reads for `mime` when files are dragged out.
fn payload_for<'a>(mime: &str, uri_list: &'a [u8], transfer_key: Option<&'a str>) -> &'a [u8] {
    match transfer_key {
        Some(key) if mime == file_transfer::MIME => key.as_bytes(),
        _ => uri_list,
    }
}

/// The type to take a drop as, of those offered.
fn drop_type(offered: &[String]) -> Option<&'static str> {
    [URI_LIST_MIME, file_transfer::MIME]
        .into_iter()
        .find(|wanted| offered.iter().any(|mime| mime == wanted))
}

/// The dropped files: those `listed`, unless they aren't here. A sandboxed app
/// can list paths only it has, while the portal knows where the files it
/// `shared` really are. The portal isn't asked first because it swaps links for
/// their targets.
fn dropped_paths(
    listed: Vec<PathBuf>,
    shared: impl FnOnce() -> Option<Vec<PathBuf>>,
) -> Vec<PathBuf> {
    if !listed.is_empty() && listed.iter().all(|path| path.symlink_metadata().is_ok()) {
        return listed;
    }
    shared().filter(|paths| !paths.is_empty()).unwrap_or(listed)
}

/// Reads what the app dragging `offer` has for `mime`. Blocks until it answers.
fn receive(conn: &Connection, offer: &WlDataOffer, mime: &str) -> String {
    let mut bytes = Vec::new();
    if let Ok((mut reader, writer)) = std::io::pipe() {
        offer.receive(mime.to_owned(), writer.as_fd());
        drop(writer);
        let _ = conn.flush();
        let _ = reader.read_to_end(&mut bytes);
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

#[allow(unsafe_code)]
fn surface_id_from_ptr(surface_ptr: *mut c_void) -> Option<u32> {
    if surface_ptr.is_null() {
        return None;
    }
    // SAFETY: `surface_ptr` comes from eframe's live main window `wl_surface` handle.
    unsafe { ObjectId::from_ptr(WlSurface::interface(), surface_ptr.cast()) }
        .ok()
        .map(|id| id.protocol_id())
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
    /// Released over this app; [`DndState::finish_offer`] ends it.
    dropped: bool,
}

/// Files being dragged out of this app.
struct DragSource {
    source: WlDataSource,
    uri_list: Vec<u8>,
    /// Lets sandboxed apps open the files; ends with the drag.
    transfer: Option<FileTransfer>,
}

struct ActiveOffer {
    id: ObjectId,
    surface_id: u32,
    pos: egui::Pos2,
}

struct DndState {
    ctx: egui::Context,
    ddm: WlDataDeviceManager,
    data_device: WlDataDevice,
    pointer: Option<WlPointer>,
    keyboard: Option<WlKeyboard>,
    last_surface: Option<WlSurface>,
    last_press_serial: Option<u32>,
    offers: HashMap<ObjectId, OfferData>,
    active_offer: Option<ActiveOffer>,
    sources: HashMap<ObjectId, DragSource>,
}

impl DndState {
    fn clear_hover(&self) {
        let mut hover = HOVER.lock().unwrap_or_else(PoisonError::into_inner);
        if hover.take().is_some() {
            drop(hover);
            request_repaint_all(&self.ctx);
        }
    }

    fn set_hover(&self, surface_id: u32, pos: egui::Pos2, moving: bool) {
        let mut hover = HOVER.lock().unwrap_or_else(PoisonError::into_inner);
        *hover = Some(HoverEntry {
            surface_id,
            hover: ExternalHover { pos, moving },
        });
        drop(hover);
        request_repaint_all(&self.ctx);
    }

    fn start_drag(&mut self, qh: &QueueHandle<Self>, paths: &[PathBuf]) {
        if paths.is_empty() {
            return;
        }
        let (Some(surface), Some(serial)) = (&self.last_surface, self.last_press_serial) else {
            log::warn!("Wayland drag skipped: no active pointer press");
            return;
        };
        let transfer = file_transfer::portal()
            .and_then(|portal| FileTransfer::share(portal, paths))
            .inspect_err(|error| log::info!("Sandboxed apps may not open this drag: {error:#}"))
            .ok();
        let source = self.ddm.create_data_source(qh, ());
        if transfer.is_some() {
            source.offer(file_transfer::MIME.to_owned());
        }
        source.offer(URI_LIST_MIME.to_owned());
        source.offer(PLAIN_TEXT_MIME.to_owned());
        if source.version() >= 3 {
            source.set_actions(DndAction::Copy | DndAction::Move);
        }
        self.data_device
            .start_drag(Some(&source), surface, None, serial);
        self.sources.insert(
            source.id(),
            DragSource {
                source,
                uri_list: encode_uri_list(paths),
                transfer,
            },
        );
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
    let mut dnd_queue: EventQueue<DndState> = conn.new_event_queue();
    let dnd_qh = dnd_queue.handle();
    let Ok(seat) = globals.bind::<WlSeat, _, _>(&dnd_qh, 1..=9, ()) else {
        let _ = ready_tx.send(false);
        return;
    };
    let _ = queue.roundtrip(&mut bootstrap);
    let data_device = ddm.get_data_device(&seat, &dnd_qh, ());
    let mut state = DndState {
        ctx,
        ddm,
        data_device,
        pointer: None,
        keyboard: None,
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
        // Dispatch pointer/keyboard events before handling StartDrag so press serials are fresh.
        let _ = dnd_queue.dispatch_pending(&mut state);
        if wake_ready {
            let mut buf = [0u8; 64];
            if wake_read.read(&mut buf).is_err() {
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

impl Dispatch<WlSeat, ()> for DndState {
    /// Asking for a pointer or keyboard the seat never had is a protocol
    /// error, which would end the app's whole connection. They also come and
    /// go as devices are plugged in.
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: wl_seat::Event,
        (): &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(has),
        } = event
        else {
            return;
        };
        if !has.contains(Capability::Pointer) {
            if let Some(pointer) = state.pointer.take()
                && pointer.version() >= 3
            {
                pointer.release();
            }
        } else if state.pointer.is_none() {
            state.pointer = Some(seat.get_pointer(qh, ()));
        }
        if !has.contains(Capability::Keyboard) {
            if let Some(keyboard) = state.keyboard.take()
                && keyboard.version() >= 3
            {
                keyboard.release();
            }
        } else if state.keyboard.is_none() {
            state.keyboard = Some(seat.get_keyboard(qh, ()));
        }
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
                let surface_id = surface.id().protocol_id();
                state.last_surface = Some(surface);
                surfaces()
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .pointer_surface = Some(surface_id);
            }
            wl_pointer::Event::Leave { .. } => {
                surfaces()
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .pointer_surface = None;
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

impl Dispatch<WlKeyboard, ()> for DndState {
    fn event(
        _: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Enter { surface, .. } = event {
            surfaces()
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .focused_surface = Some(surface.id().protocol_id());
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
        let offer_id = offer.id();
        let Some(data) = state.offers.get_mut(&offer_id) else {
            return;
        };
        match event {
            wl_data_offer::Event::Offer { mime_type } => data.mimes.push(mime_type),
            wl_data_offer::Event::Action {
                dnd_action: WEnum::Value(action),
            } => {
                data.selected_action = action;
                if let Some(active) = &state.active_offer
                    && active.id == offer_id
                {
                    state.set_hover(active.surface_id, active.pos, action == DndAction::Move);
                }
            }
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
            wl_data_source::Event::Send { mime_type, fd } => {
                let Some(drag) = state.sources.get(&id) else {
                    return;
                };
                let key = drag.transfer.as_ref().map(FileTransfer::key);
                let bytes = payload_for(&mime_type, &drag.uri_list, key).to_vec();
                std::thread::spawn(move || {
                    let mut file = std::fs::File::from(fd);
                    let _ = file.write_all(&bytes);
                });
            }
            wl_data_source::Event::DndDropPerformed => {
                // Keep the source alive until `DndFinished` / `Cancelled` so the
                // receiving app can still read via `Send`.
                request_repaint_all(&state.ctx);
            }
            wl_data_source::Event::DndFinished | wl_data_source::Event::Cancelled => {
                if let Some(drag) = state.sources.remove(&id) {
                    drag.source.destroy();
                }
                request_repaint_all(&state.ctx);
            }
            _ => {}
        }
    }
}

impl Dispatch<WlDataDevice, ()> for DndState {
    #[allow(clippy::too_many_lines)]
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
                        dropped: false,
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
                surface,
                x,
                y,
                id: Some(offer),
            } => {
                let offer_id = offer.id();
                let accepted = state
                    .offers
                    .get(&offer_id)
                    .and_then(|data| drop_type(&data.mimes));
                if let Some(mime) = accepted {
                    offer.accept(serial, Some(mime.to_owned()));
                    if offer.version() >= 3 {
                        offer.set_actions(DndAction::Copy | DndAction::Move, DndAction::Copy);
                    }
                    let surface_id = surface.id().protocol_id();
                    let pos = egui::pos2(x as f32, y as f32);
                    let moving = state
                        .offers
                        .get(&offer_id)
                        .is_some_and(|data| data.selected_action == DndAction::Move);
                    state.active_offer = Some(ActiveOffer {
                        id: offer_id,
                        surface_id,
                        pos,
                    });
                    state.set_hover(surface_id, pos, moving);
                } else {
                    offer.accept(serial, None);
                    state.active_offer = None;
                    state.clear_hover();
                }
            }
            wl_data_device::Event::Motion { x, y, .. } => {
                if let Some(active) = state.active_offer.as_mut() {
                    let pos = egui::pos2(x as f32, y as f32);
                    let surface_id = active.surface_id;
                    let offer_id = active.id.clone();
                    active.pos = pos;
                    let moving = state
                        .offers
                        .get(&offer_id)
                        .is_some_and(|data| data.selected_action == DndAction::Move);
                    state.set_hover(surface_id, pos, moving);
                }
            }
            wl_data_device::Event::Leave => {
                // Also ends offers this app didn't accept.
                state.active_offer = None;
                state.offers.retain(|_, data| {
                    if !data.dropped {
                        data.offer.destroy();
                    }
                    data.dropped
                });
                state.clear_hover();
            }
            wl_data_device::Event::Drop => {
                state.clear_hover();
                let Some(active) = state.active_offer.take() else {
                    return;
                };
                let Some(data) = state.offers.get_mut(&active.id) else {
                    return;
                };
                data.dropped = true;
                let moving = data.selected_action == DndAction::Move;
                let offer = data.offer.clone();
                let offered = |wanted| data.mimes.iter().any(|mime| mime == wanted);
                let (has_list, has_key) = (offered(URI_LIST_MIME), offered(file_transfer::MIME));
                let conn = conn.clone();
                let ctx = state.ctx.clone();
                let offer_id = active.id;
                let surface_id = active.surface_id;
                let pos = active.pos;
                std::thread::spawn(move || {
                    let listed = if has_list {
                        parse_uri_list(&receive(&conn, &offer, URI_LIST_MIME))
                    } else {
                        Vec::new()
                    };
                    let paths = dropped_paths(listed, || {
                        has_key
                            .then(|| receive(&conn, &offer, file_transfer::MIME))
                            .and_then(|key| {
                                file_transfer::portal()
                                    .and_then(|portal| file_transfer::retrieve(portal, &key))
                                    .inspect_err(|error| {
                                        log::warn!("The portal didn't share a drop: {error:#}");
                                    })
                                    .ok()
                            })
                    });
                    if !paths.is_empty() {
                        DROPS
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push_back(DropEntry {
                                surface_id,
                                drop: PendingExternalDrop { paths, pos, moving },
                            });
                        request_repaint_all(&ctx);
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
        let encoded = String::from_utf8(encoded).expect("uris are ASCII");
        assert_eq!(parse_uri_list(&encoded), paths);
        assert_eq!(
            parse_uri_list("# comment\r\n\r\nfile:///tmp/a%20b.txt\r\n"),
            vec![PathBuf::from("/tmp/a b.txt")]
        );
    }

    #[test]
    fn only_the_portal_type_reads_the_transfer_key() {
        let read = |mime, key| payload_for(mime, b"file:///a", key);
        assert_eq!(read(file_transfer::MIME, Some("key")), b"key");
        assert_eq!(read(URI_LIST_MIME, Some("key")), b"file:///a");
        assert_eq!(read(PLAIN_TEXT_MIME, Some("key")), b"file:///a");
        assert_eq!(read(URI_LIST_MIME, None), b"file:///a");
    }

    #[test]
    fn takes_drops_from_apps_that_only_offer_the_portal_type() {
        let offer = |mimes: &[&str]| mimes.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(
            drop_type(&offer(&["text/html", file_transfer::MIME])),
            Some(file_transfer::MIME)
        );
        assert_eq!(
            drop_type(&offer(&[file_transfer::MIME, URI_LIST_MIME])),
            Some(URI_LIST_MIME)
        );
        assert_eq!(drop_type(&offer(&["text/html"])), None);
    }

    #[test]
    fn asks_the_portal_only_for_drops_whose_paths_do_not_exist_here() {
        let here = vec![std::env::temp_dir()];
        let sandboxed = vec![PathBuf::from("/lwa_fm/only/in/the/sandbox")];
        let unasked = || panic!("listed paths exist");
        assert_eq!(dropped_paths(here.clone(), unasked), here);
        for listed in [&sandboxed, &Vec::new()] {
            assert_eq!(dropped_paths(listed.clone(), || Some(here.clone())), here);
        }
        // Without an answer the listed paths are all there is to go on.
        for answer in [None, Some(Vec::new())] {
            assert_eq!(dropped_paths(sandboxed.clone(), || answer), sandboxed);
        }
    }

    #[test]
    fn resolves_target_window_without_main_stealing_secondary_drops() {
        let main = WindowId::MAIN;
        let second = crate::app::dock::Workspace::new(std::path::Path::new("/tmp"))
            .open_window_at(std::path::Path::new("/tmp"));
        let mut map = HashMap::new();
        map.insert(10, main);

        // Single-window fallback routes to the lone open window.
        assert_eq!(
            resolve_window(99, None, &HashMap::new(), &[main]),
            Some(main)
        );

        // Main surface routes to main when both windows are open.
        assert_eq!(
            resolve_window(10, Some(10), &map, &[main, second]),
            Some(main)
        );

        // Unmapped non-main surface routes to the unmapped secondary window, never main.
        assert_eq!(
            resolve_window(20, Some(10), &map, &[main, second]),
            Some(second)
        );

        // Explicitly mapped secondary surface routes to that secondary window.
        map.insert(20, second);
        assert_eq!(
            resolve_window(20, Some(10), &map, &[main, second]),
            Some(second)
        );
    }
}
