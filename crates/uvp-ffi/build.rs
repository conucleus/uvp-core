//! 把 uvp-core 的内容树哈希在编译期烧进 uvp-ffi 二进制（构建指纹）。

include!("../build_fingerprint.rs");

fn main() {
    emit_build_fingerprint("uvp-ffi");
}
