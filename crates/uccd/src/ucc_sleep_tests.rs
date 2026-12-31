// SPDX-License-Identifier: GPL-3.0-or-later

//! Unit tests for `ucc-sleep` systemctl argument construction.

use super::unix_impl::build_systemctl_args;

#[test]
fn start_uses_no_block_to_avoid_systemd_deadlock() {
    let start_args = build_systemctl_args("start");
    assert!(
        start_args.contains(&"--no-block"),
        "systemctl start must pass --no-block: {start_args:?}"
    );
    assert_eq!(start_args[0], "start");
    assert_eq!(start_args[1], "uccd.service");

    let show_args = build_systemctl_args("show");
    assert!(show_args.contains(&"--property=ActiveState"));
    assert!(show_args.contains(&"--value"));
    assert!(!show_args.contains(&"--no-block"));
}
