//! Getting `FFmpeg` for video previews when it isn't installed.
//!
//! A download into
//! the app's data folder (not next to the executable, which may be read-only),
//! verified against the published SHA-256 when the provider offers one.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Where downloaded `FFmpeg` tools live.
pub fn managed_dir() -> Option<PathBuf> {
    Some(super::dirs().data.join("ffmpeg"))
}

/// A downloaded tool (`ffmpeg` or `ffprobe`), if present.
pub fn managed_tool(name: &str) -> Option<PathBuf> {
    let mut path = managed_dir()?.join(name);
    if cfg!(windows) {
        path.set_extension("exe");
    }
    path.is_file().then_some(path)
}

/// Downloads and unpacks `FFmpeg` into [`managed_dir`]. Tests never download.
///
/// Uses the system `curl` and `tar` (both ship with Windows 10+, macOS and
/// Linux) instead of an in-process HTTP/TLS/archive stack, which would add
/// megabytes to the binary for a one-off download.
#[cfg(not(any(test, feature = "test-support")))]
pub fn install() -> anyhow::Result<()> {
    let dir = managed_dir().ok_or_else(|| anyhow::anyhow!("No data folder for FFmpeg"))?;
    fs::create_dir_all(&dir)?;
    let url = download_url()?;
    let expected = published_sha256(url, &dir)?;
    let archive = download(url, &dir)?;
    if let Some(expected) = expected {
        let actual = sha256_hex(&archive)?;
        if !actual.eq_ignore_ascii_case(&expected) {
            let _ = fs::remove_file(&archive);
            anyhow::bail!("FFmpeg download failed its checksum ({actual} != {expected})");
        }
    } else {
        log::warn!("No published checksum for {url}; installing unverified");
    }
    let unpacked = unpack(&archive, &dir);
    let _ = fs::remove_file(&archive);
    unpacked?;
    if managed_tool("ffmpeg").is_none() {
        anyhow::bail!("FFmpeg archive did not contain ffmpeg");
    }
    Ok(())
}

/// Where `FFmpeg` comes from. `BtbN` only keeps the newest releases, so the
/// versioned Linux addresses in `ffmpeg_sidecar` stop working after a while.
#[cfg(not(any(test, feature = "test-support")))]
fn download_url() -> anyhow::Result<&'static str> {
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Ok(
            "https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-linux64-gpl.tar.xz",
        )
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Ok(
            "https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-linuxarm64-gpl.tar.xz",
        )
    } else {
        ffmpeg_sidecar::download::ffmpeg_download_url()
    }
}

/// Fetches `url` into `dir` with the system `curl`, keeping the URL's file name.
#[cfg(not(any(test, feature = "test-support")))]
fn download(url: &str, dir: &Path) -> anyhow::Result<PathBuf> {
    let name = url.rsplit('/').next().filter(|name| !name.is_empty());
    let path = dir.join(name.unwrap_or("ffmpeg_download"));
    run(system_tool("curl")
        .args([
            "--fail",
            "--location",
            "--silent",
            "--show-error",
            "--retry",
            "2",
        ])
        .arg("--output")
        .arg(&path)
        .arg(url))?;
    Ok(path)
}

/// Extracts `archive` with the system `tar` (bsdtar reads the Windows and
/// macOS zips, GNU tar the Linux .tar.xz) and moves `ffmpeg` and `ffprobe`
/// from wherever the archive keeps them into `dir`.
#[cfg(not(any(test, feature = "test-support")))]
fn unpack(archive: &Path, dir: &Path) -> anyhow::Result<()> {
    let temp = dir.join("unpack_temp");
    let _ = fs::remove_dir_all(&temp);
    fs::create_dir_all(&temp)?;
    let result = run(system_tool("tar")
        .arg("-xf")
        .arg(archive)
        .arg("-C")
        .arg(&temp))
    .and_then(|()| move_tools(&temp, dir));
    let _ = fs::remove_dir_all(&temp);
    result
}

#[cfg(not(any(test, feature = "test-support")))]
fn move_tools(from: &Path, to: &Path) -> anyhow::Result<()> {
    let wanted = |name: &str| {
        let stem = name.strip_suffix(".exe").unwrap_or(name);
        stem == "ffmpeg" || stem == "ffprobe"
    };
    for entry in walkdir::WalkDir::new(from)
        .into_iter()
        .filter_map(Result::ok)
    {
        let name = entry.file_name().to_string_lossy();
        if entry.file_type().is_file() && wanted(&name) {
            fs::rename(entry.path(), to.join(entry.file_name()))?;
        }
    }
    Ok(())
}

