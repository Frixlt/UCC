// SPDX-License-Identifier: GPL-3.0-or-later
//! No live transport, file import or host telemetry in this suite.
use crate::{
    ipc::{self, Call, Client, Reply, Route, Update, Work},
    keyboard,
    model::{
        fan_floor, groups, hw_fan_floor, lookup_group, CurvePointOp, CurvePointPrompt, Feature, Vm,
        PUMPS,
    },
    render::{sample, Mock},
    settings::{PowerSource, Preferences, INTERVALS},
    view, Result,
};
use serde_json::{json, Value};

mod cooling;
mod curve_bounds;
mod curves;
mod ec_controls;
mod import_qsettings;
mod ipc_wire;
mod layout;
mod lighting;
mod monitoring;
mod power;
mod profiles;

fn vm(hub: usize, tab: usize) -> Vm {
    let mut vm = Vm::new(Preferences::default());
    sample(&mut vm, Route(hub, tab));
    vm
}

fn job(v: &Vm, write: Option<Call>) -> Work {
    Work {
        light_mode: 0,
        route: v.route,
        full: true,
        write,
        since: 0,
        version: v.draft.revision,
    }
}
