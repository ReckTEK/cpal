fn main() {
    // ReckTEK: upstream asks pkg-config here, which fails with no JACK development files and otherwise links the
    // library. This build only loads it at run time.
    println!("cargo:rerun-if-changed=build.rs");
}
