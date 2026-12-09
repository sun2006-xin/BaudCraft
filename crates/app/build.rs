fn main() {
    println!("cargo:rerun-if-changed=assets/baudcraft-icon.ico");

    #[cfg(windows)]
    {
        if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
            let mut res = winresource::WindowsResource::new();
            res.set_icon("assets/baudcraft-icon.ico");
            res.set("ProductName", "BaudCraft");
            res.set(
                "FileDescription",
                "BaudCraft (波特工匠) — Rust 工业级串口调试工作台",
            );
            res.set("OriginalFilename", "baudcraft-app.exe");
            res.compile().unwrap_or_else(|err| {
                panic!(
                    "failed to compile Windows icon/version resource from assets/baudcraft-icon.ico: {err}"
                )
            });
        }
    }
}
