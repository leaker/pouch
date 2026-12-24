use tauri_build::{Attributes, WindowsAttributes};

fn main() {
    let mut attributes = Attributes::new();

    // Tauri embeds its app manifest in pouch.exe only. Test executables need it
    // too: without Common Controls v6 Windows refuses to start them with
    // STATUS_ENTRYPOINT_NOT_FOUND. So let the linker write it for every target.
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg=/MANIFESTDEPENDENCY:type='win32' \
             name='Microsoft.Windows.Common-Controls' version='6.0.0.0' \
             processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'"
        );
        attributes = attributes.windows_attributes(WindowsAttributes::new_without_app_manifest());
    }

    tauri_build::try_build(attributes).expect("tauri-build failed");
}
