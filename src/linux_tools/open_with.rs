//! The installed apps that open a file, as the freedesktop.org desktop entry
//! and MIME apps specifications describe them.

use crate::helper::DetachedSpawn as _;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

const FOLDER: &str = "inode/directory";
const TEXT: &str = "text/plain";

/// An installed app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct App {
    /// The name of its desktop entry, such as `org.kde.kate.desktop`.
    id: String,
    pub name: String,
    exec: String,
    /// Has no window of its own.
    terminal: bool,
    mime_types: Vec<String>,
}

/// The keys of the `[Desktop Entry]` group.
fn entry_keys(text: &str) -> HashMap<&str, &str> {
    text.lines()
        .map(str::trim)
        .skip_while(|line| *line != "[Desktop Entry]")
        .skip(1)
        .take_while(|line| !line.starts_with('['))
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.trim(), value.trim()))
        .collect()
}

fn list(value: &str) -> impl Iterator<Item = String> + '_ {
    value
        .split(';')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
}

impl App {
    /// Reads a desktop entry. `None` for anything that can't open files.
    fn parse(id: String, text: &str, languages: &[String]) -> Option<Self> {
        let keys = entry_keys(text);
        let is = |key: &str| keys.get(key) == Some(&"true");
        if keys.get("Type") != Some(&"Application") || is("Hidden") {
            return None;
        }
        if let Some(program) = keys.get("TryExec")
            && !super::command_exists(program)
        {
            return None;
        }
        let name = languages
            .iter()
            .find_map(|language| keys.get(format!("Name[{language}]").as_str()))
            .or_else(|| keys.get("Name"))?;
        Some(Self {
            id,
            name: (*name).to_owned(),
            exec: (*keys.get("Exec")?).to_owned(),
            terminal: is("Terminal"),
            mime_types: keys.get("MimeType").copied().map(list)?.collect(),
        })
    }

    /// The program to run and its arguments, once for every group of files
    /// it takes at a time.
    fn commands(&self, files: &[PathBuf]) -> Vec<Vec<OsString>> {
        let words = split_exec(&self.exec);
        let code = |code: char| {
            let code = format!("%{code}");
            words.iter().any(|word| word.contains(&code))
        };
        let takes_many = code('F') || code('U');
        let takes_one = code('f') || code('u');
        let groups: Vec<&[PathBuf]> = if takes_many {
            vec![files]
        } else {
            files.chunks(1).collect()
        };
        groups
            .into_iter()
            .map(|files| {
                let mut command = Vec::new();
                for word in &words {
                    match word.as_str() {
                        "%F" => command.extend(files.iter().map(|file| file.clone().into())),
                        "%U" => {
                            command.extend(files.iter().map(|file| super::file_uri(file).into()));
                        }
                        _ => command.extend(self.fill_in(word, files.first())),
                    }
                }
                // Entries written without a code still mean to be given the file.
                if !takes_many && !takes_one {
                    command.extend(files.iter().map(|file| file.clone().into()));
                }
                command
            })
            .collect()
    }

    /// `word` with its field codes replaced; `None` when nothing is left.
    fn fill_in(&self, word: &str, file: Option<&PathBuf>) -> Option<OsString> {
        let mut result = OsString::new();
        let mut had_code = false;
        let mut chars = word.chars();
        while let Some(c) = chars.next() {
            if c != '%' {
                result.push(c.to_string());
                continue;
            }
            had_code = true;
            match (chars.next(), file) {
                (Some('%'), _) => result.push("%"),
                (Some('f'), Some(file)) => result.push(file),
                (Some('u'), Some(file)) => result.push(super::file_uri(file)),
                (Some('c'), _) => result.push(&self.name),
                // Icons and codes that are no longer used.
                _ => {}
            }
        }
        (!result.is_empty() || !had_code).then_some(result)
    }

    /// Opens `files` with the app.
    pub fn open(&self, files: &[PathBuf]) -> std::io::Result<()> {
        for mut words in self.commands(files) {
            if self.terminal {
                let terminal = super::default_terminal();
                let mut wrapped = vec![OsString::from(&terminal)];
                wrapped.extend(terminal_flag(&terminal).map(OsString::from));
                wrapped.append(&mut words);
                words = wrapped;
            }
            let Some((program, arguments)) = words.split_first() else {
                continue;
            };
            let mut command = Command::new(program);
            command.args(arguments);
            if let Some(folder) = files.first().and_then(|file| file.parent()) {
                command.current_dir(folder);
            }
            command.spawn_detached()?;
        }
        Ok(())
    }
}

