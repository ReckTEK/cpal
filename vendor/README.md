# Vendored for the ReckTEK fork

`jack` and `jack-sys` as published, with one change in `jack-sys`: its build script no longer calls pkg-config, which
fails the build without JACK's development files and otherwise puts libjack in the binary's `NEEDED` list. Both load the
library at run time. Neither is otherwise changed. Licences: MIT (jack), MIT and Apache-2.0 (jack-sys).
