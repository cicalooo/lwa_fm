//! Background execution of [`FileOp`]s.
//!
//! [`Worker`] runs operations side by side as long as they have nothing to do
//! with each other, so renaming a file never waits for a long copy. Those that
//! share an item keep their order, and copies of data go one at a time, since
//! two at once only slow each other down on most disks.

use super::{
    ConflictPolicy, Contents, FileOp, Origin, Undo, attributes, copy_name, display_name, links,
    unique_name, volume,
};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Copies are done in chunks of this size so progress and cancel stay live.
const CHUNK: usize = 1024 * 1024;
const REPORT_INTERVAL: Duration = Duration::from_millis(60);
/// How often a paused operation looks whether to go on.
const PAUSE_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Debug, Clone)]
pub enum FileOpEvent {
    Started {
        id: u64,
        description: String,
    },
    Progress {
        id: u64,
        /// 0.0 ..= 1.0
        fraction: f32,
        current: String,
        /// Bytes copied so far and in all, when the operation copies data.
        bytes: Option<(u64, u64)>,
    },
    Finished(Outcome),
}

#[derive(Debug, Clone)]
pub struct Outcome {
    pub id: u64,
    pub origin: Origin,
    pub description: String,
    /// One message per item that failed.
    pub errors: Vec<String>,
    pub cancelled: bool,
    /// Files left alone because of the [`ConflictPolicy`].
    pub skipped: usize,
    /// Old files that new ones took the place of.
    pub replaced: usize,
    /// How to revert what was done, when it can be reverted.
    pub undo: Option<Undo>,
    /// Folders whose listing changed.
    pub affected_dirs: Vec<PathBuf>,
    /// New items, e.g. the folder made by "New folder" or pasted copies.
    pub created: Vec<PathBuf>,
    /// The Recycle Bin's contents may have changed.
    pub trash_changed: bool,
    pub checksums: Option<Checksums>,
}

/// What [`FileOp::Checksum`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checksums {
    /// Each file with its SHA-256 in lower case hexadecimal.
    pub files: Vec<(PathBuf, String)>,
    pub expected: Option<String>,
}

impl Outcome {
    pub const fn succeeded(&self) -> bool {
        self.errors.is_empty() && !self.cancelled
    }

    /// The outcome of an operation that did nothing.
    const fn not_run(id: u64, origin: Origin, description: String) -> Self {
        Self {
            id,
            origin,
            description,
            errors: Vec::new(),
            cancelled: false,
            skipped: 0,
            replaced: 0,
            undo: None,
            affected_dirs: Vec::new(),
            created: Vec::new(),
            trash_changed: false,
            checksums: None,
        }
    }
}

/// Steers an operation from outside while it runs.
#[derive(Debug, Default)]
pub struct Control {
    cancel: AtomicBool,
    paused: AtomicBool,
}

impl Control {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// Returns once the operation isn't paused, or is cancelled.
    fn wait_while_paused(&self) {
        while self.paused.load(Ordering::Relaxed) && !self.cancelled() {
            std::thread::sleep(PAUSE_INTERVAL);
        }
    }
}

struct Job {
    id: u64,
    op: FileOp,
    origin: Origin,
}

enum Request {
    Submit(Job),
    Cancel(u64),
    Pause(u64, bool),
}

type Report = Arc<dyn Fn(FileOpEvent) + Send + Sync>;

/// Runs operations on threads of their own; see the module's description.
pub struct Worker {
    requests: crossbeam::channel::Sender<Request>,
    next_id: AtomicU64,
}

impl std::fmt::Debug for Worker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Worker").finish_non_exhaustive()
    }
}

impl Worker {
    /// Starts the scheduling thread. `report` is called from the threads the
    /// operations run on.
    pub fn new(report: impl Fn(FileOpEvent) + Send + Sync + 'static) -> Self {
        let (requests, receiver) = crossbeam::channel::unbounded::<Request>();
        let report: Report = Arc::new(report);
        let spawned = std::thread::Builder::new()
            .name("file-ops".into())
            .spawn(move || Schedule::run(&receiver, &report));
        if let Err(error) = spawned {
            log::error!("Could not start the file operation thread: {error}");
        }
        Self {
            requests,
            next_id: AtomicU64::new(1),
        }
    }

    /// Queues an operation and returns its id.
    pub fn submit(&self, op: FileOp, origin: Origin) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.request(Request::Submit(Job { id, op, origin }));
        id
    }

    /// Asks an operation to stop. One that is still waiting never starts.
    pub fn cancel(&self, id: u64) {
        self.request(Request::Cancel(id));
    }

    pub fn set_paused(&self, id: u64, paused: bool) {
        self.request(Request::Pause(id, paused));
    }

    fn request(&self, request: Request) {
        if self.requests.send(request).is_err() {
            log::error!("The file operation thread is not running");
        }
    }
}

/// An operation that hasn't finished.
struct Scheduled {
    id: u64,
    control: Arc<Control>,
    /// See [`FileOp::touches`].
    touches: HashSet<PathBuf>,
    /// Copies data, so it waits for others that do.
    copies: bool,
    /// Taken when it starts.
    waiting: Option<Job>,
}

impl Scheduled {
    fn new(job: Job) -> Self {
        Self {
            id: job.id,
            control: Arc::default(),
            touches: job.op.touches(),
            copies: job.op.copies_data(),
            waiting: Some(job),
        }
    }

