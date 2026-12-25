fn main() {
    println!("cargo:rerun-if-changed=../../assets/cloudmount.ico");
    #[cfg(windows)]
    {
        // WinFsp's DLL is delay-loaded so the exe starts (and can print a helpful
        // message) even when WinFsp is not installed.
        winfsp::build::winfsp_link_delayload();

        let mut res = winresource::WindowsResource::new();
        res.set_icon("../../assets/cloudmount.ico")
            .set("ProductName", "CloudMount")
            .set("FileDescription", "CloudMount command line")
            .set("LegalCopyright", "GPL-3.0-or-later");
        if let Err(e) = res.compile() {
            println!(
                "cargo:warning=could not embed the icon (needs the Windows SDK's rc.exe): {e}"
            );
        }
    }
}
