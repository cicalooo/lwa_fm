#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
use anyhow::Context;
// hide console window on Windows in release
use consts::APP_NAME;
use eframe::egui;

mod access_time;
mod app;
mod child_process;
mod clipboard;
mod consts;
pub mod data;
mod drives;
#[cfg(all(unix, not(target_os = "macos")))]
mod file_transfer;
mod fileops;
mod fs_enum;
#[cfg(all(unix, not(target_os = "macos")))]
mod gpu;
mod helper;
#[cfg(all(unix, not(target_os = "macos")))]
mod linux_tools;
mod locations;
#[cfg(target_os = "macos")]
mod macos_tools;
mod native_drag;
mod paths;
mod plugins;
#[cfg(feature = "profiling")]
mod profiler;
#[cfg(all(unix, not(target_os = "macos")))]
mod single_instance;
mod watcher;
#[cfg(all(unix, not(target_os = "macos")))]
mod wayland_dnd;
mod widgets;
#[cfg(windows)]
mod windows_tools;

/// The system file manager integration: Explorer on Windows, Finder on macOS.
#[cfg(all(unix, not(target_os = "macos")))]
use linux_tools as shell;
#[cfg(target_os = "macos")]
use macos_tools as shell;
#[cfg(windows)]
use windows_tools as shell;

// Gives the bare binary (`cargo run`) the bundle's identity and privacy
// strings; the built `.app` reads the same file from `Contents/Info.plist`.
#[cfg(target_os = "macos")]
embed_plist::embed_info_plist!("../static/Info.plist");

// The listing, asset and layout paths are allocation heavy; mimalloc is
// markedly faster than the platform allocators for that workload.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> anyhow::Result<()> {
    let present_mode = egui_mev_app::gpu::present_mode("LWA_FM_PRESENT_MODE");
    // A present mode is there to diagnose the copy it starts.
    #[cfg(all(unix, not(target_os = "macos")))]
    if present_mode == wgpu::PresentMode::AutoVsync
        && single_instance::hand_off(&app::get_starting_path())
    {
        return Ok(());
    }

    paths::migrate_legacy_paths();

    #[cfg(feature = "profiling")]
    profiler::enable_profiling();

    #[cfg(feature = "profiling")]
    profiler::start_puffin_server();

    let settings_file = paths::session_settings_file();
    let mut native_options = eframe::NativeOptions {
        persistence_path: settings_file.clone(),
        // See `app::keymap::text_clipboard_keys`.
        clipboard_shortcuts: false,
        viewport: egui::ViewportBuilder::default()
            .with_app_id(consts::APP_ID)
            .with_inner_size([1100.0, 720.0])
            .with_icon(
                eframe::icon_data::from_png_bytes(consts::WINDOW_ICON_PNG).unwrap_or_default(),
            )
            .with_min_inner_size([640.0, 420.0]),
        wgpu_options: eframe::egui_wgpu::WgpuConfiguration {
            on_surface_status: std::sync::Arc::new(|status| {
                #[cfg(feature = "profiling")]
                puffin::profile_scope!("lwa_fm::surface::error", &format!("{status:?}"));
                match status {
                    wgpu::CurrentSurfaceTexture::Outdated
                    | wgpu::CurrentSurfaceTexture::Occluded
                    | wgpu::CurrentSurfaceTexture::Timeout => {
                        eframe::egui_wgpu::SurfaceErrorAction::SkipFrame
                    }
                    _ => eframe::egui_wgpu::SurfaceErrorAction::RecreateSurface,
                }
            }),
            ..Default::default()
        },
        ..Default::default()
    };
    egui_mev_app::gpu::apply(&mut native_options, present_mode);

    #[cfg(all(unix, not(target_os = "macos")))]
    let result = run(native_options);
    #[cfg(not(all(unix, not(target_os = "macos"))))]
    let result = eframe::run_native(
        APP_NAME,
        native_options,
        Box::new(|cc| Ok(Box::new(app::App::new(cc)))),
    );
    if !paths::owns_settings()
        && let Some(copy) = settings_file
    {
        let _ = std::fs::remove_file(copy);
    }
    result
        .map_err(|e| anyhow::anyhow!(e.to_string()))
        .context("Failed to run native")
}

/// Runs the app with Vulkan, or with OpenGL as well where that has no GPU.
#[cfg(all(unix, not(target_os = "macos")))]
fn run(options: eframe::NativeOptions) -> eframe::Result {
    let mut listener = paths::owns_settings()
        .then(single_instance::listen)
        .flatten();
    let started = std::cell::Cell::new(false);
    let mut run = |options| {
        eframe::run_native(
            APP_NAME,
            options,
            Box::new(|cc| {
                started.set(true);
                if let Some(listener) = listener.take() {
                    single_instance::serve(listener, cc.egui_ctx.clone());
                }
                Ok(Box::new(app::App::new(cc)))
            }),
        )
    };
    let mut vulkan = options.clone();
    gpu::vulkan_only(&mut vulkan);
    match run(vulkan) {
        Err(error) if !started.get() => {
            log::info!("Starting again with OpenGL as well: {error}");
            run(options)
        }
        result => result,
    }
}
