softbuffer 0.4.8, MIT or Apache-2.0, from the crates.io distribution.
The two wl_shm allocation sites in src/backends/wayland/buffer.rs use
Argb8888 to preserve the premultiplied alpha produced by Slint's CPU backend.
Benchmarks are omitted. Retire this patch when upstream offers alpha selection.