/// What a terminal wants before the command it should run.
fn terminal_flag(terminal: &str) -> Option<&'static str> {
    match Path::new(terminal).file_name()?.to_str()? {
        "gnome-terminal" | "kgx" | "ptyxis" => Some("--"),
        "xfce4-terminal" => Some("-x"),
        "kitty" | "foot" => None,
        _ => Some("-e"),
    }
}

/// Splits an `Exec` line into words. Double quotes keep spaces together, with
/// a backslash before characters that are special inside them.
fn split_exec(exec: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    let mut started = false;
    let mut chars = exec.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                quoted = !quoted;
                started = true;
            }
            '\\' if quoted => word.extend(chars.next()),
            c if c.is_whitespace() && !quoted => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            c => {
                word.push(c);
                started = true;
            }
        }
    }
    if started {
        words.push(word);
    }
    words
}

/// Which apps the user prefers for a type, from the `mimeapps.list` files.
#[derive(Debug, Default)]
struct Choices {
    defaults: HashMap<String, Vec<String>>,
    added: HashMap<String, Vec<String>>,
    removed: HashMap<String, HashSet<String>>,
}

impl Choices {
    /// Adds a file. Files read earlier count for more.
    fn read(&mut self, text: &str) {
        let mut group = "";
        for line in text.lines().map(str::trim) {
            if line.starts_with('[') {
                group = line;
                continue;
            }
            let Some((mime, apps)) = line.split_once('=') else {
                continue;
            };
            let mime = mime.trim().to_owned();
            match group {
                "[Default Applications]" => {
                    self.defaults.entry(mime).or_default().extend(list(apps));
                }
                "[Added Associations]" => {
                    self.added.entry(mime).or_default().extend(list(apps));
                }
                "[Removed Associations]" => {
                    self.removed.entry(mime).or_default().extend(list(apps));
                }
                _ => {}
            }
        }
    }
}

/// The types files have by their name, and which types are a kind of others.
#[derive(Debug, Default)]
struct Types {
    /// By extension without the first dot (`tar.gz`), lower case.
    by_extension: HashMap<String, (u32, String)>,
    /// By the whole name, such as `makefile`.
    by_name: HashMap<String, String>,
    parents: HashMap<String, Vec<String>>,
}

impl Types {
    /// Reads `globs2` lines: `50:text/x-python:*.py`.
    fn read_globs(&mut self, text: &str) {
        for line in text.lines().filter(|line| !line.starts_with('#')) {
            let mut parts = line.split(':');
            let (Some(weight), Some(mime), Some(glob)) = (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            let weight = weight.parse().unwrap_or(50);
            if let Some(extension) = glob.strip_prefix("*.") {
                if extension.contains(['*', '?', '[']) {
                    continue;
                }
                let known = self
                    .by_extension
                    .entry(extension.to_lowercase())
                    .or_insert_with(|| (weight, mime.to_owned()));
                if weight > known.0 {
                    *known = (weight, mime.to_owned());
                }
            } else if !glob.contains(['*', '?', '[']) {
                self.by_name.insert(glob.to_lowercase(), mime.to_owned());
            }
        }
    }

    /// Reads `subclasses` lines: `text/x-python text/plain`.
    fn read_subclasses(&mut self, text: &str) {
        for (mime, parent) in text.lines().filter_map(|line| line.split_once(' ')) {
            self.parents
                .entry(mime.to_owned())
                .or_default()
                .push(parent.trim().to_owned());
        }
    }

    /// The type of a file name: the longest extension that is known.
    fn of_name(&self, name: &str) -> Option<&str> {
        let name = name.to_lowercase();
        if let Some(mime) = self.by_name.get(&name) {
            return Some(mime);
        }
        name.match_indices('.')
            .find_map(|(dot, _)| self.by_extension.get(&name[dot + 1..]))
            .map(|(_, mime)| mime.as_str())
    }

    /// `mime` and every type it is a kind of, closest first.
    fn with_parents(&self, mime: &str) -> Vec<String> {
        let mut found = vec![mime.to_owned()];
        let mut index = 0;
        while index < found.len() {
            for parent in self.parents.get(&found[index]).into_iter().flatten() {
                if !found.contains(parent) {
                    found.push(parent.clone());
                }
            }
            index += 1;
        }
        // Every kind of text is plain text, whether or not it is listed.
        if mime.starts_with("text/") && !found.iter().any(|mime| mime == TEXT) {
            found.push(TEXT.to_owned());
        }
        found
    }
}

/// The installed apps and types.
#[derive(Debug, Default)]
struct Registry {
    apps: Vec<App>,
    choices: Choices,
    types: Types,
}

/// `$XDG_DATA_HOME` and `$XDG_DATA_DIRS`, or the places they stand for.
fn folders(home: &str, home_default: &str, dirs: &str, dirs_default: &str) -> Vec<PathBuf> {
    let set = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    let own = set(home)
        .map(PathBuf::from)
        .or_else(|| directories::BaseDirs::new().map(|base| base.home_dir().join(home_default)));
    let shared = set(dirs).unwrap_or_else(|| dirs_default.into());
    own.into_iter()
        .chain(std::env::split_paths(&shared))
        .collect()
}

/// The user's languages as desktop entries spell them: `pt_BR`, then `pt`.
fn languages() -> Vec<String> {
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|value| !value.is_empty())
        .unwrap_or_default();
    let locale = locale.split(['.', '@']).next().unwrap_or_default();
    let mut languages = vec![locale.to_owned()];
    if let Some((language, _)) = locale.split_once('_') {
        languages.push(language.to_owned());
    }
    languages.retain(|language| !matches!(language.as_str(), "" | "C" | "POSIX"));
    languages
}

