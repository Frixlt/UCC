// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]
mod about_docs;
mod actions;
mod changes;
mod color_wheel;
mod device_policy;
mod forecast;
mod ipc;
mod keyboard;
mod model;
mod removal;
mod settings;
mod style;
mod threads;
mod view;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
mod desktop;
#[cfg(any(test, feature = "render-png"))]
mod render;
const FRAME_MS: u64 = 33;
fn advance_icons(ui: &ucc_ui::Shell) {
    ui.set_anim_tick((ui.get_anim_tick() + 1) % 3600);
}
pub(crate) fn is_read_only_preview() -> bool {
    std::env::var("UCC_READ_ONLY_PREVIEW").is_ok_and(|raw| {
        let trimmed = raw.trim();
        !trimmed.is_empty()
            && !trimmed.eq_ignore_ascii_case("0")
            && !trimmed.eq_ignore_ascii_case("false")
            && !trimmed.eq_ignore_ascii_case("no")
    })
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
        None => desktop::run(ipc::Live::new(), false),
        Some(k) if k == "--show" => desktop::run(ipc::Live::new(), false),
        _ => Err("ucc-ui [--show | --render DIR | --bench]".into()),
    }
}
#[cfg(test)]
mod tests;
