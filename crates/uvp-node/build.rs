//! macOS 动态查找符号 + 把 uvp-core 的内容树哈希在编译期烧进 NAPI 产物。

include!("../build_fingerprint.rs");

fn main() {
    #[cfg(target_os = "macos")]
    {
        println!("cargo:rustc-link-arg=-undefined");
        println!("cargo:rustc-link-arg=dynamic_lookup");
    }
    emit_build_fingerprint("uvp-node");
}