impl Registry {
    fn load() -> Self {
        let mut registry = Self::default();
        let data = folders(
            "XDG_DATA_HOME",
            ".local/share",
            "XDG_DATA_DIRS",
            "/usr/local/share:/usr/share",
        );
        let config = folders("XDG_CONFIG_HOME", ".config", "XDG_CONFIG_DIRS", "/etc/xdg");
        let read = |path: PathBuf| std::fs::read_to_string(path).unwrap_or_default();
        for folder in &config {
            registry.choices.read(&read(folder.join("mimeapps.list")));
        }
        let languages = languages();
        let mut seen = HashSet::new();
        for folder in &data {
            let folder = folder.join("applications");
            registry.choices.read(&read(folder.join("mimeapps.list")));
            for entry in walkdir::WalkDir::new(&folder)
                .follow_links(true)
                .into_iter()
                .flatten()
                .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "desktop"))
            {
                let Ok(inside) = entry.path().strip_prefix(&folder) else {
                    continue;
                };
                // `kde/okular.desktop` is called `kde-okular.desktop`.
                let id = inside.to_string_lossy().replace('/', "-");
                // The user's own entry replaces the system's.
                if seen.insert(id.clone()) {
                    registry
                        .apps
                        .extend(App::parse(id, &read(entry.into_path()), &languages));
                }
            }
        }
        for folder in &data {
            registry.types.read_globs(&read(folder.join("mime/globs2")));
            registry
                .types
                .read_subclasses(&read(folder.join("mime/subclasses")));
        }
        registry
    }

    /// The apps for a type: the default, then the ones the user added, then
    /// the others by name, with those for exactly this type first.
    fn apps_for(&self, mime: &str) -> Vec<App> {
        let mut found: Vec<&App> = Vec::new();
        for mime in self.types.with_parents(mime) {
            for chosen in [&self.choices.defaults, &self.choices.added] {
                for id in chosen.get(&mime).into_iter().flatten() {
                    found.extend(self.apps.iter().filter(|app| app.id == *id));
                }
            }
            let removed = self.choices.removed.get(&mime);
            let mut others: Vec<&App> = self
                .apps
                .iter()
                .filter(|app| {
                    app.mime_types.contains(&mime)
                        && !removed.is_some_and(|removed| removed.contains(&app.id))
                })
                .collect();
            others.sort_by_key(|app| app.name.to_lowercase());
            found.append(&mut others);
        }
        let mut ids = HashSet::new();
        found
            .into_iter()
            .filter(|app| ids.insert(&app.id))
            .cloned()
            .collect()
    }

    fn type_of(&self, path: &Path) -> String {
        if path.is_dir() {
            return FOLDER.to_owned();
        }
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        self.types.of_name(&name).map_or_else(
            || {
                if super::looks_like_text(path) {
                    TEXT.to_owned()
                } else {
                    "application/octet-stream".to_owned()
                }
            },
            str::to_owned,
        )
    }
}

/// The apps found for the path a menu was last opened on.
struct Known {
    since: Instant,
    registry: Registry,
    path: PathBuf,
    apps: Arc<Vec<App>>,
}

