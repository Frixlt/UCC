// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]
mod about_docs;
mod actions;
mod color_wheel;
mod device_policy;
mod ipc;
mod keyboard;
mod model;
mod settings;
mod style;
mod threads;
mod view;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
mod desktop;
#[cfg(any(test, feature = "render-png"))]
mod render;
const FRAME_MS: u64 = 80;
fn advance(ui: &ucc_ui::Shell) {
    ui.set_phase((ui.get_phase() + 2) % threads::PERIOD as i32);
}

fn advance_icons(ui: &ucc_ui::Shell) {
    ui.set_anim_tick((ui.get_anim_tick() + 1) % 3600);
}
fn main() -> Result<()> {
    match std::env::args_os().nth(1) {
        #[cfg(feature = "render-png")]
        Some(k) if k == "--render" => render::export(
            std::env::args_os()
                .nth(2)
                .ok_or("missing output folder")?
                .as_ref(),
        ),
        #[cfg(feature = "render-png")]
        Some(k) if k == "--bench" => render::bench(),
        #[cfg(feature = "render-png")]
        Some(k) if k == "--mock-window" => desktop::run(crate::render::Mock::default(), true),
        #[cfg(feature = "render-png")]
        Some(k) if k == "--mock-battery" => desktop::run(
            crate::render::Mock {
                battery: true,
                ..Default::default()
            },
            true,
        ),
        None => desktop::run(ipc::Live::default(), false),
        _ => Err("ucc-ui [--render DIR | --bench] (requires render-png)".into()),
    }
}
#[cfg(test)]
mod tests;
