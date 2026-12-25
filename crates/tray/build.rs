fn main() {
    println!("cargo:rerun-if-changed=ui/settings.html");
    println!("cargo:rerun-if-changed=../../assets/cloudmount.ico");
    #[cfg(windows)]
    {
        // WinFsp is delay-loaded: the app starts without it and explains how to install it.
        winfsp::build::winfsp_link_delayload();

        // Embed the program icon and version details (Explorer, Task Manager, taskbar).
        let mut res = winresource::WindowsResource::new();
        res.set_icon("../../assets/cloudmount.ico")
            .set("ProductName", "CloudMount")
            .set("FileDescription", "CloudMount")
            .set("LegalCopyright", "GPL-3.0-or-later");
        if let Err(e) = res.compile() {
            // Don't fail the build over the icon; it's cosmetic.
            println!(
                "cargo:warning=could not embed the icon (needs the Windows SDK's rc.exe): {e}"
            );
        }
    }
}
