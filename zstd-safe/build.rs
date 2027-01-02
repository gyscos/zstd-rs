fn main() {
    // Force the `std` feature in some cases
    let target_arch =
        std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();

    if target_arch.starts_with("wasm") || target_os == "hermit" {
        println!("cargo:rustc-cfg=feature=\"std\"");
        // rustc-cfg bypasses Cargo, so enable `std`'s `alloc` feature too.
        println!("cargo:rustc-cfg=feature=\"alloc\"");
    }
}
