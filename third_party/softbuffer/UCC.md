softbuffer 0.4.8, MIT or Apache-2.0, from the crates.io distribution.
Modifications by Uniwill Control Center (Apache-2.0 §4(b)):
- src/backends/wayland/buffer.rs: Argb8888 format for Slint premultiplied alpha,
  checked pool sizing and error propagation, reset buffer age on resize.
- src/backends/wayland/mod.rs: drop buffers before display, validate damage before swap.
- src/backends/{x11,win32,kms,cg,web,orbital}.rs & src/util.rs: damage validation, checked
  union_damage, GDI/X11/KMS/CoreAnimation resource cleanup, and KMS pitch handling.
Benchmarks are omitted. Retire this patch when upstream offers alpha selection.
