fn main() {
    // libsteam_api ships beside this library. macOS finds it through Valve's
    // @loader_path install name and Windows through the DLL's own directory.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        println!("cargo:rustc-cdylib-link-arg=-Wl,-rpath,$ORIGIN");
    }
}
