//! Compiles the C-variadic half of the interface (`csrc/variadic.c`):
//! stable Rust cannot define a function that takes `...`.

fn main() {
    println!("cargo:rerun-if-changed=csrc/variadic.c");
    println!("cargo:rerun-if-changed=build.rs");
    cc::Build::new()
        .file("csrc/variadic.c")
        .warnings(true)
        .extra_warnings(true)
        .compile("hipp_variadic");
    // The name programs linked against SQLite's shared library look for.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        println!("cargo:rustc-cdylib-link-arg=-Wl,-soname,libsqlite3.so.0");
    }
}
