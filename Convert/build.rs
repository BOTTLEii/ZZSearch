fn main() {
    // 仅链接参数受此脚本控制，文档和面板改动无需重做转换引擎的全程序优化。
    println!("cargo:rerun-if-changed=build.rs");
    // 缺少可选媒体组件的系统也能启动并转换其他格式。
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg=delayimp.lib");
        for dll in ["mfplat.dll", "mfreadwrite.dll"] {
            println!("cargo:rustc-link-arg=/DELAYLOAD:{dll}");
        }
    }
}
