//! The Archives plugin with each program that is installed here.

use super::sandbox::{self, JobLink, Vm};
use super::{CallContext, TargetInfo, permissions::PermissionSet};
use mlua::{Table, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn load() -> Vm {
    let code = super::discovery::bundled()
        .into_iter()
        .find(|code| code.id() == "io.github.cicalooo.archives")
        .expect("bundled");
    super::DISCARD_MESSAGES.set(true);
    let permissions = PermissionSet::from_manifest(&code.manifest.permissions);
    sandbox::create(&code, permissions, Arc::default(), Some(JobLink::new(1)))
        .expect("plugin loads")
}

/// The plugin allowed to use only the programs at these places in its list.
/// `None` when they aren't installed.
fn plugin(only: &[usize]) -> Option<(Vm, String)> {
    let vm = load();
    let only: Vec<String> = only.iter().map(ToString::to_string).collect();
    let name: Option<String> = vm
        .lua
        .load(format!(
            "local tools = require('lib.tools')
             local found, names = {{}}, {{}}
             for _, index in ipairs({{ {} }}) do
               local tool = tools.tools[index]
               found[#found + 1] = tool
               names[#names + 1] = tool.cmd
             end
             tools.tools = found
             local reads = #tools.readers('zip') + #tools.readers('tar') > 0
             local writes = #tools.writers('/x.zip', {{ 'x' }}, 'zip')
                 + #tools.writers('/x.tar.gz', {{ 'x' }}, 'gz') > 0
             return (reads or writes) and table.concat(names, '+') or ''",
            only.join(", ")
        ))
        .eval()
        .expect("tool");
    name.filter(|name| !name.is_empty()).map(|name| (vm, name))
}

fn context(paths: &[PathBuf]) -> CallContext {
    let targets = paths
        .iter()
        .map(|path| TargetInfo {
            path: path.clone(),
            is_dir: path.is_dir(),
            size: 0,
            modified: 0,
        })
        .collect();
    CallContext {
        dir: paths[0].parent().map(Path::to_path_buf),
        targets,
        ..Default::default()
    }
}

/// What the job answered: nothing when it worked, else the error.
fn error_in(result: &Value) -> Option<String> {
    match result {
        Value::Nil => None,
        Value::Table(table) => table.get("error").expect("error"),
        other => panic!("{other:?}"),
    }
}

fn pack(vm: &Vm, paths: &[PathBuf], name: &str, format: &str) -> Option<String> {
    let run = vm.handler(&["actions", "pack", "run"]).expect("handler");
    let ctx = vm.context(&context(paths)).expect("ctx");
    let values: Table = vm.lua.create_table().expect("table");
    values.set("name", name).expect("name");
    values.set("format", format).expect("format");
    error_in(&vm.call(&run, (ctx, values), None).expect("runs"))
}

fn extract(vm: &Vm, archive: &Path) -> Option<String> {
    let run = vm
        .handler(&["actions", "extract", "run_item"])
        .expect("handler");
    let ctx: Table = vm.context(&context(&[archive.to_path_buf()])).expect("ctx");
    let item: Table = ctx
        .get::<Table>("targets")
        .and_then(|targets| targets.get(1))
        .expect("item");
    error_in(&vm.call(&run, (ctx, item), None).expect("runs"))
}

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dirfleet_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

#[test]
fn every_program_packs_and_extracts_without_touching_other_items() {
    let mut tried = Vec::new();
    let tools: usize = load()
        .lua
        .load("return #require('lib.tools').tools")
        .eval()
        .expect("count");
    let mut groups: Vec<Vec<usize>> = (1..=tools).map(|tool| vec![tool]).collect();
    // unzip only reads and zip only writes, so those are tried together.
    groups.push(vec![tools - 1, tools]);
    for (number, group) in groups.iter().enumerate() {
        let Some((vm, name)) = plugin(group) else {
            continue;
        };
        for (format, ext) in [
            ("zip", "zip"),
            ("7z", "7z"),
            ("gz", "tar.gz"),
            ("xz", "tar.xz"),
            ("zst", "tar.zst"),
        ] {
            let base = folder(&format!("archive_{number}_{format}"));
            let (from, to) = (base.join("from"), base.join("to"));
            std::fs::create_dir_all(from.join("photos/2026")).expect("dirs");
            std::fs::create_dir_all(&to).expect("dirs");
            std::fs::write(from.join("photos/2026/a b.txt"), "photo").expect("write");
            // Names that look like options, or like a list of files.
            std::fs::write(from.join("-dash.txt"), "dash").expect("write");
            std::fs::write(from.join("@at.txt"), "at").expect("write");

            // A folder of its own is extracted as it is.
            if let Some(error) = pack(&vm, &[from.join("photos")], "photos", format) {
                // GNU tar leaves the compressing to programs of their own.
                let missing = error.starts_with("no program that makes")
                    || error.contains("Cannot exec")
                    || error.contains("not found");
                assert!(missing, "{name} {format}: {error}");
                continue;
            }
            let archive = to.join(format!("backup.{ext}"));
            std::fs::rename(from.join(format!("photos.{ext}")), &archive).expect("packed");
            match extract(&vm, &archive) {
                Some(error) if error.starts_with("no program that extracts") => continue,
                Some(error) => panic!("{name} {format}: {error}"),
                None => {}
            }
            assert_eq!(read(&to.join("photos/2026/a b.txt")), "photo", "{name}");
            // Again: the folder that is there stays as it is.
            std::fs::write(to.join("photos/2026/a b.txt"), "changed").expect("write");
            assert_eq!(extract(&vm, &archive), None, "{name} {format}");
            assert_eq!(read(&to.join("photos/2026/a b.txt")), "changed", "{name}");
            assert_eq!(
                read(&to.join("backup/photos/2026/a b.txt")),
                "photo",
                "{name} {format}"
            );

            // Loose files get a folder, and an existing archive stays.
            let loose = ["-dash.txt", "@at.txt"].map(|name| from.join(name));
            std::fs::write(from.join(format!("loose.{ext}")), "mine").expect("write");
            assert_eq!(pack(&vm, &loose, "loose", format), None, "{name} {format}");
            assert_eq!(read(&from.join(format!("loose.{ext}"))), "mine");
            let archive = to.join(format!("loose.{ext}"));
            std::fs::rename(from.join(format!("loose (2).{ext}")), &archive).expect("packed");
            assert_eq!(extract(&vm, &archive), None, "{name} {format}");
            assert_eq!(read(&to.join("loose/-dash.txt")), "dash", "{name} {format}");
            assert_eq!(read(&to.join("loose/@at.txt")), "at", "{name} {format}");
            assert!(!to.join("-dash.txt").exists());

            // What isn't an archive says so.
            let broken = to.join(format!("broken.{ext}"));
            std::fs::write(&broken, "not an archive").expect("write");
            assert!(extract(&vm, &broken).is_some(), "{name} {format}");
            assert!(!to.join("broken").exists(), "{name} {format}");
            tried.push(format!("{name} {format}"));
            let _ = std::fs::remove_dir_all(base);
        }
    }
    eprintln!("tried {tried:?}");
}

#[test]
fn an_archive_with_a_password_says_so_and_leaves_nothing() {
    let base = folder("archive_password");
    std::fs::write(base.join("a.txt"), "secret").expect("write");
    // Only made by one of them, but all have to say it.
    let packed = std::process::Command::new("7z")
        .args(["a", "-pletmein", "locked.zip", "a.txt"])
        .current_dir(&base)
        .output();
    if !packed.is_ok_and(|output| output.status.success()) {
        return;
    }
    std::fs::remove_file(base.join("a.txt")).expect("clean up");
    for tool in [1, 2, 4, 5, 6] {
        let Some((vm, name)) = plugin(&[tool]) else {
            continue;
        };
        let error = extract(&vm, &base.join("locked.zip")).expect("fails");
        assert!(error.starts_with("it has a password"), "{name}: {error}");
        // The app moves it to the trash, which the test doesn't run.
        let _ = std::fs::remove_file(base.join("a.txt"));
    }
    let _ = std::fs::remove_dir_all(base);
}

#[test]
fn a_program_that_gives_up_leaves_its_place_to_the_next() {
    let base = folder("archive_places");
    let from = base.join("from");
    std::fs::create_dir_all(from.join("photos")).expect("dirs");
    std::fs::write(from.join("photos/a.txt"), "photo").expect("write");
    let Some((vm, _)) = plugin(&[1, 4]) else {
        return;
    };
    let both: usize = vm
        .lua
        .load("return #require('lib.tools').readers('zip')")
        .eval()
        .expect("count");
    if both < 2 {
        return;
    }
    assert_eq!(pack(&vm, &[from.join("photos")], "backup", "zip"), None);
    let archive = base.join("backup.zip");
    std::fs::rename(from.join("backup.zip"), &archive).expect("packed");

    let give_up = |vm: &Vm, tool: usize| {
        vm.lua
            .load(format!(
                "local tool = require('lib.tools').tools[{tool}]
                 local extract = tool.extract
                 tool.extract = function(archive, folder)
                   dirfleet.fs.mkdir(folder .. '/photos')
                   return {{ '--no-such-option' }}
                 end"
            ))
            .exec()
            .expect("tool");
    };
    give_up(&vm, 1);
    assert_eq!(extract(&vm, &archive), None);
    assert_eq!(read(&base.join("photos/a.txt")), "photo");
    assert!(!base.join("backup").exists());

    // Damaged for both: what came out so far is worth mentioning.
    std::fs::remove_dir_all(base.join("photos")).expect("clean up");
    give_up(&vm, 2);
    let error = extract(&vm, &archive).expect("fails");
    assert!(!error.contains("is in"), "nothing came out: {error}");
    std::fs::remove_dir_all(base.join("photos")).expect("clean up");
    std::fs::create_dir_all(base.join("backup")).expect("dirs");
    vm.lua
        .load(
            "local tool = require('lib.tools').tools[2]
             tool.extract = function(archive, folder)
               dirfleet.fs.mkdir(folder .. '/photos')
               dirfleet.fs.write_text(folder .. '/photos/half.txt', 'half')
               return { '--no-such-option' }
             end",
        )
        .exec()
        .expect("tool");
    let error = extract(&vm, &archive).expect("fails");
    assert!(error.ends_with("is in photos)"), "{error}");
    let _ = std::fs::remove_dir_all(base);
}
