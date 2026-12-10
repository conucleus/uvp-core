//! 把 uvp-core 的内容树哈希在编译期烧进 uvp-wasm 产物（构建指纹）。

include!("../build_fingerprint.rs");

fn main() {
    emit_build_fingerprint("uvp-wasm");
}
