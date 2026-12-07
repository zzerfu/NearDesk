fn main() {
    // Windows 需要显式挂上 PerMonitorV2 DPI 感知清单，否则高分屏下鼠标坐标会偏移。
    #[cfg(windows)]
    {
        let manifest = include_str!("platform/windows/app.manifest");
        let attributes = tauri_build::Attributes::new().windows_attributes(
            tauri_build::WindowsAttributes::new().app_manifest(manifest),
        );
        tauri_build::try_build(attributes).expect("failed to run tauri-build");
    }

    #[cfg(not(windows))]
    {
        tauri_build::try_build(tauri_build::Attributes::new()).expect("failed to run tauri-build");
    }
}
