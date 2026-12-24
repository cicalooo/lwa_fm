//! Which graphics API the window starts with on Linux.

use std::sync::Arc;

use eframe::egui_wgpu::WgpuSetup;
use wgpu::{Backends, DeviceType, PowerPreference};

/// Makes `options` start Vulkan alone, which is quicker than starting OpenGL
/// next to it. Opening the window then fails when Vulkan has no real GPU for
/// it, and has to be tried again with both.
pub fn vulkan_only(options: &mut eframe::NativeOptions) {
    let WgpuSetup::CreateNew(setup) = &mut options.wgpu_options.wgpu_setup else {
        return;
    };
    setup.instance_descriptor.backends = Backends::VULKAN;
    let low_power = setup.power_preference == PowerPreference::LowPower;
    setup.native_adapter_selector = Some(Arc::new(move |adapters, surface| {
        adapters
            .iter()
            .filter(|adapter| surface.is_none_or(|surface| adapter.is_surface_supported(surface)))
            .filter_map(|adapter| Some((rank(adapter.get_info().device_type, low_power)?, adapter)))
            .min_by_key(|(rank, _)| *rank)
            .map(|(_, adapter)| adapter.clone())
            .ok_or_else(|| "Vulkan has no GPU for this window".to_owned())
    }));
}

/// The order wgpu itself prefers GPUs in, lowest first. `None` for software
/// rendering: OpenGL may still have a GPU.
const fn rank(kind: DeviceType, low_power: bool) -> Option<u8> {
    match kind {
        DeviceType::DiscreteGpu => Some(if low_power { 2 } else { 1 }),
        DeviceType::IntegratedGpu => Some(if low_power { 1 } else { 2 }),
        DeviceType::Other => Some(3),
        DeviceType::VirtualGpu => Some(4),
        DeviceType::Cpu => None,
    }
}
