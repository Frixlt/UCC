// SPDX-License-Identifier: GPL-3.0-or-later
//! UCC CLI executable entry point.

#![forbid(unsafe_code)]

fn main() {
    let code = ucc_cli::run_cli_sync(std::env::args_os());
    std::process::exit(code);
}
