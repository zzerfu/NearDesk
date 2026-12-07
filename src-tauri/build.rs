fn main() {
    let mut attributes = tauri_build::Attributes::new();

    #[cfg(windows)]
    {
        let manifest = include_str!("platform/windows/app.manifest");
        attributes = attributes.windows_attributes(
            tauri_build::WindowsAttributes::new().app_manifest(manifest),
        );
    }

    tauri_build::try_build(attributes).expect("failed to run tauri-build");
}