    /// Whether this must wait for `earlier` to finish.
    fn depends_on(&self, earlier: &Self) -> bool {
        // An item is shared when one operation has it, or a folder around
        // it, and so does the other.
        let within = |inner: &HashSet<PathBuf>, outer: &HashSet<PathBuf>| {
            inner
                .iter()
                .any(|path| path.ancestors().any(|folder| outer.contains(folder)))
        };
        (self.copies && earlier.copies)
            || within(&self.touches, &earlier.touches)
            || within(&earlier.touches, &self.touches)
    }
}

struct Schedule {
    /// Running and waiting operations in the order they were asked for.
    jobs: Vec<Scheduled>,
    report: Report,
    done: crossbeam::channel::Sender<u64>,
}

impl Schedule {
    fn run(requests: &crossbeam::channel::Receiver<Request>, report: &Report) {
        let (done, finished) = crossbeam::channel::unbounded();
        let mut schedule = Self {
            jobs: Vec::new(),
            report: Arc::clone(report),
            done,
        };
        loop {
            crossbeam::channel::select! {
                recv(requests) -> request => match request {
                    Ok(request) => schedule.handle(request),
                    Err(_) => return,
                },
                recv(finished) -> id => schedule.jobs.retain(|job| Ok(job.id) != id),
            }
            schedule.start_ready();
        }
    }

    fn handle(&mut self, request: Request) {
        match request {
            Request::Submit(job) => self.jobs.push(Scheduled::new(job)),
            Request::Cancel(id) => {
                let Some(index) = self.jobs.iter().position(|job| job.id == id) else {
                    return;
                };
                self.jobs[index].control.cancel();
                if let Some(job) = self.jobs[index].waiting.take() {
                    self.jobs.remove(index);
                    (self.report)(FileOpEvent::Finished(Outcome {
                        cancelled: true,
                        ..Outcome::not_run(id, job.origin, job.op.describe())
                    }));
                }
            }
            Request::Pause(id, paused) => {
                if let Some(job) = self.jobs.iter().find(|job| job.id == id) {
                    job.control.set_paused(paused);
                }
            }
        }
    }

    /// Starts every waiting operation that no earlier one holds up.
    fn start_ready(&mut self) {
        let mut index = 0;
        while index < self.jobs.len() {
            let (earlier, rest) = self.jobs.split_at_mut(index);
            let scheduled = &mut rest[0];
            if scheduled.waiting.is_some()
                && !earlier.iter().any(|job| scheduled.depends_on(job))
                && let Some(job) = scheduled.waiting.take()
            {
                let control = Arc::clone(&scheduled.control);
                if !self.start(job, control) {
                    self.jobs.remove(index);
                    continue;
                }
            }
            index += 1;
        }
    }

    fn start(&self, job: Job, control: Arc<Control>) -> bool {
        let Job { id, op, origin } = job;
        let description = op.describe();
        let report = Arc::clone(&self.report);
        let done = self.done.clone();
        let spawned = std::thread::Builder::new()
            .name("file-op".into())
            .spawn(move || {
                let outcome = execute(id, op, origin, &control, &*report);
                // First, so what waited for this one starts after its result.
                report(FileOpEvent::Finished(outcome));
                let _ = done.send(id);
            });
        if let Err(error) = &spawned {
            (self.report)(FileOpEvent::Finished(Outcome {
                errors: vec![format!("Could not start: {error}")],
                ..Outcome::not_run(id, origin, description)
            }));
        }
        spawned.is_ok()
    }
}

/// Runs one operation to completion on the calling thread.
pub fn execute(
    id: u64,
    op: FileOp,
    origin: Origin,
    control: &Control,
    report: &dyn Fn(FileOpEvent),
) -> Outcome {
    let description = op.describe();
    report(FileOpEvent::Started {
        id,
        description: description.clone(),
    });
    let mut run = Run {
        id,
        control,
        report,
        policy: ConflictPolicy::default(),
        done: 0,
        total: 0,
        in_bytes: false,
        // Report the first chunk right away so short operations show progress.
        last_report: Instant::now()
            .checked_sub(REPORT_INTERVAL)
            .unwrap_or_else(Instant::now),
        errors: Vec::new(),
        skipped: 0,
        replaced: 0,
        affected: BTreeSet::new(),
        created: Vec::new(),
        checksums: None,
        #[cfg(target_os = "linux")]
        behind: super::write_behind::WriteBehind::default(),
    };
    let trash_changed = op.changes_trash();
    let undo = run.op(op.on_disk());
    Outcome {
        id,
        origin,
        description,
        cancelled: control.cancelled(),
        errors: run.errors,
        skipped: run.skipped,
        replaced: run.replaced,
        undo,
        affected_dirs: run.affected.iter().map(|path| as_listed(path)).collect(),
        created: run.created.iter().map(|path| as_listed(path)).collect(),
        trash_changed,
        checksums: run.checksums,
    }
}

struct Run<'a> {
    id: u64,
    control: &'a Control,
    report: &'a dyn Fn(FileOpEvent),
    /// What to do with files that exist inside folders being merged.
    policy: ConflictPolicy,
    /// Progress: bytes for copies, items otherwise; see `in_bytes`.
    done: u64,
    total: u64,
    in_bytes: bool,
    last_report: Instant,
    errors: Vec<String>,
    skipped: usize,
    replaced: usize,
    affected: BTreeSet<PathBuf>,
    created: Vec<PathBuf>,
    checksums: Option<Checksums>,
    // shortcut: Linux only, other systems need calls of their own when copies
    // to network folders hang at the end there too.
    #[cfg(target_os = "linux")]
    behind: super::write_behind::WriteBehind,
}

