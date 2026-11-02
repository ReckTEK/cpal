# Vendored for the ReckTEK fork

`jack` and `jack-sys` as published, with these changes:

- `jack-sys`'s build script no longer calls pkg-config, which fails the build without JACK's development files and
  otherwise puts libjack in the binary's `NEEDED` list.
- `jack-sys`'s `default_features` key, which Cargo ignores, is now the real `default`, so `dynamic_loading` cannot be
  lost by a `default-features = false` and bring the link back.
- `jack`'s manifest points at this `jack-sys`, and its example and test targets are gone.

Both load the library at run time. `jack`'s build script still reads `RUST_JACK_DLOPEN`, which nothing here sets.
Licences: MIT (jack), MIT and Apache-2.0 (jack-sys).
