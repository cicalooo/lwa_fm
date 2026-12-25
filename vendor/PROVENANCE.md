puffin_egui: EmbarkStudios/puffin revision 7e08a533f9debfb7d051547263d2ab84c666314f; MIT/Apache-2.0 licenses retained. Dependencies and UI adapted to egui 0.37.0. Core puffin remains pinned to the same revision.

eframe: crates.io release 0.37.0; MIT/Apache-2.0 licenses added from the egui repository. Changed in two ways. In `src/native/run.rs` and `src/native/wgpu_integration.rs`: when Wayland withholds redraws from a hidden window, the ui still runs (unpainted) so its child windows keep drawing and new ones can open. Unpatched, every other window froze while the main one was minimized. Drop it once a release does the same.

The second change is `Frame::take_over_window` in `src/epi.rs`, `src/native/epi_integration.rs` and `src/native/wgpu_integration.rs`: the root viewport closes its window and goes on in the one of a child, so closing the first window closes that one and not another. Upstream has no way to do this, so it stays when the first change is dropped.
