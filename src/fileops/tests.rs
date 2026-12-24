use super::worker::{Control, execute};
use super::{ConflictPolicy, FileOp, Origin, Outcome, Undo, UndoStack, copy_name, validate_name};
use std::fs;
use std::path::{Path, PathBuf};

/// A fresh directory under the system temp dir, removed on drop.
struct Sandbox(PathBuf);

impl Sandbox {
    fn new(name: &str) -> Self {
        Self::new_in(&std::env::temp_dir(), name)
    }
    fn new_in(root: &Path, name: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = root.join(format!(
            "lwa_fm_fileops_{name}_{}_{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create sandbox");
        Self(dir)
    }
    fn path(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }
    fn write(&self, rel: &str, contents: &str) -> PathBuf {
        let path = self.path(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(&path, contents).expect("write file");
        path
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run(op: FileOp) -> Outcome {
    execute(1, op, Origin::User, &Control::default(), &|_| {})
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).expect("read file")
}

#[test]
fn copies_nested_folders_and_names_conflicts() {
    let sandbox = Sandbox::new("copy");
    sandbox.write("src/tree/a.txt", "a");
    sandbox.write("src/tree/sub/b.txt", "b");
    sandbox.write("dst/tree/old.txt", "old");
    let dst = sandbox.path("dst");

    let outcome = run(FileOp::Copy {
        srcs: vec![sandbox.path("src/tree")],
        dst: dst.clone(),
        policy: ConflictPolicy::KeepBoth,
    });
    assert!(outcome.succeeded(), "{:?}", outcome.errors);
    assert_eq!(read(&dst.join("tree (2)/sub/b.txt")), "b");
    assert_eq!(outcome.created, vec![dst.join("tree (2)")]);

    // Replace merges folders and overwrites files.
    sandbox.write("src/tree/old.txt", "new");
    let outcome = run(FileOp::Copy {
        srcs: vec![sandbox.path("src/tree")],
        dst: dst.clone(),
        policy: ConflictPolicy::Replace,
    });
    assert!(outcome.succeeded());
    assert_eq!(read(&dst.join("tree/old.txt")), "new");
    assert_eq!(read(&dst.join("tree/a.txt")), "a");

    // Skip leaves the existing item untouched.
    sandbox.write("src/tree/old.txt", "skipped");
    run(FileOp::Copy {
        srcs: vec![sandbox.path("src/tree")],
        dst: dst.clone(),
        policy: ConflictPolicy::Skip,
    });
    assert_eq!(read(&dst.join("tree/old.txt")), "new");
}

#[test]
fn pasting_into_the_same_folder_makes_copies() {
    let sandbox = Sandbox::new("same");
    let file = sandbox.write("report.txt", "r");
    for _ in 0..2 {
        let outcome = run(FileOp::Copy {
            srcs: vec![file.clone()],
            dst: sandbox.0.clone(),
            policy: ConflictPolicy::Replace,
        });
        assert!(outcome.succeeded());
    }
    assert!(sandbox.path("report - Copy.txt").exists());
    assert!(sandbox.path("report - Copy (2).txt").exists());
    assert_eq!(
        copy_name(&sandbox.0, "report.txt", false),
        sandbox.path("report - Copy (3).txt")
    );
    let outcome = run(FileOp::Duplicate(vec![file]));
    assert_eq!(outcome.created, vec![sandbox.path("report - Copy (3).txt")]);
}

#[test]
fn a_folder_cannot_be_copied_into_itself() {
    let sandbox = Sandbox::new("self");
    sandbox.write("tree/inner/a.txt", "a");
    let outcome = run(FileOp::Copy {
        srcs: vec![sandbox.path("tree")],
        dst: sandbox.path("tree/inner"),
        policy: ConflictPolicy::KeepBoth,
    });
    assert_eq!(outcome.errors.len(), 1);
    assert!(!sandbox.path("tree/inner/tree").exists());
}

#[test]
fn cancelling_stops_a_copy_and_removes_the_partial_file() {
    let sandbox = Sandbox::new("cancel");
    let big = sandbox.path("big.bin");
    fs::write(&big, vec![7_u8; 4 * 1024 * 1024]).expect("write");
    fs::create_dir(sandbox.path("dst")).expect("dst");
    let cancel = Control::default();
    let outcome = execute(
        1,
        FileOp::Copy {
            srcs: vec![big],
            dst: sandbox.path("dst"),
            policy: ConflictPolicy::KeepBoth,
        },
        Origin::User,
        &cancel,
        &|event| {
            if matches!(event, super::FileOpEvent::Progress { .. }) {
                cancel.cancel();
            }
        },
    );
    assert!(outcome.cancelled);
    assert_eq!(outcome.errors, Vec::<String>::new());
    // An APFS clone is atomic: it either finished (and can be undone) or never
    // started. A byte copy is cut short and removed.
    let copy = sandbox.path("dst/big.bin");
    if copy.exists() {
        assert_eq!(outcome.created, vec![copy.clone()]);
        assert_eq!(fs::metadata(&copy).expect("copy").len(), 4 * 1024 * 1024);
    }
}

#[test]
fn move_rename_and_their_undo_round_trip() {
    let sandbox = Sandbox::new("move");
    let file = sandbox.write("a/file.txt", "f");
    fs::create_dir(sandbox.path("b")).expect("b");
    let mut stack = UndoStack::default();

    let outcome = run(FileOp::Move {
        srcs: vec![file.clone()],
        dst: sandbox.path("b"),
        policy: ConflictPolicy::KeepBoth,
    });
    assert!(outcome.succeeded());
    assert!(sandbox.path("b/file.txt").exists() && !file.exists());
    stack.record(Origin::User, outcome.undo.expect("undo"));

    let undo = stack.pop_undo().expect("undo");
    let outcome = execute(
        2,
        FileOp::Undo(undo),
        Origin::Undo,
        &Control::default(),
        &|_| {},
    );
    assert!(file.exists());
    stack.record(Origin::Undo, outcome.undo.expect("redo"));
    let redo = stack.pop_redo().expect("redo");
    run(FileOp::Undo(redo));
    assert!(sandbox.path("b/file.txt").exists());

    let moved = sandbox.path("b/file.txt");
    let renamed = sandbox.path("b/renamed.txt");
    let outcome = run(FileOp::Rename {
        from: moved.clone(),
        to: renamed.clone(),
    });
    assert!(renamed.exists());
    let Some(undo @ Undo::Rename { .. }) = outcome.undo else {
        panic!("rename undo");
    };
    run(FileOp::Undo(undo));
    assert!(moved.exists() && !renamed.exists());
}

#[test]
fn batch_rename_is_one_undo_step() {
    let sandbox = Sandbox::new("batch");
    let a = sandbox.write("a.txt", "a");
    let b = sandbox.write("b.txt", "b");
    let outcome = run(FileOp::RenameMany(vec![
        (a.clone(), sandbox.path("photo (1).txt")),
        (b.clone(), sandbox.path("photo (2).txt")),
    ]));
    assert!(outcome.succeeded(), "{:?}", outcome.errors);
    assert!(sandbox.path("photo (2).txt").exists() && !a.exists());
    run(FileOp::Undo(outcome.undo.expect("undo")));
    assert!(a.exists() && b.exists());
}

#[test]
fn rename_refuses_to_overwrite() {
    let sandbox = Sandbox::new("rename");
    let a = sandbox.write("a.txt", "a");
    let b = sandbox.write("b.txt", "b");
    let outcome = run(FileOp::Rename {
        from: a.clone(),
        to: b.clone(),
    });
    assert_eq!(outcome.errors.len(), 1);
    assert_eq!(read(&b), "b");
    assert!(a.exists());
}

#[test]
fn new_folder_and_file_get_free_names() {
    let sandbox = Sandbox::new("new");
    let first = run(FileOp::NewFolder {
        parent: sandbox.0.clone(),
    });
    let second = run(FileOp::NewFolder {
        parent: sandbox.0.clone(),
    });
    assert_eq!(first.created, vec![sandbox.path("New folder")]);
    assert_eq!(second.created, vec![sandbox.path("New folder (2)")]);
    let file = run(FileOp::new_text_document(sandbox.0.clone()));
    assert_eq!(file.created, vec![sandbox.path("New Text Document.txt")]);
}

#[test]
fn delete_removes_permanently() {
    let sandbox = Sandbox::new("delete");
    sandbox.write("tree/a.txt", "a");
    let file = sandbox.write("b.txt", "b");
    let outcome = run(FileOp::Delete(vec![sandbox.path("tree"), file.clone()]));
    assert!(outcome.succeeded());
    assert!(outcome.undo.is_none());
    assert!(!file.exists() && !sandbox.path("tree").exists());
}

#[test]
fn validates_names() {
    assert!(validate_name("report.txt").is_ok());
    assert!(validate_name("  ").is_err());
    assert!(validate_name("a/b").is_err());
    assert!(validate_name("..").is_err());
    if cfg!(windows) {
        assert!(validate_name("what?").is_err());
        assert!(validate_name("con.txt").is_err());
        assert!(validate_name("trailing.").is_err());
    }
}

/// Uses the real Recycle Bin, so it only runs on request.
#[test]
#[ignore = "touches the system Recycle Bin"]
fn trash_and_restore_round_trip() {
    // Some systems delete from the temp folder without recycling, so use the
    // build directory, which is on a normal drive.
    let sandbox = Sandbox::new_in(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .as_path(),
        "trash",
    );
    let file = sandbox.write("gone.txt", "g");
    let outcome = run(FileOp::Trash(vec![file.clone()]));
    assert!(outcome.succeeded(), "{:?}", outcome.errors);
    assert!(!file.exists());
    let outcome = run(FileOp::Undo(outcome.undo.expect("undo")));
    assert!(outcome.succeeded(), "{:?}", outcome.errors);
    assert!(file.exists());
}

/// Restores and purges through the Recycle Bin view's keys. Uses the real
/// Recycle Bin, so it only runs on request.
#[cfg(not(target_os = "macos"))]
#[test]
#[ignore = "touches the system Recycle Bin"]
fn recycle_bin_view_restores_and_purges() {
    use super::trash_bin::{self, TrashKey};
    let sandbox = Sandbox::new_in(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .as_path(),
        "trash_view",
    );
    let file = sandbox.write("binned.txt", "b");
    let find = |file: &Path| {
        let listing = trash_bin::listing().expect("list the Recycle Bin");
        listing
            .iter()
            .map(|entry| TrashKey::of(&entry))
            .find(|key| key.path == file)
    };

    assert!(run(FileOp::Trash(vec![file.clone()])).succeeded());
    let key = find(&file).expect("listed after trashing");
    let outcome = run(FileOp::RestoreTrashed(vec![key]));
    assert!(outcome.succeeded(), "{:?}", outcome.errors);
    assert!(outcome.trash_changed);
    assert!(file.exists());

    assert!(run(FileOp::Trash(vec![file.clone()])).succeeded());
    let key = find(&file).expect("listed after trashing again");
    let outcome = run(FileOp::PurgeTrashed(vec![key]));
    assert!(outcome.succeeded(), "{:?}", outcome.errors);
    assert!(find(&file).is_none());
    assert!(!file.exists());
}

#[cfg(unix)]
#[test]
fn copies_keep_links_and_attributes_inside_bundles() {
    let sandbox = Sandbox::new("bundle");
    sandbox.write("Kit.framework/Versions/A/Kit", "binary");
    std::os::unix::fs::symlink("A", sandbox.path("Kit.framework/Versions/Current"))
        .expect("symlink");
    #[cfg(target_os = "macos")]
    assert!(
        std::process::Command::new("xattr")
            .args(["-w", "com.example.tag", "kept"])
            .arg(sandbox.path("Kit.framework/Versions/A/Kit"))
            .status()
            .expect("xattr")
            .success()
    );
    // KeepBoth makes a fresh copy (cloned on APFS); Replace into the existing
    // copy walks it item by item.
    for policy in [ConflictPolicy::KeepBoth, ConflictPolicy::Replace] {
        let outcome = run(FileOp::Copy {
            srcs: vec![sandbox.path("Kit.framework")],
            dst: sandbox.path("out"),
            policy,
        });
        assert!(outcome.succeeded(), "{:?}", outcome.errors);
        let current = sandbox.path("out/Kit.framework/Versions/Current");
        assert!(
            current
                .symlink_metadata()
                .expect("link")
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_link(&current).expect("read link"), Path::new("A"));
        #[cfg(target_os = "macos")]
        {
            let tag = std::process::Command::new("xattr")
                .args(["-p", "com.example.tag"])
                .arg(sandbox.path("out/Kit.framework/Versions/A/Kit"))
                .output()
                .expect("xattr");
            assert_eq!(String::from_utf8_lossy(&tag.stdout).trim(), "kept");
        }
    }
}

#[test]
fn respelling_a_name_is_not_a_conflict() {
    let sandbox = Sandbox::new("respell");
    let file = sandbox.write("notes.txt", "n");
    let other = sandbox.write("other.txt", "o");
    assert!(!super::is_respelling(&file, &other));
    let upper = sandbox.path("NOTES.txt");
    // Only a disk that ignores case sees "NOTES.txt" as the same file.
    assert_eq!(super::is_respelling(&file, &upper), upper.exists());
    let outcome = run(FileOp::Rename {
        from: file,
        to: upper,
    });
    assert!(outcome.succeeded(), "{:?}", outcome.errors);
    assert!(
        fs::read_dir(&sandbox.0)
            .expect("list")
            .flatten()
            .any(|entry| entry.file_name() == "NOTES.txt")
    );
}

fn all_contents(dir: &Path) -> Vec<String> {
    let mut contents: Vec<String> = walkdir::WalkDir::new(dir)
        .into_iter()
        .flatten()
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| read(entry.path()))
        .collect();
    contents.sort();
    contents
}

fn replace(srcs: Vec<PathBuf>, dst: PathBuf, moving: bool) -> Outcome {
    let policy = ConflictPolicy::Replace;
    run(if moving {
        FileOp::Move { srcs, dst, policy }
    } else {
        FileOp::Copy { srcs, dst, policy }
    })
}

#[cfg(unix)]
#[test]
fn a_failed_replace_keeps_the_old_file() {
    use std::os::unix::fs::PermissionsExt;
    let sandbox = Sandbox::new("failed_replace");
    let src = sandbox.write("src/x.txt", "new");
    let old = sandbox.write("dst/x.txt", "old");
    fs::set_permissions(&src, fs::Permissions::from_mode(0o000)).expect("chmod");
    if fs::read(&src).is_ok() {
        return; // root reads everything
    }
    let outcome = replace(vec![src], sandbox.path("dst"), false);
    assert_eq!(outcome.errors.len(), 1);
    assert_eq!(read(&old), "old");
}

#[test]
fn a_cancelled_replace_keeps_the_old_file_and_leaves_nothing_behind() {
    let sandbox = Sandbox::new("cancelled_replace");
    let src = sandbox.path("big.bin");
    fs::write(&src, vec![7_u8; 4 * 1024 * 1024]).expect("write");
    let old = sandbox.write("dst/big.bin", "old");
    let cancel = Control::default();
    let outcome = execute(
        1,
        FileOp::Copy {
            srcs: vec![src],
            dst: sandbox.path("dst"),
            policy: ConflictPolicy::Replace,
        },
        Origin::User,
        &cancel,
        &|event| {
            if matches!(event, super::FileOpEvent::Progress { .. }) {
                cancel.cancel();
            }
        },
    );
    assert!(outcome.cancelled);
    assert_eq!(read(&old), "old");
    assert_eq!(fs::read_dir(sandbox.path("dst")).expect("dst").count(), 1);
}

#[cfg(unix)]
#[test]
fn an_item_reached_through_a_link_is_not_replaced_with_itself() {
    use std::os::unix::fs::symlink;
    for moving in [false, true] {
        let sandbox = Sandbox::new("same_item");
        let file = sandbox.write("real/x.txt", "data");
        let nested = sandbox.write("real/tree/y.txt", "nested");
        symlink(sandbox.path("real"), sandbox.path("link")).expect("link");
        replace(
            vec![sandbox.path("link/x.txt")],
            sandbox.path("real"),
            moving,
        );
        assert_eq!(read(&file), "data");

        // The folder in the way is a link back to the source.
        fs::create_dir(sandbox.path("dst")).expect("dst");
        symlink(sandbox.path("real/tree"), sandbox.path("dst/tree")).expect("link");
        let outcome = replace(vec![sandbox.path("real/tree")], sandbox.path("dst"), moving);
        assert_eq!(outcome.errors.len(), 1);
        assert_eq!(read(&nested), "nested");
    }
}

#[cfg(unix)]
#[test]
fn links_to_one_place_can_replace_each_other() {
    let sandbox = Sandbox::new("same_links");
    let file = sandbox.write("shared.txt", "shared");
    for dir in ["src/tree", "dst/tree"] {
        fs::create_dir_all(sandbox.path(dir)).expect("dir");
        std::os::unix::fs::symlink(&file, sandbox.path(dir).join("link")).expect("link");
    }
    let outcome = replace(vec![sandbox.path("src/tree")], sandbox.path("dst"), true);
    assert!(outcome.succeeded(), "{:?}", outcome.errors);
    assert_eq!(
        fs::read_link(sandbox.path("dst/tree/link")).expect("link"),
        file
    );
}

#[test]
fn items_with_one_name_do_not_replace_each_other() {
    for policy in [ConflictPolicy::Replace, ConflictPolicy::Skip] {
        let sandbox = Sandbox::new("same_name");
        let srcs = vec![
            sandbox.write("a/x.txt", "from a"),
            sandbox.write("b/x.txt", "from b"),
        ];
        fs::create_dir(sandbox.path("dst")).expect("dst");
        let dst = sandbox.path("dst");
        let outcome = run(FileOp::Move { srcs, dst, policy });
        assert!(outcome.succeeded(), "{:?}", outcome.errors);
        assert_eq!(all_contents(&sandbox.path("dst")), ["from a", "from b"]);
    }
}

#[test]
fn files_and_folders_do_not_replace_each_other() {
    let sandbox = Sandbox::new("kinds");
    let file = sandbox.write("src/backup", "file");
    sandbox.write("dst/backup/precious.txt", "precious");
    let outcome = replace(vec![file.clone()], sandbox.path("dst"), true);
    assert_eq!(outcome.errors.len(), 1);
    assert!(file.exists() && sandbox.path("dst/backup/precious.txt").exists());

    let outcome = replace(vec![sandbox.path("dst/backup")], sandbox.path("src"), true);
    assert_eq!(outcome.errors.len(), 1);
    assert_eq!(all_contents(&sandbox.0), ["file", "precious"]);
}

#[cfg(unix)]
#[test]
fn a_named_pipe_does_not_block_a_copy() {
    let sandbox = Sandbox::new("pipe");
    fs::create_dir(sandbox.path("src")).expect("src");
    fs::create_dir(sandbox.path("dst")).expect("dst");
    let made = std::process::Command::new("mkfifo")
        .arg(sandbox.path("src/pipe"))
        .status();
    assert!(made.expect("mkfifo").success());
    let (srcs, dst) = (vec![sandbox.path("src")], sandbox.path("dst"));
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(replace(srcs, dst, false));
    });
    let outcome = finished
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the copy hangs");
    assert_eq!(outcome.errors.len(), 1);
}

