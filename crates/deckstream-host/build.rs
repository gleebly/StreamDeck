fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // Put the VA-API interposers (src/va_live.rs) in the executable's dynamic symbol table so that
    // GStreamer's libgstva binds to them instead of libva.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        for sym in ["vaCreateBuffer", "vaEndPicture"] {
            println!("cargo:rustc-link-arg-bins=-Wl,--export-dynamic-symbol={sym}");
        }
    }
}
