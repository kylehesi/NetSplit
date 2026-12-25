fn main() {
    let config = slint_build::CompilerConfiguration::new().with_style("fluent-dark".into());
    slint_build::compile_with_config("ui/main.slint", config)
        .expect("failed to compile the Slint UI");

    // Icon and name shown by Explorer, the taskbar and Task Manager.
    println!("cargo:rerun-if-changed=ui/app.ico");
    winresource::WindowsResource::new()
        .set_icon("ui/app.ico")
        .set("FileDescription", "NetSplit")
        .set("ProductName", "NetSplit")
        .set("CompanyName", "kylehesi")
        .set("LegalCopyright", "Copyright (c) 2026 kylehesi, MIT License")
        .compile()
        .expect("failed to compile the Windows resources");
}
