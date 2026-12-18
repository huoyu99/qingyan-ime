//! 给 cdylib 传模块定义文件，把四个 COM 入口标 PRIVATE，消 LNK4104。
//!
//! 导出本身靠 `src/com/mod.rs` 的 `#[unsafe(no_mangle)]`，rustc 生成的
//! symbols.o 里没带 PRIVATE，MSVC 链接器就警告「导出符号应为 PRIVATE」。
//! `exports.def` 与 /EXPORT 同名合并，PRIVATE 以 .def 为准，符号照常导出、
//! 只是不进导入库（没人链接这个 DLL，regsvr32 / COM 按名查找）。

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=exports.def");
    // 只对 Windows MSVC 的 cdylib 有意义；gnu 链接器不认 /DEF: 这种写法，
    // 非 Windows 目标（CI 的 Linux/macOS 检查）直接跳过。
    let windows = std::env::var_os("CARGO_CFG_WINDOWS").is_some();
    let msvc = std::env::var("CARGO_CFG_TARGET_ENV").is_ok_and(|env| env == "msvc");
    if windows && msvc {
        let manifest =
            std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR 由 cargo 设置");
        println!("cargo:rustc-cdylib-link-arg=/DEF:{manifest}/exports.def");
    }
}
