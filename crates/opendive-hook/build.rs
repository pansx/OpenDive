fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        // opendive_hook.dll is loaded dynamically via LoadLibraryW; skip creating an
        // unused import library (.lib/.exp) and keep MSVC linker output completely silent.
        println!("cargo:rustc-cdylib-link-arg=/NOIMPLIB");
        println!("cargo:rustc-cdylib-link-arg=/NOEXP");
    }
}
