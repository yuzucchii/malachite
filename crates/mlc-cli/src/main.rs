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
    let mut out = words(e.as_ref());
    for cause in e.chain().skip(1) {
        let c = words(cause);
        if !out.contains(&c) {
            out.push_str(": ");
            out.push_str(&c);
        }
    }
    out
}

/// What mlcd refused with, without its code (`Conflict: …`): that is for programs.
fn words(e: &(dyn std::error::Error + 'static)) -> String {
    let refused = match e.downcast_ref::<mlc_client::ClientError>() {
        Some(mlc_client::ClientError::Rpc(r)) => Some(r),
        _ => e.downcast_ref::<mlc_protocol::RpcError>(),
    };
    refused.map_or_else(|| e.to_string(), |r| r.message.clone())
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_refusal_is_said_without_its_code() {
        let refused = || mlc_client::ClientError::from(mlc_protocol::RpcError::new(mlc_protocol::ErrorCode::Conflict, "it is busy"));
        assert_eq!(super::error_chain(&refused().into()), "it is busy");
        assert_eq!(super::error_chain(&anyhow::Error::new(refused()).context("stopping it")), "stopping it: it is busy");
    }

    #[test]
    fn error_chain_skips_repeats() {
        let inner = std::io::Error::other("disk full");
        let e = anyhow::Error::new(inner).context("io: disk full").context("saving");
        assert_eq!(super::error_chain(&e), "saving: io: disk full");
    }
}
