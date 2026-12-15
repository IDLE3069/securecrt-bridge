fn main() {
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        // COM resolves these exports at runtime. Keep them in the DLL export
        // table without advertising them to consumers of the import library.
        for entry in ["DllGetClassObject", "DllCanUnloadNow"] {
            println!("cargo:rustc-cdylib-link-arg=/EXPORT:{entry},PRIVATE");
        }
    }
}
