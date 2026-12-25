//! The Archives plugin with each program that is installed here.

use super::sandbox::{self, JobLink, Vm};
use super::{CallContext, TargetInfo, permissions::PermissionSet};
use mlua::{Table, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn load() -> Vm {
    load_plugin("io.github.cicalooo.archives")
}

fn load_plugin(id: &str) -> Vm {
    let code = super::discovery::bundled()
        .into_iter()
        .find(|code| code.id() == id)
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
    pack_with(vm, paths, name, format, "normal", "")
}

fn pack_with(
    vm: &Vm,
    paths: &[PathBuf],
    name: &str,
    format: &str,
    level: &str,
    password: &str,
) -> Option<String> {
    let run = vm.handler(&["actions", "pack", "run"]).expect("handler");
    let ctx = vm.context(&context(paths)).expect("ctx");
    let values: Table = vm.lua.create_table().expect("table");
    values.set("name", name).expect("name");
    values.set("format", format).expect("format");
    values.set("level", level).expect("level");
    values.set("password", password).expect("password");
    error_in(&vm.call(&run, (ctx, values), None).expect("runs"))
}

fn extract(vm: &Vm, archive: &Path) -> Option<String> {
    extract_with(vm, archive, None)
}

fn extract_with(vm: &Vm, archive: &Path, password: Option<&str>) -> Option<String> {
    let action = if password.is_some() {
        "extract_locked"
    } else {
        "extract"
    };
    let run = vm
        .handler(&["actions", action, "run_item"])
        .expect("handler");
    let values: Table = vm.lua.create_table().expect("table");
    values.set("password", password).expect("password");
    let ctx: Table = vm.context(&context(&[archive.to_path_buf()])).expect("ctx");
    let item: Table = ctx
        .get::<Table>("targets")
        .and_then(|targets| targets.get(1))
        .expect("item");
    error_in(&vm.call(&run, (ctx, item, values), None).expect("runs"))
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
    for tool in [2, 3, 4, 5, 7] {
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
    let Some((vm, _)) = plugin(&[4, 2]) else {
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

#[test]
fn passwords_and_levels_work_with_every_program() {
    let vm = load();
    let base = folder("archive_levels");
    let from = base.join("from");
    std::fs::create_dir_all(from.join("photos")).expect("dirs");
    std::fs::write(from.join("photos/a.txt"), "photo").expect("write");
    for level in ["fast", "best"] {
        for (format, ext) in [
            ("zip", "zip"),
            ("7z", "7z"),
            ("gz", "tar.gz"),
            ("xz", "tar.xz"),
            ("zst", "tar.zst"),
        ] {
            for tool in 1..=8 {
                let Some((only, name)) = plugin(&[tool]) else {
                    continue;
                };
                let packed = pack_with(&only, &[from.join("photos")], "l", format, level, "");
                if let Some(error) = packed {
                    let missing = error.starts_with("no program that makes")
                        || error.contains("Cannot exec")
                        || error.contains("not found");
                    assert!(missing, "{name} {format} {level}: {error}");
                    continue;
                }
                let archive = base.join(format!("l.{ext}"));
                std::fs::rename(from.join(format!("l.{ext}")), &archive).expect("packed");
                assert_eq!(extract(&vm, &archive), None, "{name} {format} {level}");
                assert_eq!(read(&base.join("photos/a.txt")), "photo", "{name} {format}");
                std::fs::remove_dir_all(base.join("photos")).expect("clean up");
            }
        }
    }

    for format in ["zip", "7z"] {
        let photos = [from.join("photos")];
        let packed = pack_with(&vm, &photos, "locked", format, "normal", "let me in");
        if packed.is_some_and(|error| error.starts_with("only 7-Zip")) {
            continue;
        }
        let archive = base.join(format!("locked.{format}"));
        std::fs::rename(from.join(format!("locked.{format}")), &archive).expect("packed");
        let error = extract(&vm, &archive).expect("asks for one");
        assert!(error.starts_with("it has a password"), "{format}: {error}");
        let error = extract_with(&vm, &archive, Some("wrong")).expect("refuses");
        assert_eq!(error, "the password is wrong", "{format}");
        // The app moves what is left to the trash, which the test doesn't run.
        let _ = std::fs::remove_dir_all(base.join("photos"));
        let _ = std::fs::remove_dir_all(base.join("locked"));
        assert_eq!(extract_with(&vm, &archive, Some("let me in")), None);
        assert_eq!(read(&base.join("photos/a.txt")), "photo", "{format}");
        std::fs::remove_dir_all(base.join("photos")).expect("clean up");
    }
    let _ = std::fs::remove_dir_all(base);
}

#[test]
fn a_split_archive_is_extracted_once() {
    let vm = load();
    let [stem, first, later, alone]: [Value; 4] = vm
        .lua
        .load(
            "local tools = require('lib.tools')
             local all = { 'a.part01.rar', 'a.part02.rar' }
             return { tools.stem('a.part01.rar'), tools.later_part(all[1], all),
                      tools.later_part(all[2], all), tools.later_part(all[2], { all[2] }) }",
        )
        .eval()
        .expect("runs");
    assert_eq!(stem.to_string().expect("text"), "a");
    assert_eq!(first, Value::Boolean(false));
    assert_eq!(later, Value::Boolean(true));
    assert_eq!(alone, Value::Boolean(false));
}

/// Runs an action of the `WinRAR` plugin with form values given as a Lua table.
fn rar(vm: &Vm, action: &str, paths: &[PathBuf], values: &str) -> Option<String> {
    let ctx: Table = vm.context(&context(paths)).expect("ctx");
    let values: Table = vm.lua.load(values).eval().expect("values");
    if action == "extract" {
        let item: Table = ctx
            .get::<Table>("targets")
            .and_then(|targets| targets.get(1))
            .expect("item");
        let run = vm
            .handler(&["actions", action, "run_item"])
            .expect("handler");
        error_in(&vm.call(&run, (ctx, item, values), None).expect("runs"))
    } else {
        let run = vm.handler(&["actions", action, "run"]).expect("handler");
        error_in(&vm.call(&run, (ctx, values), None).expect("runs"))
    }
}

#[test]
fn winrar_makes_changes_and_extracts_archives() {
    let installed = std::process::Command::new("rar").arg("-inul").output();
    if installed.is_err() {
        return;
    }
    let vm = load_plugin("io.github.cicalooo.winrar");
    let base = folder("winrar");
    let photos = base.join("photos");
    std::fs::create_dir_all(&photos).expect("dirs");
    std::fs::write(photos.join("a b.txt"), "photo").expect("write");
    std::fs::write(photos.join("x.tmp"), "junk").expect("write");
    let noise: Vec<u8> = (0..400_000_u32)
        .map(|n| (n.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    std::fs::write(photos.join("noise.bin"), noise).expect("write");
    let odd = ["-dash.txt", "@at.txt"].map(|name| base.join(name));
    for path in &odd {
        std::fs::write(path, "odd").expect("write");
    }
    let run = |action: &str, paths: &[PathBuf], values: &str| rar(&vm, action, paths, values);
    let into = |name: &str, more: &str| {
        let to = base.join(name).display().to_string();
        format!("{{ folder = [[{to}]], own = true, exists = 'skip', {more} }}")
    };

    // With a password that also hides the names, leaving files out.
    let made = "{ name = 'p', exists = 'new', level = '5', password = 'let me in', hide_names = true,
                  recovery = 5, solid = true, dictionary = '4m', test = true, exclude = '*.tmp; *.bak' }";
    assert_eq!(run("create", std::slice::from_ref(&photos), made), None);
    let archive = [base.join("p.rar")];
    let error = run("extract", &archive, &into("out", "")).expect("locked");
    assert_eq!(error, "it has a password");
    let error = run("extract", &archive, &into("out", "password = 'no'")).expect("locked");
    assert_eq!(error, "the password is wrong");
    let right = into("out", "password = 'let me in'");
    assert_eq!(run("extract", &archive, &right), None);
    assert_eq!(read(&base.join("out/p/photos/a b.txt")), "photo");
    assert!(!base.join("out/p/photos/x.tmp").exists());

    // Another one keeps the first, and names that look like options work.
    let another = "{ name = 'p', exists = 'new', level = '3' }";
    assert_eq!(run("create", &odd, another), None);
    let archive = [base.join("p (2).rar")];
    assert_eq!(run("extract", &archive, &into("odd", "")), None);
    assert_eq!(read(&base.join("odd/p (2)/@at.txt")), "odd");
    assert_eq!(read(&base.join("odd/p (2)/-dash.txt")), "odd");

    // Changes to an archive that is there.
    let add = "{ name = 'p (2)', exists = 'add', level = '3' }";
    assert_eq!(run("create", std::slice::from_ref(&photos), add), None);
    for tool in [
        "{ tool = 'test' }",
        "{ tool = 'comment', comment = 'from the test', password = 'ignored' }",
        "{ tool = 'rename', from = '@at.txt', to = 'at.txt' }",
        "{ tool = 'delete', masks = 'photos/*.tmp' }",
        "{ tool = 'recovery', recovery = 3 }",
        "{ tool = 'find', text = 'photo' }",
        "{ tool = 'custom', command = 'ch -tl' }",
        "{ tool = 'sfx' }",
        "{ tool = 'lock' }",
    ] {
        assert_eq!(run("tools", &archive, tool), None, "{tool}");
    }
    let error = run("tools", &archive, "{ tool = 'sfx' }").expect("refuses");
    assert!(error.ends_with("exists already"), "{error}");
    let error = run("tools", &archive, "{ tool = 'delete', masks = '*' }").expect("locked");
    assert!(error.starts_with("the archive is locked"), "{error}");
    let listed = std::process::Command::new("rar")
        .args(["v", "--"])
        .arg(&archive[0])
        .output()
        .expect("lists");
    let listed = String::from_utf8_lossy(&listed.stdout).into_owned();
    assert!(listed.contains("from the test"), "{listed}");
    assert!(
        !listed.contains("@at.txt") && !listed.contains("x.tmp"),
        "{listed}"
    );

    // Parts get a folder, and a missing one can be made up for.
    let split =
        "{ name = 'split', exists = 'new', level = '0', volume = '100k', recovery_volumes = 1 }";
    assert_eq!(run("create", std::slice::from_ref(&photos), split), None);
    let parts = base.join("split");
    std::fs::remove_file(parts.join("split.part2.rar")).expect("a part");
    let first = [parts.join("split.part1.rar")];
    assert_eq!(run("tools", &first, "{ tool = 'rebuild' }"), None);
    assert_eq!(
        run("extract", &first, &into("whole", "only = '*.txt'")),
        None
    );
    assert_eq!(read(&base.join("whole/split/photos/a b.txt")), "photo");
    assert!(!base.join("whole/split/photos/noise.bin").exists());

    let junk = base.join("junk.rar");
    std::fs::write(&junk, "not an archive").expect("write");
    let error = run("extract", &[junk], &into("junk", "")).expect("fails");
    assert!(error.contains("not a RAR archive"), "{error}");
    let _ = std::fs::remove_dir_all(base);
}

#[test]
fn winrar_reads_switches_and_listings() {
    let vm = load_plugin("io.github.cicalooo.winrar");
    let text: String = vm
        .lua
        .load(
            r#"local rar = require("lib.args")
            local function show(list) return table.concat(list, "|") end
            local files = rar.contents({ "Archive: a.rar", "        Name: CMT", "        Type: Service",
              "        Name: a: b.txt", "        Type: File", "        Size: 12", " Packed size: 7",
              "       mtime: 2026-12-25 21:07:09,462975681", "        Name: d", "        Type: Directory" })
            return show({
              show(rar.split([[-x"my files" -tl '']])),
              tostring(rar.split('-x"open')),
              show(rar.masks("*.tmp;  a b ;")),
              show(rar.tool({ tool = "custom", command = "ch -tl b.txt" }, "/a.rar")),
              #files .. files[1].name .. files[1].size .. files[1].packed .. files[1].modified,
              tostring(files[2].folder),
            })"#,
        )
        .eval()
        .expect("runs");
    assert_eq!(
        text,
        "-xmy files|-tl||nil|*.tmp|a b|ch|-y|-idc|-@|-p-|-tl|--|/a.rar|b.txt|\
         2a: b.txt1272026-12-25 21:07:09|true"
    );
}

/// Every form is valid, and its default values pass its own check.
#[test]
fn archive_forms_are_valid() {
    let base = folder("archive_forms");
    let paths = [base.join("a.rar"), base.join("b.rar")];
    for (id, action) in [
        ("io.github.cicalooo.archives", "pack"),
        ("io.github.cicalooo.winrar", "create"),
        ("io.github.cicalooo.winrar", "extract"),
        ("io.github.cicalooo.winrar", "tools"),
    ] {
        let vm = load_plugin(id);
        let ctx = vm.context(&context(&paths)).expect("ctx");
        let build = vm.handler(&["actions", action, "form"]).expect("form");
        let form = vm.call(&build, ctx.clone(), None).expect("builds");
        let form: super::form::Form =
            mlua::LuaSerdeExt::from_value(&vm.lua, form).expect("valid form");
        form.check().expect("schema");
        // Without rar there is only the reason.
        if form.blocked {
            continue;
        }
        let state = super::form::FormState::new(form, None);
        let values = state.form.validate(&state.values).expect("defaults");
        let values: Value = mlua::LuaSerdeExt::to_value(&vm.lua, &values).expect("values");
        let check = vm.handler(&["actions", action, "validate"]).expect("check");
        let errors: Value = vm.call(&check, (ctx, values), None).expect("checks");
        let count = errors
            .as_table()
            .map_or(0, |errors| errors.clone().pairs::<String, String>().count());
        assert_eq!(count, 0, "{id} {action}: {errors:?}");
    }
    let _ = std::fs::remove_dir_all(base);
}
