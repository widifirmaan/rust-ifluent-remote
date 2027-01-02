#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod audio;
mod clipboard;
mod config;
mod deps;
mod device;
mod display;
mod files;
mod hevc;
mod input;
mod logging;
mod pasteboard;
mod paths;
mod specs;
mod swdecode;
mod ui;
mod vault;
mod video;
mod win;

use config::ConfigStore;
use paths::AppPaths;
use vault::Vault;
use video::VideoBus;

fn main() {
    if let Err(message) = bootstrap() {
        win::message_box_error("iFluent Remote", &message);
        std::process::exit(1);
    }
}

/// `--no-tail` (also accepts the common `---no-tail` typo) simulates a
/// logged-out Tailscale on this PC without touching the real service, so the
/// wizard/preflight fallback path can be exercised safely. `--no-tail=...` is
/// not a flag value and is deliberately ignored.
fn no_tail_requested<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    args.into_iter()
        .any(|arg| matches!(arg.as_ref(), "--no-tail" | "---no-tail"))
}

fn bootstrap() -> Result<(), String> {
    let no_tail = no_tail_requested(std::env::args().skip(1));
    let exe = std::env::current_exe()
        .map_err(|e| format!("Cannot locate the application executable: {e}"))?;
    let exe_dir = exe
        .parent()
        .ok_or_else(|| "Cannot determine the application folder.".to_string())?;
    // Reject a second launch from the same folder before it touches `data/`
    // or asks winget for dependencies. Held until the process exits.
    let _instance = win::acquire_single_instance(exe_dir)?;
    let paths = AppPaths::init()?;
    // Child processes (shell helpers, IDE tools) inherit TEMP/TMP; point
    // both at data/tmp before anything spawns so scratch stays inside data/.
    std::env::set_var("TEMP", &paths.tmp);
    std::env::set_var("TMP", &paths.tmp);
    logging::init(&paths.log_file())?;
    tracing::info!("iFluent Remote starting from {}", paths.exe_dir.display());
    if no_tail {
        tracing::info!("simulasi Tailscale belum login aktif (--no-tail)");
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("ifluent")
        .build()
        .map_err(|e| format!("Gagal membuat runtime async: {e}"))?;

    let video = VideoBus::new();
    let vault = Vault::open(paths.clone())?;
    let config = ConfigStore::open(paths.clone())?;

    ui::run(
        paths,
        runtime,
        video,
        config,
        std::sync::Arc::new(vault),
        no_tail,
    );
}

#[cfg(test)]
mod tests {
    use super::no_tail_requested;

    #[test]
    fn no_tail_flag_is_parsed_only_as_an_exact_flag() {
        assert!(no_tail_requested(["--no-tail"]));
        assert!(no_tail_requested(["---no-tail"]));
        assert!(no_tail_requested(["other", "--no-tail", "extra"]));
        assert!(!no_tail_requested(Vec::<&str>::new()));
        assert!(!no_tail_requested(["--no-tail=1", "no-tail", "--no-tailx"]));
    }
}
