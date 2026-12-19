use clap::Parser;

// The identity `mlc_protocol::build::read_embedded` finds in this file without running it.
mlc_protocol::embed_build_info!("mlc");

fn main() {
    // `--version` and `--build-info` answer before anything is parsed, started or connected.
    if let Some(code) = mlc_cli::version::early() {
        std::process::exit(code);
    }
    let cli = mlc_cli::Cli::parse();
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: cannot start the async runtime: {e}");
            std::process::exit(1);
        }
    };
    let code = match rt.block_on(mlc_cli::run(cli)) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("{} {}", mlc_cli::style::red("error:"), error_chain(&e));
            1
        }
    };
    // Don't wait for blocked stdin readers or other background work.
    rt.shutdown_background();
    std::process::exit(code);
}

/// `e` and its causes joined by ": ", skipping a cause whose text is already
/// part of the message (thiserror's `"{0}"` + `#[from]` repeats it otherwise).
fn error_chain(e: &anyhow::Error) -> String {
    let mut out = e.to_string();
    for cause in e.chain().skip(1) {
        let c = cause.to_string();
        if !out.contains(&c) {
            out.push_str(": ");
            out.push_str(&c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn error_chain_skips_repeats() {
        let inner = std::io::Error::other("disk full");
        let e = anyhow::Error::new(inner).context("io: disk full").context("saving");
        assert_eq!(super::error_chain(&e), "saving: io: disk full");
    }
}
