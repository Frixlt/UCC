// SPDX-License-Identifier: GPL-3.0-or-later
use crate::model::*;
use serde_json::Value;
use slint::{Model, ModelRc, SharedString, VecModel};
use std::rc::Rc;
use ucc_i18n::Message::*;
use ucc_ui::Choice;

pub(super) fn list<T: Clone + 'static>(rows: Vec<T>) -> ModelRc<T> {
    Rc::new(VecModel::from(rows)).into()
}

pub(super) fn set_model<T: Clone + PartialEq + 'static>(
    getter: ModelRc<T>,
    setter: impl FnOnce(ModelRc<T>),
    new: Vec<T>,
) {
    if getter.row_count() != new.len() || !getter.iter().eq(new.iter().cloned()) {
        setter(list(new));
    }
}

pub(super) fn choice(
    title: impl Into<SharedString>,
    id: impl Into<SharedString>,
    active: bool,
) -> Choice {
    Choice {
        title: title.into(),
        id: id.into(),
        active,
        disabled: false,
        danger: false,
        tip: Default::default(),
        remove_cmd: Default::default(),
    }
}

pub(crate) fn choice_removable(
    title: impl Into<SharedString>,
    id: impl Into<SharedString>,
    active: bool,
    remove_cmd: impl Into<SharedString>,
) -> Choice {
    Choice {
        title: title.into(),
        id: id.into(),
        active,
        disabled: false,
        danger: false,
        tip: Default::default(),
        remove_cmd: remove_cmd.into(),
    }
}

pub(super) fn choice_tip(
    title: impl Into<SharedString>,
    id: impl Into<SharedString>,
    active: bool,
    tip: impl Into<SharedString>,
) -> Choice {
    Choice {
        title: title.into(),
        id: id.into(),
        active,
        disabled: false,
        danger: false,
        tip: tip.into(),
        remove_cmd: Default::default(),
    }
}

pub(super) fn choices(values: &[&str], key: &str, selected: usize) -> Vec<Choice> {
    values
        .iter()
        .enumerate()
        .map(|(i, x)| choice(*x, format!("{key}:{i}"), selected == i))
        .collect()
}

pub(super) fn scaled_unit(v: &Value, unit: &str) -> String {
    v.as_f64()
        .filter(|x| *x >= 0.)
        .map(|x| format!("{x:.0}{unit}"))
        .unwrap_or_else(|| "—".into())
}

pub(super) fn scaled_num(v: &Value) -> String {
    v.as_f64()
        .filter(|x| *x >= 0.)
        .map(|x| format!("{x:.0}"))
        .unwrap_or_else(|| "—".into())
}

pub(super) fn localize_battery_status(v: &Vm, raw: &str) -> SharedString {
    match raw {
        "Charging" => v.t(Charging).into(),
        "Discharging" => v.t(Discharging).into(),
        "Full" => v.t(FullCharge).into(),
        _ if raw.is_empty() || raw == "—" => "—".into(),
        _ => raw.into(),
    }
}

pub(super) fn first_str<'a>(v: &'a Value, keys: &[&str]) -> &'a str {
    keys.iter()
        .find_map(|k| v[*k].as_str().map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or("")
}

// Sample the surface inside Icons.drop. Its sides are quadratic curves and
// the bottom is a semicircle. The pump step sets both height and period.
pub(super) fn coolant_path(level: i32, tick: i32) -> SharedString {
    use std::{fmt::Write, sync::OnceLock};
    static FRAMES: OnceLock<[Vec<SharedString>; 3]> = OnceLock::new();
    let frames = FRAMES.get_or_init(|| {
        std::array::from_fn(|i| {
            let period = [26, 21, 14][i];
            (0..period)
                .map(|frame| {
                    let mut path = String::new();
                    for n in 0..=28 {
                        let x = 5. + n as f32 * 0.5;
                        let t = 1. - (1. - (x - 12.).abs() / 7.).sqrt();
                        let top = 2. + 18. * t - 5. * t * t;
                        let bottom = 15. + (49. - (x - 12.).powi(2)).sqrt();
                        let phase =
                            std::f32::consts::TAU * (x / 16. + frame as f32 / period as f32);
                        let y = (15. - i as f32 * 2. + 1.6 * phase.sin()).clamp(top, bottom);
                        let _ = write!(path, "{}{x:.1} {y:.2}", if n == 0 { 'M' } else { 'L' });
                    }
                    path.push_str("A7 7 0 0 1 5 15Z");
                    path.into()
                })
                .collect()
        })
    });
    let Some(sequence) = frames.get(level.wrapping_sub(1) as usize) else {
        return Default::default();
    };
    sequence[tick.rem_euclid(sequence.len() as i32) as usize].clone()
}

pub(super) fn fan_icon_path(angle_deg: i32) -> SharedString {
    use std::fmt::Write;
    use std::sync::OnceLock;
    static CACHE: OnceLock<[SharedString; 18]> = OnceLock::new();
    let table = CACHE.get_or_init(|| {
        std::array::from_fn(|step| {
            let rad = ((step * 5) as f32).to_radians();
            let mut s = String::from("M14 12a2 2 0 1 1-4 0 2 2 0 0 1 4 0");
            let rot = |dx: f32, dy: f32, th: f32| -> (f32, f32) {
                let (st, ct) = th.sin_cos();
                (12.0 + dx * ct - dy * st, 12.0 + dx * st + dy * ct)
            };
            for k in 0..4 {
                let th = rad + (k as f32) * std::f32::consts::FRAC_PI_2;
                let (x0, y0) = rot(2.0, -0.5, th);
                let (cx1, cy1) = rot(6.5, -8.5, th);
                let (x1, y1) = rot(9.6, -2.0, th);
                let (cx2, cy2) = rot(9.8, 3.8, th);
                let (x2, y2) = rot(2.0, 1.3, th);
                let _ = write!(
                    s,
                    " M{x0:.1} {y0:.1}Q{cx1:.1} {cy1:.1} {x1:.1} {y1:.1}Q{cx2:.1} {cy2:.1} {x2:.1} {y2:.1}"
                );
            }
            SharedString::from(s)
        })
    });
    let idx = (angle_deg.rem_euclid(90) / 5) as usize;
    table[idx].clone()
}

pub(crate) fn format_build_commit(
    official_release: bool,
    branch: &str,
    exact_tag: Option<&str>,
    short_hash: &str,
    dirty: bool,
) -> String {
    if official_release || short_hash.is_empty() {
        return String::new();
    }
    if branch == "main" && exact_tag.is_some_and(|tag| tag.starts_with('v')) && !dirty {
        return String::new();
    }
    if dirty {
        format!("{short_hash}-dirty")
    } else {
        short_hash.to_string()
    }
}

pub(super) fn build_commit_label() -> String {
    let official = option_env!("UCC_BUILD_OFFICIAL") == Some("1");
    let branch = option_env!("UCC_BUILD_BRANCH").unwrap_or("");
    let tag = option_env!("UCC_BUILD_TAG").filter(|s| !s.is_empty());
    let hash = option_env!("UCC_BUILD_HASH").unwrap_or("");
    let dirty = option_env!("UCC_BUILD_DIRTY") == Some("1");
    format_build_commit(official, branch, tag, hash, dirty)
}