#[test]
fn a_batch_may_shift_and_swap_names() {
    let sandbox = Sandbox::new("shift");
    let names = ["1.txt", "2.txt", "3.txt", "4.txt"].map(|name| sandbox.path(name));
    for path in &names[..3] {
        fs::write(path, path.file_name().expect("name").as_encoded_bytes()).expect("write");
    }
    let [one, two, three, four] = names;
    // 1→2, 2→1 and 3→4.
    let outcome = run(FileOp::RenameMany(vec![
        (one.clone(), two.clone()),
        (two.clone(), one.clone()),
        (three.clone(), four.clone()),
    ]));
    assert!(outcome.succeeded(), "{:?}", outcome.errors);
    assert_eq!(
        [read(&one), read(&two), read(&four)],
        ["2.txt", "1.txt", "3.txt"]
    );
    let outcome = run(FileOp::Undo(outcome.undo.expect("undo")));
    assert!(outcome.succeeded(), "{:?}", outcome.errors);

    // 1→2, 2→3, 3→4, and back.
    let outcome = run(FileOp::RenameMany(vec![
        (one.clone(), two.clone()),
        (two.clone(), three.clone()),
        (three.clone(), four.clone()),
    ]));
    assert!(outcome.succeeded(), "{:?}", outcome.errors);
    assert_eq!(
        [read(&two), read(&three), read(&four)],
        ["1.txt", "2.txt", "3.txt"]
    );
    let outcome = run(FileOp::Undo(outcome.undo.expect("undo")));
    assert!(outcome.succeeded(), "{:?}", outcome.errors);
    assert_eq!(
        [read(&one), read(&two), read(&three)],
        ["1.txt", "2.txt", "3.txt"]
    );

    // 1→2 is free once 2 moves on, but 4 is taken: 2 keeps its name, so 1 does too.
    fs::write(&four, "old").expect("write");
    let outcome = run(FileOp::RenameMany(vec![
        (two.clone(), four.clone()),
        (one.clone(), two.clone()),
    ]));
    assert_eq!(outcome.errors.len(), 2, "{:?}", outcome.errors);
    assert_eq!(
        [read(&one), read(&two), read(&four)],
        ["1.txt", "2.txt", "old"]
    );
}

