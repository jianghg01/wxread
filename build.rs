fn main() {
    println!("cargo:rerun-if-changed=assets/wxread.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/wxread.ico");
        let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".into());
        res.set("ProductName", "wxread");
        res.set("FileDescription", "本地微信聊天记录阅读器");
        res.set("OriginalFilename", "wxread.exe");
        res.set("FileVersion", &version);
        res.set("ProductVersion", &version);
        res.compile().expect("编译 Windows 图标资源失败");
    }
}
