#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    #[cfg(target_os = "linux")]
    {
        // WebKitGTK's DMA-BUF renderer crashes on start or shows a blank window with many
        // GPU/driver combinations (SteamOS, Arch, Bazzite, NVIDIA). Respect a value the user set.
        if std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_none() {
            std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
        }
        // NVIDIA proprietary driver on Wayland: avoid the explicit-sync crash.
        if std::path::Path::new("/proc/driver/nvidia").exists() && std::env::var_os("__NV_DISABLE_EXPLICIT_SYNC").is_none() {
            std::env::set_var("__NV_DISABLE_EXPLICIT_SYNC", "1");
        }
    }
    loadout_lib::install_crash_log();
    loadout_lib::run()
}
