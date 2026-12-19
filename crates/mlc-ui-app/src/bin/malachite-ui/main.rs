//! `malachite-ui` — the GPUI desktop client. sub-zero runs it from
//! `ui/builds/current/malachite-ui` (hot swap + rollback); users start it
//! through the `malachite` launcher. Running it directly works too
//! (development, `--mock`).
//!
//! ```text
//! malachite-ui [--mock] [--socket PATH] [--no-autostart]
//! ```

mod gui;

// The identity `mlc_protocol::build::read_embedded` finds in this file without running it.
mlc_protocol::embed_build_info!("malachite-ui");

/// `--build-info` / `--version` (docs/specs/updates.md §3.5): answered before anything else is initialised (no
/// window, no socket, no logging), so that sub-zero and the updater can ask a binary who it is without side
/// effects. Returns the exit code when a flag was handled.
fn identity_flags(info: impl FnOnce() -> mlc_protocol::BuildInfo) -> Option<i32> {
    let mut args = std::env::args().skip(1);
    let flag = args.find(|a| matches!(a.as_str(), "--build-info" | "--version" | "-V"))?;
    let info = info();
    if flag == "--build-info" {
        match serde_json::to_string_pretty(&info) {
            Ok(json) => println!("{json}"),
            Err(e) => {
                eprintln!("malachite-ui: cannot print the build info: {e}");
                return Some(1);
            }
        }
    } else {
        println!("{} {} ({})", info.component, info.version, info.commit);
    }
    Some(0)
}

fn main() {
    if let Some(code) = identity_flags(|| mlc_protocol::build::current("malachite-ui")) {
        std::process::exit(code);
    }
    let args = match gui::parse_args(std::env::args().skip(1), std::env::var("MLC_UI_MOCK").ok().as_deref()) {
        Ok(gui::Parsed::Run(a)) => a,
        Ok(gui::Parsed::Exit(msg)) => {
            println!("{msg}");
            return;
        }
        Err(e) => {
            eprintln!("malachite-ui: {e}");
            std::process::exit(2);
        }
    };
    gui::init_logging();
    gui::run(args);
}
