// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]

fn main() -> Result<(), slint_build::CompileError> {
    slint_build::compile("ui/shell.slint")
}
