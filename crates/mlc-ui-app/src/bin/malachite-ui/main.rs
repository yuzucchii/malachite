//! `malachite-ui` — the GPUI desktop client. sub-zero runs it from
//! `ui/builds/current/malachite-ui` (hot swap + rollback); users start it
//! through the `malachite` launcher. Running it directly works too
//! (development, `--mock`).
//!
//! ```text
//! malachite-ui [--mock] [--socket PATH] [--no-autostart]
//! ```

mod gui;

fn main() {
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