#[cfg(target_os = "linux")]
#[test]
fn names_that_are_not_utf8_can_be_used_and_survive() {
    use std::os::unix::ffi::OsStrExt;
    let raw = std::ffi::OsStr::from_bytes(b"caf\xe9.txt");
    let sandbox = Sandbox::new("raw_names");
    fs::create_dir(sandbox.path("dst")).expect("dst");
    fs::write(sandbox.0.join(raw), "data").expect("write");
    let listed = sandbox.path("caf\u{FFFD}.txt");
    let outcome = run(FileOp::Move {
        srcs: vec![listed],
        dst: sandbox.path("dst"),
        policy: ConflictPolicy::KeepBoth,
    });
    assert!(outcome.succeeded(), "{:?}", outcome.errors);
    assert_eq!(outcome.created, [sandbox.path("dst/caf\u{FFFD}.txt")]);
    assert_eq!(read(&sandbox.path("dst").join(raw)), "data");
    let outcome = run(FileOp::Rename {
        from: sandbox.path("dst/caf\u{FFFD}.txt"),
        to: sandbox.path("dst/coffee.txt"),
    });
    assert!(outcome.succeeded(), "{:?}", outcome.errors);
    assert_eq!(read(&sandbox.path("dst/coffee.txt")), "data");
}

