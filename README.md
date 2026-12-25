# DirFleet

[![build](https://github.com/Leinnan/lwa_fm/actions/workflows/rust.yml/badge.svg)](https://github.com/Leinnan/lwa_fm/actions/workflows/rust.yml) [![license](https://img.shields.io/github/license/Leinnan/lwa_fm)](LICENSE)

A (free) File Manager built with egui in Rust. Just a hobby, won't be big and ~~slow~~ professional like Finder or Windows Explorer.

![DirFleet screenshot](image.png)

## Download

Installers are on the [Releases](https://github.com/Leinnan/lwa_fm/releases) page. The builds aren't signed with a publisher certificate, so each system asks for confirmation the first time:

- **Windows** (`.msi`): SmartScreen shows a warning; choose "More info", then "Run anyway".
- **macOS** (`.pkg`, Apple Silicon): the builds aren't notarized. After the first blocked attempt, choose "Open Anyway" in System Settings → Privacy & Security. Folder and Full Disk Access may have to be granted again after an update.
- **Linux** (`.AppImage`, x86_64): run `chmod +x` on the file first. It needs GTK 3 installed on the system.

## Working with files

F1 lists every shortcut, and Ctrl+Shift+P finds every command and the folders you visit most. Some things worth knowing about (Ctrl is Cmd on macOS):

- **Copying and moving.** Copies show their speed and the time left, can be paused, and don't hold up anything else: small jobs run next to a long copy. Closing the app while one runs asks whether to wait for it.
- **Conflicts.** When items exist already, the dialog says which are the same, newer or older, and can replace just the older ones or just the ones that differ. Folders are merged.
- **Pasting.** Ctrl+V also turns a copied picture or text into a file, and Ctrl+Shift+V pastes files as links.
- **Renaming.** F2 renames in place and Tab goes on to the next item. With several items selected it renames them all at once, with regular expressions, numbers, dates and letter case.
- **Selecting.** Ctrl+Shift+A selects what matches a search, such as `*.jpg size:>10mb`, and Ctrl+Alt+A everything of the same type.
- **Two panes.** Ctrl+\ splits the view, F6 switches panes, and Shift+F5 and Shift+F6 copy and move the selection to the other one.
- **New files.** Files in your Templates folder show up in the New menu on Linux.
- **Checksums.** "SHA-256 checksum" copies it, or compares it when the clipboard holds one already.
- **Archives.** "Extract here" and "Compress…" come as a [plugin](docs/plugins.md#bundled-plugins), and another one brings everything WinRAR's `rar` can do.

## Configuration

There is no config file to edit by hand. Change settings in the app's Settings dialog, which has these pages: General, Appearance, Files & folders, Previews, Keyboard and Plugins. Each page except Keyboard and Plugins has a "Restore defaults" button.

Settings are saved automatically to `app.ron`. Settings missing from the file use their defaults.

### Command line and environment

| Name | Purpose |
| --- | --- |
| `--present-mode <mode>` or `LWA_FM_PRESENT_MODE` | The wgpu present mode: `fifo`, `mailbox`, `immediate` or `auto-no-vsync`. Any other value uses auto vsync, which is also the default. The flag takes priority over the variable. |
| `DIRFLEET_PLUGINS_DIR` | Use another plugins folder. See [docs/plugins.md](docs/plugins.md) for how plugins work. |

### File locations

Every folder is named after the app id, `io.github.leinnan.dirfleet`, shown below as `<id>`.

| What | Linux | macOS | Windows |
| --- | --- | --- | --- |
| Settings | `~/.local/share/<id>/app.ron` | `~/Library/Application Support/<id>/app.ron` | `%APPDATA%\<id>\data\app.ron` |
| Plugins | `~/.config/<id>/plugins` | `~/Library/Application Support/<id>/plugins` | `%APPDATA%\<id>\config\plugins` |
| Plugin data | `~/.local/share/<id>/plugin-data` | `~/Library/Application Support/<id>/plugin-data` | `%APPDATA%\<id>\data\plugin-data` |
| Downloaded FFmpeg | `~/.local/share/<id>/ffmpeg` | `~/Library/Application Support/<id>/ffmpeg` | `%LOCALAPPDATA%\<id>\data\ffmpeg` |
| Thumbnail cache | `~/.cache/<id>/thumbnails` | `~/Library/Caches/<id>/thumbnails` | `%LOCALAPPDATA%\<id>\cache\thumbnails` |
| Open history and chosen thumbnails | `~/.local/share/<id>/dirs` | `~/Library/Application Support/<id>/dirs` | `%APPDATA%\<id>\data\dirs` |

Files in the folders older versions used are moved here at startup.

On Linux, `XDG_DATA_HOME`, `XDG_CONFIG_HOME` and `XDG_CACHE_HOME` replace `~/.local/share`, `~/.config` and `~/.cache` when set.

## Contributing

Please feel free to open a PR!

When I doubt what can be contributed take a look on GitHub Issues.

Please keep PRs (reasonably) small and scoped.

## Contributors

<p align="center">
<a href="https://github.com/Leinnan/lwa_fm/graphs/contributors">
  <img src="https://contrib.rocks/image?repo=Leinnan/lwa_fm"/>
</a>
</p>

Development requires Rust 1.95 or newer. Windows uses Fluent styling with the system accent (read at startup), Segoe UI and Cascadia Mono when available, and native rounded window/caption styling. The saved System/Light/Dark appearance setting is preserved; light/dark changes apply live.