/// A tool that ships with the OS. On Windows it is taken from System32, so a
/// different `tar` on `PATH` (Git's can't read zips) isn't picked up.
#[cfg(not(any(test, feature = "test-support")))]
fn system_tool(name: &str) -> std::process::Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        /// Run without opening a console window.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let executable = std::env::var_os("SystemRoot").map_or_else(
            || PathBuf::from(format!("{name}.exe")),
            |root| {
                PathBuf::from(root)
                    .join("System32")
                    .join(format!("{name}.exe"))
            },
        );
        let mut command = std::process::Command::new(executable);
        command.creation_flags(CREATE_NO_WINDOW);
        command
    }
    #[cfg(not(windows))]
    std::process::Command::new(name)
}

#[cfg(not(any(test, feature = "test-support")))]
fn run(command: &mut std::process::Command) -> anyhow::Result<()> {
    let output = command.stdin(std::process::Stdio::null()).output()?;
    if !output.status.success() {
        anyhow::bail!(
            "{} failed: {}",
            command.get_program().to_string_lossy(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// The SHA-256 the provider publishes for the archive: gyan.dev (Windows) in a
/// file next to it, `BtbN` (Linux) in one list for the whole release. `None` for
/// providers without one, an error when a published one can't be read.
#[cfg(not(any(test, feature = "test-support")))]
fn published_sha256(url: &str, dir: &Path) -> anyhow::Result<Option<String>> {
    let (folder, name) = url.rsplit_once('/').unwrap_or(("", url));
    let checksum_url = if url.contains("gyan.dev") {
        format!("{url}.sha256")
    } else if url.contains("BtbN/FFmpeg-Builds") {
        format!("{folder}/checksums.sha256")
    } else {
        return Ok(None);
    };
    let checksum_file = download(&checksum_url, dir)?;
    let text = fs::read_to_string(&checksum_file);
    let _ = fs::remove_file(&checksum_file);
    parse_sha256(&text?, name)
        .map(Some)
        .ok_or_else(|| anyhow::anyhow!("{checksum_url} has no checksum for {name}"))
}

/// The checksum of `name` in a checksum file: `<64 hex digits>  <name>` lines,
/// or the digits alone.
#[cfg_attr(any(test, feature = "test-support"), allow(dead_code))]
fn parse_sha256(text: &str, name: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        let digest = words
            .next()
            .filter(|word| word.len() == 64 && word.chars().all(|c| c.is_ascii_hexdigit()))?;
        // `*` marks files hashed in binary mode.
        words
            .next()
            .is_none_or(|file| file.trim_start_matches('*') == name)
            .then(|| digest.to_ascii_lowercase())
    })
}

#[cfg_attr(any(test, feature = "test-support"), allow(dead_code))]
fn sha256_hex(path: &Path) -> std::io::Result<String> {
    use sha2::Digest as _;
    let mut file = fs::File::open(path)?;
    let mut hasher = sha2::Sha256::new();
    let mut buffer = vec![0; 1 << 16];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let mut hex = String::with_capacity(64);
    for byte in hasher.finalize() {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

#[cfg(test)]
mod tests {
    use super::{parse_sha256, sha256_hex};

    #[test]
    fn checksums_are_parsed_and_computed() {
        let digest = "a".repeat(64);
        let other = "b".repeat(64);
        let list = format!("{other}  other.zip\n{digest} *file.zip\n");
        assert_eq!(parse_sha256(&list, "file.zip"), Some(digest.clone()));
        assert_eq!(parse_sha256(&list, "missing.zip"), None);
        assert_eq!(parse_sha256(&digest, "file.zip"), Some(digest));
        assert_eq!(parse_sha256("not a checksum", "file.zip"), None);
        let path = std::env::temp_dir().join(format!("lwa_fm_sha_{}", std::process::id()));
        std::fs::write(&path, b"abc").expect("write");
        assert_eq!(
            sha256_hex(&path).expect("hash"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let _ = std::fs::remove_file(path);
    }
}