/// The apps that open `path`, the default one first. Asked for every frame a
/// menu is open, so the answer is kept for a while.
pub fn apps_for(path: &Path) -> Arc<Vec<App>> {
    const KEEP: Duration = Duration::from_mins(1);
    static KNOWN: Mutex<Option<Known>> = Mutex::new(None);
    let mut slot = KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
    let mut known = slot
        .take()
        .filter(|known| known.since.elapsed() < KEEP)
        .unwrap_or_else(|| Known {
            since: Instant::now(),
            registry: Registry::load(),
            path: PathBuf::new(),
            apps: Arc::default(),
        });
    if known.path != path {
        known.apps = Arc::new(known.registry.apps_for(&known.registry.type_of(path)));
        known.path = path.to_path_buf();
    }
    let apps = Arc::clone(&known.apps);
    *slot = Some(known);
    drop(slot);
    apps
}

#[cfg(test)]
mod tests {
    use super::*;

    const KATE: &str = "[Desktop Entry]\nType=Application\nName=Kate\nName[de]=Käthe\n\
        Exec=kate -b %U\nMimeType=text/plain;\n[Desktop Action new]\nName=New\nExec=kate --new\n";
    const VIEWER: &str = "[Desktop Entry]\nType=Application\nName=Viewer\n\
        Exec=\"/opt/my viewer/run\" --title=%c %f\nMimeType=image/png;text/x-python;\n";

    fn registry() -> Registry {
        let mut registry = Registry::default();
        for (id, text) in [
            ("kate.desktop", KATE),
            ("viewer.desktop", VIEWER),
            (
                "vim.desktop",
                "[Desktop Entry]\nType=Application\nName=Vim\nExec=vim %F\nTerminal=true\nMimeType=text/plain;\n",
            ),
            (
                "gone.desktop",
                "[Desktop Entry]\nType=Application\nName=Gone\nExec=gone\nHidden=true\nMimeType=text/plain;\n",
            ),
        ] {
            registry.apps.extend(App::parse(id.into(), text, &[]));
        }
        registry
            .types
            .read_globs("# comment\n50:text/x-python:*.py\n40:text/other:*.py\n50:application/x-compressed-tar:*.tar.gz\n50:application/gzip:*.gz\n50:text/x-makefile:Makefile\n");
        registry
            .types
            .read_subclasses("application/x-compressed-tar application/gzip\n");
        registry
    }

    fn names(apps: &[App]) -> Vec<&str> {
        apps.iter().map(|app| app.name.as_str()).collect()
    }

    #[test]
    fn apps_come_by_type_with_the_default_first() {
        let mut registry = registry();
        // Python is text too, but the app made for it comes first.
        assert_eq!(
            names(&registry.apps_for("text/x-python")),
            ["Viewer", "Kate", "Vim"]
        );
        registry.choices.read(
            "[Default Applications]\ntext/plain=vim.desktop\n\
             [Removed Associations]\ntext/plain=kate.desktop;\n",
        );
        assert_eq!(names(&registry.apps_for("text/plain")), ["Vim"]);
    }

    #[test]
    fn types_come_from_the_longest_known_extension() {
        let registry = registry();
        for (name, mime) in [
            ("a.b.PY", Some("text/x-python")),
            ("x.tar.gz", Some("application/x-compressed-tar")),
            ("makefile", Some("text/x-makefile")),
            ("unknown.zzz", None),
        ] {
            assert_eq!(registry.types.of_name(name), mime, "{name}");
        }
    }

    #[test]
    fn exec_lines_become_commands() {
        let files = [PathBuf::from("/a b.png"), PathBuf::from("/c.png")];
        let german = App::parse("k".into(), KATE, &["de_AT".into(), "de".into()]).expect("app");
        assert_eq!(german.name, "Käthe");
        assert_eq!(
            german.commands(&files),
            [["kate", "-b", "file:///a%20b.png", "file:///c.png"]]
        );
        let viewer = App::parse("v".into(), VIEWER, &[]).expect("app");
        assert_eq!(
            viewer.commands(&files),
            [
                ["/opt/my viewer/run", "--title=Viewer", "/a b.png"],
                ["/opt/my viewer/run", "--title=Viewer", "/c.png"],
            ]
        );
        let bare = App {
            exec: "tool %i --percent=100%%".into(),
            ..viewer
        };
        assert_eq!(
            bare.commands(&files[..1]),
            [["tool", "--percent=100%", "/a b.png"]]
        );
    }
}
