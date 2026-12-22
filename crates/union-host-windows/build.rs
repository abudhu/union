fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    if std::env::var("TARGET").as_deref() == Ok("aarch64-pc-windows-msvc") {
        // Opt only the GUI into the OS's themed buttons and checkboxes.
        println!("cargo::rustc-link-arg-bin=union-desktop=/MANIFEST:EMBED");
        println!(
            "cargo::rustc-link-arg-bin=union-desktop=/MANIFESTDEPENDENCY:type='win32' name='Microsoft.Windows.Common-Controls' version='6.0.0.0' processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'"
        );
    }
}