/// `path` the way listings spell it; see [`crate::helper::on_disk`].
fn as_listed(path: &Path) -> PathBuf {
    PathBuf::from(path.to_string_lossy().as_ref())
}

fn interrupted() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "cancelled")
}

fn is_dir(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_dir())
}

/// A directory the user browses into; packages name like files
/// ("Tool copy.app", not "Tool.app copy").
fn is_folder(path: &Path) -> bool {
    is_dir(path) && !crate::fs_enum::is_package(path)
}

pub fn exists(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

/// Errors every following item would run into as well.
fn stops_everything(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::Interrupted | io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
    )
}

pub(super) fn remove_any(path: &Path) -> io::Result<()> {
    let meta = path.symlink_metadata()?;
    // Windows removes junctions and links to folders like folders. This
    // takes the link only, never what it leads to.
    #[cfg(windows)]
    if std::os::windows::fs::FileTypeExt::is_symlink_dir(&meta.file_type()) {
        return fs::remove_dir(path);
    }
    if meta.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

const KEEPS_FOLDER: &str = "a folder with this name exists and won't be replaced by a file";

/// Has `write` make the new item under a temporary name next to `target`, then
/// renames it over `target`, so a failure or a cancel leaves the old file as
/// it was.
pub fn put_in_place(target: &Path, write: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<()> {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let dir = target.parent().unwrap_or_else(|| Path::new(""));
    // Plugins, and other copies of the app, may be writing to this folder too.
    let count = COUNT.fetch_add(1, Ordering::Relaxed);
    let mut name = OsString::from(format!(".dirfleet-{}-{count}.part", std::process::id()));
    // Converters choose the format by the extension.
    if let Some(ext) = target.extension().filter(|ext| ext.len() <= 16) {
        name.push(".");
        name.push(ext);
    }
    let part = unique_name(dir, &name, false);
    let result = write(&part).and_then(|()| fs::rename(&part, target));
    if result.is_err() {
        let _ = fs::remove_file(&part);
    }
    result
}

/// Writes a file that doesn't exist yet.
fn write_new(path: &Path, contents: Contents) -> io::Result<()> {
    let bytes = match contents {
        Contents::Empty => Vec::new(),
        Contents::Text(text) => text.into_bytes(),
        Contents::Image(image) => {
            let mut png = io::Cursor::new(Vec::new());
            image
                .write_to(&mut png, image::ImageFormat::Png)
                .map_err(io::Error::other)?;
            png.into_inner()
        }
    };
    File::create_new(path)?.write_all(&bytes)
}

/// Best effort: some volumes can't hold every attribute, and the contents
/// are what matters most.
#[cfg(target_os = "macos")]
fn copy_metadata(src: &Path, target: &Path) {
    if let Err(error) = super::clone::copy_metadata(src, target) {
        log::warn!("Could not copy attributes of {}: {error}", src.display());
    }
}

/// Whether `policy` leaves the file `old` alone instead of writing `new` over it.
fn keeps_old(policy: ConflictPolicy, new: &fs::Metadata, old: &fs::Metadata) -> bool {
    /// FAT stores times in steps of two seconds.
    const SAME_TIME: Duration = Duration::from_secs(2);
    let times = new.modified().ok().zip(old.modified().ok());
    match policy {
        ConflictPolicy::ReplaceOlder => {
            times.is_some_and(|(new, old)| new <= old.checked_add(SAME_TIME).unwrap_or(old))
        }
        ConflictPolicy::ReplaceChanged => {
            new.len() == old.len()
                && times.is_some_and(|(new, old)| {
                    let apart = new.duration_since(old).or_else(|_| old.duration_since(new));
                    apart.is_ok_and(|apart| apart <= SAME_TIME)
                })
        }
        ConflictPolicy::Replace | ConflictPolicy::Skip | ConflictPolicy::KeepBoth => false,
    }
}

/// What copying an item takes.
#[derive(Debug, Default, Clone, Copy)]
struct Cost {
    /// Bytes read and written.
    bytes: u64,
    /// Bytes the volume copied to must have free. Less than `bytes` for
    /// sparse files, and for files that take the place of old ones.
    space: u64,
}

/// Disk space a file takes, which is less than its length when it has holes.
fn allocated(meta: &fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.len().min(meta.blocks().saturating_mul(512))
    }
    #[cfg(not(unix))]
    {
        meta.len()
    }
}

/// The path as the disk spells it, so names that differ only in letter case
/// compare equal where the disk treats them as one.
fn identity(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Whether both paths lead to the same item, also through links.
fn is_same_item(a: &Path, b: &Path) -> bool {
    a == b || identity(a) == identity(b)
}

/// Whether `inner` is `outer` or inside it.
fn is_within(inner: &Path, outer: &Path) -> bool {
    match (fs::canonicalize(inner), fs::canonicalize(outer)) {
        (Ok(inner), Ok(outer)) => inner.starts_with(outer),
        _ => inner.starts_with(outer),
    }
}

impl Run<'_> {
    fn cancelled(&self) -> bool {
        self.control.cancelled()
    }

    /// Waits while the operation is paused. Fails once it is cancelled.
    fn go_on(&self) -> io::Result<()> {
        self.control.wait_while_paused();
        if self.cancelled() {
            return Err(interrupted());
        }
        Ok(())
    }

    fn progress(&mut self, current: &Path, force: bool) {
        if !force && self.last_report.elapsed() < REPORT_INTERVAL {
            return;
        }
        self.last_report = Instant::now();
        let fraction = if self.total == 0 {
            0.0
        } else {
            (self.done as f64 / self.total as f64).min(1.0) as f32
        };
        (self.report)(FileOpEvent::Progress {
            id: self.id,
            fraction,
            current: display_name(current),
            bytes: self
                .in_bytes
                .then(|| (self.done.min(self.total), self.total)),
        });
    }

    /// Counts progress in bytes when there are any to copy, else in items.
    const fn expect(&mut self, bytes: u64, items: usize) {
        self.in_bytes = bytes > 0;
        self.total = if self.in_bytes { bytes } else { items as u64 };
    }

    /// Counts one item as done where progress is counted in items.
    const fn item_done(&mut self) {
        if !self.in_bytes {
            self.done += 1;
        }
    }

    fn fail(&mut self, path: &Path, error: &io::Error) {
        if error.kind() != io::ErrorKind::Interrupted {
            self.errors.push(format!("{}: {error}", display_name(path)));
        }
    }

    fn touch_parent(&mut self, path: &Path) {
        if let Some(parent) = path.parent() {
            self.affected.insert(parent.to_path_buf());
        }
    }

    /// What copying `src` to `target` takes, leaving out files the policy
    /// skips. Links are copied as links, so they count as nothing.
    fn cost(&self, src: &Path, target: Option<&Path>) -> Cost {
        let target = target.filter(|target| exists(target));
        let mut cost = Cost::default();
        for entry in walkdir::WalkDir::new(src)
            .follow_root_links(false)
            .into_iter()
            .filter_map(Result::ok)
        {
            if self.cancelled() {
                break;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let old = target.and_then(|target| {
                let inside = entry.path().strip_prefix(src).ok()?;
                if inside.as_os_str().is_empty() {
                    fs::metadata(target).ok()
                } else {
                    fs::metadata(target.join(inside)).ok()
                }
            });
            if old
                .as_ref()
                .is_some_and(|old| keeps_old(self.policy, &meta, old))
            {
                continue;
            }
            cost.bytes += meta.len();
            cost.space += allocated(&meta).saturating_sub(old.as_ref().map_or(0, allocated));
        }
        cost
    }

    fn op(&mut self, op: FileOp) -> Option<Undo> {
        match op {
            FileOp::Copy { srcs, dst, policy } => self.copy_or_move(&srcs, &dst, policy, false),
            FileOp::Move { srcs, dst, policy } => self.copy_or_move(&srcs, &dst, policy, true),
            FileOp::Duplicate(srcs) => self.duplicate(&srcs),
            FileOp::Trash(paths) => self.trash(&paths),
            FileOp::Delete(paths) => {
                self.delete(&paths);
                None
            }
            FileOp::RestoreTrashed(keys) => self.restore_trashed(&keys),
            FileOp::PurgeTrashed(keys) => {
                self.bin_result(super::trash_bin::purge(&keys));
                None
            }
            FileOp::EmptyTrash => {
                self.bin_result(super::trash_bin::empty());
                None
            }
            FileOp::Rename { from, to } => self.rename(&from, &to),
            FileOp::RenameMany(pairs) => self.relocate(&pairs),
            FileOp::NewFolder { parent } => {
                let path = unique_name(&parent, "New folder", true);
                let result = fs::create_dir(&path);
                self.created(path, result)
            }
            FileOp::NewFile {
                parent,
                name,
                contents,
            } => {
                let path = unique_name(&parent, name, false);
                let result = write_new(&path, contents);
                self.created(path, result)
            }
            FileOp::Link { srcs, dst } => self.link(&srcs, &dst),
            FileOp::Checksum { files, expected } => {
                self.checksum(files, expected);
                None
            }
            FileOp::Undo(undo) => self.undo(undo),
        }
    }

    /// Where `src` should go inside `dst`, or `None` to skip it. `written`
    /// holds what this operation already put there: the user's answer to a
    /// conflict is about older items, so those are never replaced or skipped.
    fn target_for(
        src: &Path,
        dst: &Path,
        policy: ConflictPolicy,
        moving: bool,
        written: &HashSet<PathBuf>,
    ) -> Option<PathBuf> {
        let name = src.file_name()?;
        if src.parent().is_some_and(|parent| is_same_item(parent, dst)) {
            // Moving into its own folder does nothing; copying makes "- Copy".
            return (!moving).then(|| copy_name(dst, name, is_folder(src)));
        }
        let target = dst.join(name);
        if !exists(&target) {
            return Some(target);
        }
        let policy = if written.contains(&identity(&target)) {
            ConflictPolicy::KeepBoth
        } else {
            policy
        };
        match policy {
            ConflictPolicy::Replace
            | ConflictPolicy::ReplaceOlder
            | ConflictPolicy::ReplaceChanged => Some(target),
            ConflictPolicy::Skip => None,
            ConflictPolicy::KeepBoth => Some(unique_name(dst, name, is_folder(src))),
        }
    }

    /// Adds up what the operation will copy. Returns whether there is room
    /// for it, and says so when there isn't.
    fn plan(&mut self, srcs: &[PathBuf], dst: &Path, moving: bool) -> bool {
        let mut copied = 0;
        let mut needed = 0;
        for src in srcs {
            let target = src.file_name().map(|name| dst.join(name));
            let taken = target.as_deref().is_some_and(exists);
            let same_volume = volume::same(src, dst);
            if (moving && same_volume) || (taken && self.policy == ConflictPolicy::Skip) {
                continue;
            }
            // With a name of its own, the new item replaces nothing.
            let target = target.filter(|target| {
                taken && self.policy != ConflictPolicy::KeepBoth && !is_same_item(src, target)
            });
            let cost = self.cost(src, target.as_deref());
            copied += cost.bytes;
            // Copies within a volume may share their blocks with the
            // original and take no space, so those are simply tried.
            if !same_volume {
                needed += cost.space;
            }
        }
        self.expect(copied, srcs.len());
        if needed > 0
            && let Some(free) = volume::free_space(dst)
            && needed > free
        {
            let size = egui_mev_core::format::format_bytes;
            self.errors.push(format!(
                "Not enough space in {}: {} needed, {} free",
                display_name(dst),
                size(needed),
                size(free)
            ));
            return false;
        }
        true
    }

    fn copy_or_move(
        &mut self,
        srcs: &[PathBuf],
        dst: &Path,
        policy: ConflictPolicy,
        moving: bool,
    ) -> Option<Undo> {
        self.affected.insert(dst.to_path_buf());
        self.policy = policy;
        if !self.plan(srcs, dst, moving) {
            return None;
        }
        let mut moved = Vec::new();
        let mut written = HashSet::new();
        for src in srcs {
            if self.go_on().is_err() {
                break;
            }
            if is_dir(src) && !src.is_symlink() && is_within(dst, src) {
                self.errors.push(format!(
                    "{}: a folder can't be {} into itself",
                    display_name(src),
                    if moving { "moved" } else { "copied" }
                ));
                continue;
            }
            let Some(target) = Self::target_for(src, dst, policy, moving, &written) else {
                if policy == ConflictPolicy::Skip {
                    self.skipped += 1;
                }
                continue;
            };
            let replacing = exists(&target);
            let result = if moving {
                self.touch_parent(src);
                self.move_item(src, &target)
            } else {
                self.copy_item(src, &target)
            };
            written.insert(identity(&target));
            let failed = result.as_ref().is_err_and(stops_everything);
            match result {
                Ok(whole) => {
                    self.item_done();
                    // A merge into an existing item can't be undone cleanly.
                    if !replacing && moving && whole {
                        moved.push((target.clone(), src.clone()));
                    } else if !replacing {
                        self.created.push(target.clone());
                    }
                }
                Err(error) => {
                    // What a cut short copy left behind can still be undone.
                    if !moving && !replacing && exists(&target) {
                        self.created.push(target.clone());
                    }
                    self.fail(src, &error);
                }
            }
            if failed {
                break;
            }
            self.progress(&target, true);
        }
        if moving {
            self.created
                .extend(moved.iter().map(|(now, _)| now.clone()));
            (!moved.is_empty()).then_some(Undo::Moves(moved))
        } else {
            (!self.created.is_empty()).then(|| Undo::Created(self.created.clone()))
        }
    }

    /// Fails when `src` can't take the place of the existing `target`.
    /// Returns whether both are folders, to be merged.
    fn check_replace(src: &Path, target: &Path) -> io::Result<bool> {
        // Two links to one place are separate items.
        let both_links = src.is_symlink() && target.is_symlink();
        if !both_links && is_same_item(src, target) {
            return Err(io::Error::other("this is the item it would replace"));
        }
        let old = target.symlink_metadata()?;
        if src.symlink_metadata()?.is_dir() {
            if is_dir(target) {
                return Ok(true);
            }
            return Err(io::Error::other(
                "a file with this name is in the way of the folder",
            ));
        }
        if old.is_dir() || (!src.is_symlink() && is_dir(target)) {
            return Err(io::Error::other(KEEPS_FOLDER));
        }
        Ok(false)
    }

    /// Whether the policy leaves the existing `target` alone; counts it if so.
    fn skips(&mut self, src: &Path, target: &Path) -> io::Result<bool> {
        let (new, old) = (src.symlink_metadata()?, target.symlink_metadata()?);
        let keep = keeps_old(self.policy, &new, &old)
            && (!new.is_symlink() || fs::read_link(src).ok() == fs::read_link(target).ok());
        if keep {
            self.skipped += 1;
        }
        Ok(keep)
    }

    /// Runs `each` on everything in the folder `src`, going on past items
    /// that fail. Returns whether it was all done.
    fn for_each_child(
        &mut self,
        src: &Path,
        target: &Path,
        each: fn(&mut Self, &Path, &Path) -> io::Result<bool>,
    ) -> io::Result<bool> {
        // Listed first, since moving items out changes the folder.
        let children = fs::read_dir(src)?.collect::<io::Result<Vec<_>>>()?;
        let mut whole = true;
        for child in children {
            let path = child.path();
            match each(self, &path, &target.join(child.file_name())) {
                Ok(done) => whole &= done,
                Err(error) if stops_everything(&error) => return Err(error),
                Err(error) => {
                    self.fail(&path, &error);
                    whole = false;
                }
            }
        }
        Ok(whole)
    }

    /// Moves `src` to `target`, merging folders. Returns whether all of it
    /// moved; what the policy skips, or what fails, stays in `src`.
    fn move_item(&mut self, src: &Path, target: &Path) -> io::Result<bool> {
        self.go_on()?;
        if exists(target) {
            if Self::check_replace(src, target)? {
                let whole = self.for_each_child(src, target, Self::move_item)?;
                if whole {
                    fs::remove_dir(src)?;
                }
                return Ok(whole);
            }
            if self.skips(src, target)? {
                return Ok(false);
            }
            let moved = self.relocate_item(src, target)?;
            self.replaced += 1;
            return Ok(moved);
        }
        self.relocate_item(src, target)
    }

    /// Renames `src` to `target`, or copies it and removes the original when
    /// they are on different volumes. Returns whether all of it moved.
    fn relocate_item(&mut self, src: &Path, target: &Path) -> io::Result<bool> {
        match fs::rename(src, target) {
            Ok(()) => return Ok(true),
            Err(error) if error.kind() != io::ErrorKind::CrossesDevices => return Err(error),
            Err(_) => {}
        }
        if volume::same(src, target.parent().unwrap_or(target)) {
            // It looked like one volume (a bind mount, say), so this copy
            // isn't part of the total yet.
            let bytes = self.cost(src, None).bytes;
            if self.in_bytes {
                self.total += bytes;
            } else {
                self.done = 0;
                self.expect(bytes, 1);
            }
        }
        let replacing = exists(target);
        match self.write_copy(src, target, replacing) {
            Ok(true) => {}
            Ok(false) => {
                self.errors.push(format!(
                    "{}: not everything could be moved, so the original was kept",
                    display_name(src)
                ));
                return Ok(false);
            }
            Err(error) => {
                // The original is still whole, so no half of it stays here.
                if !replacing {
                    let _ = remove_any(target);
                }
                return Err(error);
            }
        }
        if let Err(error) = remove_any(src) {
            self.errors.push(format!(
                "{}: copied, but the original could not be removed: {error}",
                display_name(src)
            ));
            return Ok(false);
        }
        Ok(true)
    }

    /// Copies `src` to `target`, merging folders. Returns whether all of it
    /// is there now, so that a move may remove the original.
    fn copy_item(&mut self, src: &Path, target: &Path) -> io::Result<bool> {
        self.go_on()?;
        let replacing = exists(target);
        let merging = replacing && Self::check_replace(src, target)?;
        if replacing && !merging && self.skips(src, target)? {
            return Ok(false);
        }
        let whole = self.write_copy(src, target, replacing)?;
        if replacing && !merging {
            self.replaced += 1;
        }
        Ok(whole)
    }

    /// Writes the copy of `src` at `target`, which may be `replacing` an item.
    fn write_copy(&mut self, src: &Path, target: &Path, replacing: bool) -> io::Result<bool> {
        // An APFS clone copies a whole tree, metadata included, at once.
        #[cfg(target_os = "macos")]
        if !replacing && super::clone::clone(src, target).is_ok() {
            self.done += self.cost(src, None).bytes;
            self.progress(src, false);
            return Ok(true);
        }
        // Links are copied as links, so bundles keep `Versions/Current` and
        // the like instead of growing duplicate trees, and a link to a folder
        // around it isn't followed forever.
        if src.symlink_metadata()?.file_type().is_symlink()
            && let Some(made) = links::copy(src, target)
        {
            return made.map(|()| true);
        }
        let meta = fs::metadata(src)?;
        if meta.is_dir() {
            fs::create_dir_all(target)?;
            let whole = self.for_each_child(src, target, Self::copy_item)?;
            // Last, as adding children changes the folder's date and a
            // read-only one doesn't take any. A folder that was already here
            // stays as it was.
            if !replacing {
                #[cfg(target_os = "macos")]
                copy_metadata(src, target);
                attributes::copy_folder_details(src, target, &meta);
            }
            Ok(whole)
        } else if meta.is_file() {
            self.copy_file(src, target, &meta).map(|()| true)
        } else {
            // Reading a pipe or a device can block forever.
            Err(io::Error::other(
                "pipes, sockets and devices can't be copied",
            ))
        }
    }

    fn copy_file(&mut self, src: &Path, target: &Path, meta: &fs::Metadata) -> io::Result<()> {
        let mut reader = File::open(src)?;
        put_in_place(target, |part| {
            let mut writer = attributes::create_private(part)?;
            if attributes::share_contents(&reader, &writer) {
                self.done += meta.len();
                self.progress(src, false);
            } else {
                let size = usize::try_from(meta.len()).unwrap_or(CHUNK);
                let mut buffer = vec![0; size.clamp(1, CHUNK)];
                #[cfg(target_os = "linux")]
                self.behind.next_file();
                loop {
                    self.go_on()?;
                    let read = reader.read(&mut buffer)?;
                    if read == 0 {
                        break;
                    }
                    writer.write_all(&buffer[..read])?;
                    #[cfg(target_os = "linux")]
                    self.behind.wrote(&writer, read as u64)?;
                    self.done += read as u64;
                    self.progress(src, false);
                }
            }
            #[cfg(target_os = "macos")]
            copy_metadata(src, part);
            attributes::copy_file_details(src, &reader, part, &writer, meta);
            // A move removes the original next, so it has to be there.
            #[cfg(target_os = "linux")]
            super::write_behind::close(writer)?;
            Ok(())
        })
    }

    fn duplicate(&mut self, srcs: &[PathBuf]) -> Option<Undo> {
        let bytes = srcs.iter().map(|src| self.cost(src, None).bytes).sum();
        self.expect(bytes, srcs.len());
        for src in srcs {
            if self.go_on().is_err() {
                break;
            }
            let (Some(parent), Some(name)) = (src.parent(), src.file_name()) else {
                continue;
            };
            let target = copy_name(parent, name, is_folder(src));
            self.touch_parent(src);
            let result = self.copy_item(src, &target);
            self.item_done();
            // What a cut short copy left behind can still be undone.
            if exists(&target) {
                self.created.push(target);
            }
            if let Err(error) = result {
                self.fail(src, &error);
                if stops_everything(&error) {
                    break;
                }
            }
        }
        (!self.created.is_empty()).then(|| Undo::Created(self.created.clone()))
    }

    fn trash(&mut self, paths: &[PathBuf]) -> Option<Undo> {
        for path in paths {
            self.touch_parent(path);
        }
        // Linux moves items one at a time anyway. The other systems are asked
        // once for all of them, which is faster and one step in their history.
        let at_once = if cfg!(target_os = "linux") {
            1
        } else {
            paths.len().max(1)
        };
        self.expect(0, paths.len());
        for batch in paths.chunks(at_once) {
            if self.go_on().is_err() {
                break;
            }
            if let Err(error) = trash::delete_all(batch) {
                let what = match batch {
                    [one] => display_name(one),
                    _ => "items".to_owned(),
                };
                self.errors
                    .push(format!("Could not move {what} to the Recycle Bin: {error}"));
            }
            self.done += batch.len() as u64;
            self.progress(&batch[0], false);
        }
        // Some may be gone even when others failed; those can be brought back.
        let gone: Vec<PathBuf> = paths.iter().filter(|path| !exists(path)).cloned().collect();
        (!gone.is_empty()).then_some(Undo::Trashed(gone))
    }

    /// Puts items from the Recycle Bin view back; undone by trashing them again.
    fn restore_trashed(&mut self, keys: &[super::trash_bin::TrashKey]) -> Option<Undo> {
        for key in keys {
            self.touch_parent(&key.path);
        }
        let restored = self.bin_result(super::trash_bin::restore(keys))?;
        self.created.clone_from(&restored);
        Some(Undo::Created(restored))
    }

    fn bin_result<T>(&mut self, result: anyhow::Result<T>) -> Option<T> {
        result
            .map_err(|error| self.errors.push(error.to_string()))
            .ok()
    }

    fn delete(&mut self, paths: &[PathBuf]) {
        self.expect(0, paths.len());
        for path in paths {
            if self.go_on().is_err() {
                break;
            }
            self.touch_parent(path);
            if let Err(error) = remove_any(path) {
                self.fail(path, &error);
            }
            self.done += 1;
            self.progress(path, false);
        }
    }

    fn rename(&mut self, from: &Path, to: &Path) -> Option<Undo> {
        self.touch_parent(from);
        self.touch_parent(to);
        // A change of letter case only is allowed on case-insensitive disks.
        if exists(to) && !super::is_respelling(from, to) {
            self.errors
                .push(format!("{} already exists", display_name(to)));
            return None;
        }
        match fs::rename(from, to) {
            Ok(()) => {
                self.created.push(to.to_path_buf());
                Some(Undo::Rename {
                    from: to.to_path_buf(),
                    to: from.to_path_buf(),
                })
            }
            Err(error) => {
                self.fail(from, &error);
                None
            }
        }
    }

    /// Moves each `.0` to `.1`, never over an existing item.
    fn relocate(&mut self, pairs: &[(PathBuf, PathBuf)]) -> Option<Undo> {
        let bytes = pairs
            .iter()
            .filter(|(from, to)| !volume::same(from, to.parent().unwrap_or(to)))
            .map(|(from, _)| self.cost(from, None).bytes)
            .sum();
        self.expect(bytes, pairs.len());
        // Names another item in the batch takes over are freed first, so
        // 1→2, 2→3 and swaps work in any order.
        let wanted: HashSet<&Path> = pairs
            .iter()
            .filter(|(from, to)| from != to)
            .map(|(_, to)| to.as_path())
            .collect();
        let mut parked: HashMap<&Path, PathBuf> = HashMap::new();
        for (index, (from, to)) in pairs.iter().enumerate() {
            if from != to
                && wanted.contains(from.as_path())
                && let Some(dir) = from.parent()
            {
                let name = format!(".dirfleet-{}-{index}.part", std::process::id());
                let aside = unique_name(dir, &name, true);
                if fs::rename(from, &aside).is_ok() {
                    parked.insert(from, aside);
                }
            }
        }
        // Once names are parked, stopping halfway would mix them up.
        let can_stop = parked.is_empty();
        let mut done = Vec::new();
        for (from, to) in pairs {
            if can_stop && self.cancelled() {
                break;
            }
            if from == to {
                continue;
            }
            self.touch_parent(from);
            self.touch_parent(to);
            let aside = parked.remove(from.as_path());
            let now = aside.as_deref().unwrap_or(from);
            // A change of letter case only is allowed on case-insensitive disks.
            let result = if exists(to) && !super::is_respelling(now, to) {
                let taken = format!("{} already exists", display_name(to));
                Err(io::Error::other(taken))
            } else {
                self.relocate_item(now, to)
            };
            match result {
                // Undo moves each item from its new name back to the old one.
                Ok(true) => done.push((to.clone(), from.clone())),
                // Copied to another volume, with the original still there.
                Ok(false) => {}
                Err(error) => {
                    self.fail(from, &error);
                    if let (Some(aside), Some(dir), Some(name)) =
                        (aside, from.parent(), from.file_name())
                    {
                        let back = unique_name(dir, name, is_folder(&aside));
                        if let Err(error) = fs::rename(&aside, &back) {
                            self.fail(&aside, &error);
                        }
                    }
                }
            }
            self.item_done();
            self.progress(to, false);
        }
        self.created = done.iter().map(|(now, _)| now.clone()).collect();
        (!done.is_empty()).then_some(Undo::Moves(done))
    }

    fn checksum(&mut self, files: Vec<PathBuf>, expected: Option<String>) {
        let bytes = files.iter().map(|file| self.cost(file, None).bytes).sum();
        self.expect(bytes, files.len());
        let mut found = Vec::new();
        for file in files {
            match self.sha256(&file) {
                Ok(sum) => found.push((file, sum)),
                Err(error) => {
                    self.fail(&file, &error);
                    if stops_everything(&error) {
                        return;
                    }
                }
            }
            self.item_done();
        }
        self.checksums = Some(Checksums {
            files: found,
            expected,
        });
    }

    fn sha256(&mut self, file: &Path) -> io::Result<String> {
        use sha2::{Digest as _, Sha256};
        if !fs::metadata(file)?.is_file() {
            // Reading a pipe or a device can block forever.
            return Err(io::Error::other("only files have a checksum"));
        }
        let mut reader = File::open(file)?;
        let mut buffer = vec![0; CHUNK];
        let mut sum = Sha256::new();
        loop {
            self.go_on()?;
            let read = reader.read(&mut buffer)?;
            if read == 0 {
                return Ok(format!("{:x}", sum.finalize()));
            }
            sum.update(&buffer[..read]);
            self.done += read as u64;
            self.progress(file, false);
        }
    }

    /// Reports a new item, or why there is none.
    fn created(&mut self, path: PathBuf, result: io::Result<()>) -> Option<Undo> {
        self.touch_parent(&path);
        match result {
            Ok(()) => {
                self.created.push(path.clone());
                Some(Undo::Created(vec![path]))
            }
            Err(error) => {
                self.fail(&path, &error);
                None
            }
        }
    }

    fn link(&mut self, srcs: &[PathBuf], dst: &Path) -> Option<Undo> {
        self.affected.insert(dst.to_path_buf());
        for src in srcs {
            let Some(name) = src.file_name() else {
                continue;
            };
            let link = unique_name(dst, name, is_folder(src));
            match links::create(src, &link) {
                Ok(()) => self.created.push(link),
                Err(error) => self.fail(src, &error),
            }
        }
        (!self.created.is_empty()).then(|| Undo::Created(self.created.clone()))
    }

    fn undo(&mut self, undo: Undo) -> Option<Undo> {
        match undo {
            Undo::Rename { from, to } => self.rename(&from, &to),
            Undo::Moves(pairs) => self.relocate(&pairs),
            Undo::Created(paths) => {
                let existing: Vec<_> = paths.into_iter().filter(|p| exists(p)).collect();
                if existing.is_empty() {
                    return None;
                }
                self.trash(&existing)
            }
            Undo::Trashed(paths) => self.restore(&paths),
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn restore(&mut self, paths: &[PathBuf]) -> Option<Undo> {
        for path in paths {
            self.touch_parent(path);
        }
        let items = match trash::os_limited::list() {
            Ok(items) => items,
            Err(error) => {
                self.errors
                    .push(format!("Could not read the Recycle Bin: {error}"));
                return None;
            }
        };
        // The bin notes where an item really was, which differs for one that
        // was deleted through a link to its folder.
        let places: Vec<(&PathBuf, PathBuf)> = paths
            .iter()
            .map(|path| {
                let folder = path.parent().map(identity).unwrap_or_default();
                (path, folder.join(path.file_name().unwrap_or_default()))
            })
            .collect();
        // The most recently deleted item for each original path.
        let mut latest: HashMap<PathBuf, trash::TrashItem> = HashMap::new();
        for item in items {
            let Some((original, _)) = places.iter().find(|(path, place)| {
                was_trashed_from(&item, path) || was_trashed_from(&item, place)
            }) else {
                continue;
            };
            let original = (*original).clone();
            if latest
                .get(&original)
                .is_none_or(|known| known.time_deleted < item.time_deleted)
            {
                latest.insert(original, item);
            }
        }
        if latest.is_empty() {
            self.errors
                .push("The items are no longer in the Recycle Bin".to_owned());
            return None;
        }
        let restored: Vec<PathBuf> = latest.keys().cloned().collect();
        // Where each item actually reappears, which differs from the original
        // path when the display name dropped the extension.
        let landing: Vec<(PathBuf, PathBuf)> = latest
            .iter()
            .map(|(original, item)| (item.original_path(), original.clone()))
            .filter(|(landed, original)| landed != original)
            .collect();
        match trash::os_limited::restore_all(latest.into_values()) {
            Ok(()) => {
                for (landed, original) in landing {
                    if exists(&landed)
                        && !exists(&original)
                        && let Err(error) = fs::rename(&landed, &original)
                    {
                        self.fail(&landed, &error);
                    }
                }
                self.created.clone_from(&restored);
                Some(Undo::Created(restored))
            }
            Err(error) => {
                self.errors.push(format!("Could not restore: {error}"));
                None
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn restore(&mut self, _paths: &[PathBuf]) -> Option<Undo> {
        self.errors
            .push("Restoring from the Trash isn't supported on macOS".to_owned());
        None
    }
}

/// Whether a Recycle Bin entry was deleted from `path`. Windows reports the
/// display name, which leaves out the extension when Explorer hides known
/// extensions, so the stem is accepted too.
#[cfg(not(target_os = "macos"))]
fn was_trashed_from(item: &trash::TrashItem, path: &Path) -> bool {
    if path.parent() != Some(item.original_parent.as_path()) {
        return false;
    }
    path.file_name() == Some(item.name.as_os_str())
        || (cfg!(windows)
            && path.extension().is_some()
            && path.file_stem() == Some(item.name.as_os_str()))
}
