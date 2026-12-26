// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "../common/mod.rs"]
mod common;
mod introspection_and_auth;
mod mock_backend;
mod rpc_groups;
