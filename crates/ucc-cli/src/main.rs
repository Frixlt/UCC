// SPDX-License-Identifier: GPL-3.0-or-later
//! UCC CLI executable entry point.

#![forbid(unsafe_code)]

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let code = ucc_cli::run_cli(std::env::args_os()).await;
    std::process::exit(code);
}
