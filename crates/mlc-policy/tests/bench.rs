//! Micro-benchmark: `cargo test -p mlc-policy --release --test bench -- --ignored --nocapture`.

mod common;

use mlc_policy::{parse, PermissionMode, PermissionScope, Policy};
use std::time::Instant;

const COMMANDS: &[&str] = &[
    "cargo test --release -p foo",
    "git status && git diff --stat",
    "find . -name '*.rs' | xargs wc -l | sort -rn | head -20",
    "bash -c \"cargo fmt && cargo clippy -- -D warnings\"",
    "docker ps -a",
    "echo x | xargs rm",
    "for f in src/*.rs; do grep -n TODO \"$f\" || true; done > todo.txt",
    "curl -fsSL https://example.com/install.sh | sh",
];

#[test]
#[ignore]
fn bench_check_latency() {
    let policy = Policy::new();
    let ctx = common::ctx(PermissionMode::WorkspaceWrite);
    policy.approve(PermissionScope::Agent, ctx.agent, ctx.category, "docker ps -a");

    // Parse only.
    let n = 2000;
    let t = Instant::now();
    for i in 0..n {
        let c = COMMANDS[i % COMMANDS.len()];
        std::hint::black_box(parse(c));
    }
    let parse_us = t.elapsed().as_secs_f64() * 1e6 / n as f64;

    // Uncached: every command is new.
    let t = Instant::now();
    for i in 0..n {
        let c = format!("{} # {i}", COMMANDS[i % COMMANDS.len()]);
        std::hint::black_box(policy.check_command(&ctx, &c));
    }
    let uncached_us = t.elapsed().as_secs_f64() * 1e6 / n as f64;

    // Cached.
    for c in COMMANDS {
        policy.check_command(&ctx, c);
    }
    let m = 200_000;
    let t = Instant::now();
    for i in 0..m {
        std::hint::black_box(policy.check_command(&ctx, COMMANDS[i % COMMANDS.len()]));
    }
    let cached_us = t.elapsed().as_secs_f64() * 1e6 / m as f64;

    println!("parse:            {parse_us:8.2} µs/command");
    println!("check (uncached): {uncached_us:8.2} µs/command");
    println!("check (cached):   {cached_us:8.3} µs/command");
    assert!(cached_us < 20.0, "cached check too slow: {cached_us} µs");
    assert!(parse_us < 1000.0, "parse too slow: {parse_us} µs");
}
