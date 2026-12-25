fn main() {
    // Icon and details shown by Explorer, services.msc and Task Manager.
    println!("cargo:rerun-if-changed=../ui/ui/app.ico");
    winresource::WindowsResource::new()
        .set_icon("../ui/ui/app.ico")
        .set("FileDescription", "NetSplit service")
        .set("ProductName", "NetSplit")
        .set("CompanyName", "kylehesi")
        .set("LegalCopyright", "Copyright (c) 2026 kylehesi, MIT License")
        .compile()
        .expect("failed to compile the Windows resources");
}
