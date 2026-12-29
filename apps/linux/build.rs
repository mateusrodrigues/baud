//! Compiles the app's icons and style into the program (`glib`'s
//! `glib-compile-resources`, which the GTK development files come with).

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    // Elsewhere the crate is a stub.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        glib_build_tools::compile_resources(&["data"], "data/baud.gresource.xml", "baud.gresource");
    }
}