/// A second volume to move things to, where the system has one.
#[cfg(target_os = "linux")]
fn other_volume(name: &str) -> Option<Sandbox> {
    let shared = Path::new("/dev/shm");
    (shared.is_dir() && !super::volume::same(shared, &std::env::temp_dir().join("x")))
        .then(|| Sandbox::new_in(shared, name))
}

fn set_modified(path: &Path, secs: u64) {
    let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs);
    fs::File::options()
        .write(true)
        .open(path)
        .and_then(|file| file.set_modified(time))
        .expect("set the date");
}

#[cfg(target_os = "linux")]
fn modified(path: &Path) -> u64 {
    fs::metadata(path)
        .and_then(|meta| meta.modified())
        .expect("date")
        .duration_since(std::time::UNIX_EPOCH)
        .expect("after 1970")
        .as_secs()
}

#[cfg(target_os = "linux")]
#[test]
fn moving_to_another_volume_shows_progress_and_keeps_dates() {
    use std::os::unix::fs::PermissionsExt;
    let Some(away) = other_volume("away") else {
        return;
    };
    let sandbox = Sandbox::new("volumes");
    let big = sandbox.path("tree/sub/big.bin");
    fs::create_dir_all(sandbox.path("tree/sub")).expect("dirs");
    fs::write(&big, vec![7_u8; 8 * 1024 * 1024]).expect("write");
    set_modified(&big, 1_000_000_000);
    fs::set_permissions(&big, fs::Permissions::from_mode(0o640)).expect("chmod");
    for folder in ["tree/sub", "tree"] {
        fs::File::open(sandbox.path(folder))
            .and_then(|folder| folder.set_modified(std::time::UNIX_EPOCH))
            .expect("set the date");
    }

    let progress = std::cell::RefCell::new(Vec::new());
    let part_modes = std::cell::RefCell::new(Vec::new());
    let outcome = execute(
        1,
        FileOp::Move {
            srcs: vec![sandbox.path("tree")],
            dst: away.0.clone(),
            policy: ConflictPolicy::KeepBoth,
        },
        Origin::User,
        &Control::default(),
        &|event| {
            if let super::FileOpEvent::Progress {
                fraction, bytes, ..
            } = event
            {
                progress.borrow_mut().push((fraction, bytes));
                for entry in fs::read_dir(away.path("tree/sub")).into_iter().flatten() {
                    let entry = entry.expect("entry");
                    if entry.file_name().to_string_lossy().contains(".part") {
                        let mode = entry.metadata().expect("part").permissions().mode();
                        part_modes.borrow_mut().push(mode & 0o777);
                    }
                }
            }
        },
    );
    assert!(outcome.succeeded(), "{:?}", outcome.errors);
    let progress = progress.into_inner();
    let (first, bytes) = progress[0];
    assert!(first < 0.5, "the bar starts at {first}");
    assert_eq!(bytes.map(|(_, total)| total), Some(8 * 1024 * 1024));
    assert!(
        part_modes.into_inner().iter().all(|&mode| mode == 0o600),
        "nobody else can read the file before it has its permissions"
    );
    assert!(!sandbox.path("tree").exists());
    let moved = away.path("tree/sub/big.bin");
    assert_eq!(modified(&moved), 1_000_000_000);
    assert_eq!(
        modified(&away.path("tree/sub")),
        0,
        "folders keep theirs too"
    );
    assert_eq!(modified(&away.path("tree")), 0);
    let mode = fs::metadata(&moved).expect("moved").permissions().mode();
    assert_eq!(mode & 0o777, 0o640);

    let outcome = run(FileOp::Undo(outcome.undo.expect("undo")));
    assert!(outcome.succeeded(), "{:?}", outcome.errors);
    assert!(big.exists() && !moved.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn a_move_that_can_t_finish_keeps_the_original() {
    let Some(away) = other_volume("half") else {
        return;
    };
    let sandbox = Sandbox::new("half");
    sandbox.write("tree/a.txt", "a");
    sandbox.write("tree/z.txt", "z");
    let made = std::process::Command::new("mkfifo")
        .arg(sandbox.path("tree/m_pipe"))
        .status();
    assert!(made.expect("mkfifo").success());
    let outcome = run(FileOp::Move {
        srcs: vec![sandbox.path("tree")],
        dst: away.0.clone(),
        policy: ConflictPolicy::KeepBoth,
    });
    assert_eq!(outcome.errors.len(), 2, "{:?}", outcome.errors);
    assert!(outcome.undo.is_none());
    assert_eq!(all_contents(&sandbox.0), ["a", "z"], "nothing is lost");
    // What could be copied was, past the item that couldn't.
    assert_eq!(all_contents(&away.0), ["a", "z"]);
}

#[cfg(target_os = "linux")]
#[test]
fn cancelling_a_move_to_another_volume_leaves_no_half_there() {
    let Some(away) = other_volume("cancel_move") else {
        return;
    };
    let sandbox = Sandbox::new("cancel_move");
    fs::create_dir(sandbox.path("tree")).expect("dir");
    fs::write(sandbox.path("tree/big.bin"), vec![7_u8; 6 * 1024 * 1024]).expect("write");
    let control = Control::default();
    let outcome = execute(
        1,
        FileOp::Move {
            srcs: vec![sandbox.path("tree")],
            dst: away.0.clone(),
            policy: ConflictPolicy::KeepBoth,
        },
        Origin::User,
        &control,
        &|event| {
            if matches!(event, super::FileOpEvent::Progress { .. }) {
                control.cancel();
            }
        },
    );
    assert!(outcome.cancelled);
    assert!(sandbox.path("tree/big.bin").exists());
    assert_eq!(fs::read_dir(&away.0).expect("away").count(), 0);
}

#[test]
fn merging_a_moved_folder_moves_what_is_new_and_keeps_what_is_skipped() {
    let sandbox = Sandbox::new("merge");
    let same = sandbox.write("src/tree/same.txt", "same");
    let newer = sandbox.write("src/tree/sub/newer.txt", "new");
    sandbox.write("src/tree/sub/added.txt", "added");
    let old_same = sandbox.write("dst/tree/same.txt", "same");
    let old = sandbox.write("dst/tree/sub/newer.txt", "old text");
    sandbox.write("dst/tree/own.txt", "own");
    for (path, secs) in [
        (&same, 1_000),
        (&old_same, 1_001),
        (&newer, 9_000),
        (&old, 5_000),
    ] {
        set_modified(path, secs);
    }
    let outcome = run(FileOp::Move {
        srcs: vec![sandbox.path("src/tree")],
        dst: sandbox.path("dst"),
        policy: ConflictPolicy::ReplaceChanged,
    });
    assert!(outcome.succeeded(), "{:?}", outcome.errors);
    assert_eq!((outcome.replaced, outcome.skipped), (1, 1));
    assert_eq!(
        all_contents(&sandbox.path("dst")),
        ["added", "new", "own", "same"]
    );
    // The skipped file wasn't moved, so it is still where it was.
    assert_eq!(all_contents(&sandbox.path("src")), ["same"]);
    assert!(!sandbox.path("src/tree/sub").exists());

    let outcome = replace(vec![sandbox.path("src/tree")], sandbox.path("dst"), true);
    assert!(outcome.succeeded(), "{:?}", outcome.errors);
    assert!(!sandbox.path("src/tree").exists());
}

#[test]
fn older_or_changed_files_can_be_replaced_alone() {
    for (policy, expected) in [
        (ConflictPolicy::ReplaceOlder, ["cut", "new", "old!"]),
        (ConflictPolicy::ReplaceChanged, ["whole", "new", "back"]),
    ] {
        let sandbox = Sandbox::new("policy");
        // (name, what is copied, its date, what is there, its date)
        for (name, new, new_date, old, old_date) in [
            ("a_cut_short", "whole", 5_000, "cut", 5_000),
            ("b_newer", "new", 9_000, "was", 5_000),
            ("c_older", "back", 1_000, "old!", 5_000),
        ] {
            set_modified(&sandbox.write(&format!("src/tree/{name}"), new), new_date);
            set_modified(&sandbox.write(&format!("dst/tree/{name}"), old), old_date);
        }
        let outcome = run(FileOp::Copy {
            srcs: vec![sandbox.path("src/tree")],
            dst: sandbox.path("dst"),
            policy,
        });
        assert!(outcome.succeeded(), "{:?}", outcome.errors);
        let result = ["a_cut_short", "b_newer", "c_older"]
            .map(|name| read(&sandbox.path("dst/tree").join(name)));
        assert_eq!(result, expected, "{policy:?}");
    }
}

/// Dolphin keeps tags, ratings and comments there.
#[cfg(target_os = "linux")]
#[test]
fn copies_keep_extended_attributes() {
    use rustix::fs::{XattrFlags, getxattr, setxattr};
    let sandbox = Sandbox::new("tags");
    let file = sandbox.write("tree/photo.jpg", "p");
    for item in [&file, &sandbox.path("tree")] {
        if setxattr(item, "user.xdg.tags", b"holiday", XattrFlags::empty()).is_err() {
            return; // This disk can't hold any.
        }
    }
    let outcome = run(FileOp::Duplicate(vec![sandbox.path("tree")]));
    assert!(outcome.succeeded(), "{:?}", outcome.errors);
    for item in ["tree - Copy", "tree - Copy/photo.jpg"] {
        let mut tags = [0; 16];
        let length = getxattr(sandbox.path(item), "user.xdg.tags", &mut tags).expect("tags");
        assert_eq!(&tags[..length], b"holiday", "{item}");
    }
}

#[test]
fn links_and_pasted_contents_become_new_items() {
    let sandbox = Sandbox::new("contents");
    let outcome = run(FileOp::NewFile {
        parent: sandbox.0.clone(),
        name: "Pasted text.txt".into(),
        contents: super::Contents::Text("héllo".into()),
    });
    assert_eq!(read(&outcome.created[0]), "héllo");
    let outcome = run(FileOp::NewFile {
        parent: sandbox.0.clone(),
        name: "Pasted image.png".into(),
        contents: super::Contents::Image(image::RgbaImage::new(3, 2)),
    });
    assert_eq!(
        image::image_dimensions(&outcome.created[0]).expect("a picture"),
        (3, 2)
    );

    sandbox.write("models/a.bin", "a");
    fs::create_dir(sandbox.path("links")).expect("dir");
    fs::create_dir(sandbox.path("copy")).expect("dir");
    let outcome = run(FileOp::Link {
        srcs: vec![sandbox.path("models")],
        dst: sandbox.path("links"),
    });
    assert!(outcome.succeeded(), "{:?}", outcome.errors);
    let link = sandbox.path("links/models");
    assert!(link.symlink_metadata().expect("link").is_symlink());
    assert_eq!(read(&link.join("a.bin")), "a");

    // Copies and deletes treat the link as a link, not as what is in it.
    let outcome = run(FileOp::Copy {
        srcs: vec![link.clone()],
        dst: sandbox.0.join("copy"),
        policy: ConflictPolicy::KeepBoth,
    });
    assert!(outcome.succeeded(), "{:?}", outcome.errors);
    let copy = sandbox.path("copy/models");
    assert!(copy.symlink_metadata().expect("copy").is_symlink());
    let outcome = run(FileOp::Delete(vec![link.clone(), copy.clone()]));
    assert!(outcome.succeeded(), "{:?}", outcome.errors);
    assert!(!super::exists(&link) && !super::exists(&copy));
    assert_eq!(read(&sandbox.path("models/a.bin")), "a");
}

mod scheduling {
    use super::super::{ConflictPolicy, FileOp, FileOpEvent, Origin, Outcome, Worker};
    use super::{Sandbox, read};
    use std::fs;
    use std::sync::mpsc::{Receiver, channel};
    use std::time::Duration;

    const SOON: Duration = Duration::from_secs(10);

    fn worker() -> (Worker, Receiver<FileOpEvent>) {
        let (sender, events) = channel();
        let sender = std::sync::Mutex::new(sender);
        let worker = Worker::new(move |event| {
            let _ = sender.lock().expect("sender").send(event);
        });
        (worker, events)
    }

    fn finished(events: &Receiver<FileOpEvent>) -> Outcome {
        loop {
            if let FileOpEvent::Finished(outcome) = events.recv_timeout(SOON).expect("an event") {
                return outcome;
            }
        }
    }

    /// Starts a copy that stands still until it is resumed or cancelled.
    fn paused_copy(worker: &Worker, events: &Receiver<FileOpEvent>, sandbox: &Sandbox) -> u64 {
        let big = sandbox.path("big.bin");
        // Sparse, so it takes no time to make, but copying it does.
        let file = fs::File::create(&big).expect("create");
        file.set_len(4 << 30).expect("size");
        fs::create_dir_all(sandbox.path("dst")).expect("dst");
        let id = worker.submit(
            FileOp::Copy {
                srcs: vec![big],
                dst: sandbox.path("dst"),
                policy: ConflictPolicy::KeepBoth,
            },
            Origin::User,
        );
        loop {
            match events.recv_timeout(SOON).expect("progress") {
                FileOpEvent::Progress { .. } => break,
                FileOpEvent::Started { .. } => {}
                FileOpEvent::Finished(outcome) => panic!("too fast: {outcome:?}"),
            }
        }
        worker.set_paused(id, true);
        id
    }

    #[test]
    fn a_long_copy_only_holds_up_what_touches_its_items() {
        let sandbox = Sandbox::new("lanes");
        let note = sandbox.write("dst/note.txt", "n");
        let (worker, events) = worker();
        let copy = paused_copy(&worker, &events, &sandbox);

        // Another item, even one in the folder copied to, is free.
        let rename = worker.submit(
            FileOp::Rename {
                from: note,
                to: sandbox.path("dst/renamed.txt"),
            },
            Origin::User,
        );
        let outcome = finished(&events);
        assert_eq!(outcome.id, rename);
        assert!(outcome.succeeded(), "{:?}", outcome.errors);
        assert_eq!(read(&sandbox.path("dst/renamed.txt")), "n");

        // Deleting what is being copied waits, and so does another copy.
        let delete = worker.submit(FileOp::Delete(vec![sandbox.path("big.bin")]), Origin::User);
        let second = worker.submit(
            FileOp::Duplicate(vec![sandbox.path("dst/renamed.txt")]),
            Origin::User,
        );
        std::thread::sleep(Duration::from_millis(100));
        assert!(sandbox.path("big.bin").exists());

        // A waiting one can be called off at once.
        worker.cancel(second);
        let outcome = finished(&events);
        assert_eq!(outcome.id, second);
        assert!(outcome.cancelled);
        assert_eq!(fs::read_dir(sandbox.path("dst")).expect("dst").count(), 2);

        worker.cancel(copy);
        assert_eq!(finished(&events).id, copy);
        assert_eq!(finished(&events).id, delete);
        assert!(!sandbox.path("big.bin").exists());
        assert_eq!(fs::read_dir(sandbox.path("dst")).expect("dst").count(), 1);
    }

    #[test]
    fn operations_on_one_item_keep_their_order() {
        let sandbox = Sandbox::new("order");
        sandbox.write("0.txt", "x");
        let (worker, events) = worker();
        for step in 0..50 {
            worker.submit(
                FileOp::Rename {
                    from: sandbox.path(&format!("{step}.txt")),
                    to: sandbox.path(&format!("{}.txt", step + 1)),
                },
                Origin::User,
            );
        }
        for _ in 0..50 {
            let outcome = finished(&events);
            assert!(outcome.succeeded(), "{:?}", outcome.errors);
        }
        assert!(sandbox.path("50.txt").exists());
    }
}
