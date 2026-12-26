// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]
mod about_docs;
mod actions;
mod changes;
mod color_wheel;
mod device_policy;
#[allow(dead_code)]
mod dto;
mod effects;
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
fn is_live_launch_arg(arg: Option<&std::ffi::OsStr>) -> bool {
    arg.is_none() || arg == Some(std::ffi::OsStr::new("--show"))
}
fn main() -> Result<()> {
    let first = std::env::args_os().nth(1);
    match first.as_deref() {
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
        Some(k) if k == "--mock-window" => {
            desktop::run(crate::render::Mock::default(), true, false)
        }
        #[cfg(feature = "render-png")]
        Some(k) if k == "--mock-battery" => desktop::run(
            crate::render::Mock {
                battery: true,
                ..Default::default()
            },
            true,
            false,
        ),
        Some(k) if k == "--lab" => desktop::run(ipc::Live::default(), false, true),
        arg if is_live_launch_arg(arg) => desktop::run(ipc::Live::default(), false, false),
        _ => Err("ucc-ui [--show | --lab | --render DIR | --bench]".into()),
    }
}
#[cfg(test)]
mod main_arg_tests {
    use super::is_live_launch_arg;
    use std::ffi::OsStr;

    #[test]
    fn accepts_none_and_show_for_live_launch() {
        assert!(is_live_launch_arg(None));
        assert!(is_live_launch_arg(Some(OsStr::new("--show"))));
        assert!(!is_live_launch_arg(Some(OsStr::new("--bogus"))));
    }
}
#[cfg(test)]
mod tests;
