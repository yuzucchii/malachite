//! The read-only snapshot every mock project serves as its `main` branch
//! (moved here from the archive's `mlc-ui-app/src/app/project_files.rs`, so
//! the app owns no fixture data). The explorer, the terminal's mock shell,
//! `Outline` and `Grep` all read it through the protocol.
//!
//! Paths are virtual and relative to the project root. The language follows
//! the root's folder name, so a renamed project keeps its layout: `malachite`,
//! `cli`, `worker` and `*-cli` / `*-worker` folders hold a Rust workspace,
//! everything else a Next.js + Prisma app.

/// One file of the snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FixtureFile {
    pub path: String,
    pub bytes: Vec<u8>,
}

/// A 1×1 transparent PNG, so the explorer has a binary file to show.
const ICON_PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00,
    0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0a, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63,
    0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60,
    0x82,
];

/// The snapshot of `project`, sorted by path.
pub(super) fn snapshot(project: &mlc_protocol::Category) -> Vec<FixtureFile> {
    let root = project.root.file_name().and_then(|s| s.to_str()).unwrap_or(&project.name);
    files(&project.name, root)
}

/// A root folder named like this holds the Rust workspace.
fn is_rust(root: &str) -> bool {
    matches!(root, "malachite" | "cli" | "worker") || root.ends_with("-cli") || root.ends_with("-worker")
}

pub(super) fn files(name: &str, root: &str) -> Vec<FixtureFile> {
    let rust = is_rust(root);
    let mut result = Vec::new();
    let mut add = |path: &str, content: &str| {
        result.push(FixtureFile { path: path.into(), bytes: content.replace("__PROJECT__", name).into_bytes() });
    };
    add(
        "README.md",
        "# __PROJECT__\n\nLocal development workspace.\n\n## Getting started\nSee docs/setup.md for build and test commands.",
    );
    add(
        ".github/workflows/check.yml",
        if rust {
            "name: __PROJECT__\non: [push]\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@v4\n      - run: cargo test --workspace"
        } else {
            "name: __PROJECT__\non: [push]\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@v4\n      - run: corepack enable\n      - run: pnpm install && pnpm test"
        },
    );
    if rust {
        add(".gitignore", "/target\n.env\n*.log");
        add(
            "Cargo.toml",
            "[workspace]\nresolver = \"2\"\nmembers = [\"crates/*\"]\n\n[workspace.package]\nversion = \"0.1.0\"\nedition = \"2024\"",
        );
        add(
            "docs/setup.md",
            "# Development\n\nBuild the command line client with cargo build -p mlc-cli.\nRun cargo test --workspace to check all crates.",
        );
        add("rustfmt.toml", "edition = \"2024\"\nmax_width = 130");
        for (path, content) in [
            (
                "crates/mlc-cli/src/main.rs",
                r#"use mlc_client::Client;

async fn print_status(client: Client, json: bool) -> Result<()> {
    let status = client.status().await?;
    if json {
        println!("{}", serde_json::to_string(&status)?);
        return Ok(());
    }
    print_table(&status);
    Ok(())
}"#,
            ),
            (
                "crates/mlc-cli/src/status.rs",
                "pub fn print_table(status: &Status) {\n    println!(\"agents: {}\", status.agents);\n}",
            ),
            (
                "crates/mlc-cli/tests/cli.rs",
                "#[test]\nfn status_json() {\n    let report = run(&[\"status\", \"--json\"]);\n    assert!(report.contains(\"agents\"));\n}",
            ),
            (
                "crates/mlc-client/src/lib.rs",
                "pub struct Client { socket: Socket }\n\nimpl Client {\n    pub async fn status(&self) -> Result<Status> {\n        self.socket.request(Request::Status).await\n    }\n}",
            ),
            (
                "crates/mlc-client/tests/reconnect.rs",
                "#[test]\nfn reconnect() {\n    let client = test_client();\n    client.disconnect();\n    assert!(client.reconnect().is_ok());\n}",
            ),
            // The parser the demo chats and the seeded merge talk about (main's side).
            (
                "crates/mlc-policy/src/parse.rs",
                "pub fn parse(command: &str) -> Result<Vec<SimpleCommand>> {\n    let tree = bash::parse(command)?;\n    let mut out = Vec::new();\n    walk(tree.root(), &mut out);\n    Ok(out)\n}\n\nfn unwrap(argv: &[String]) -> &[String] {\n    if argv[0] == \"env\" { return skip_assignments(&argv[1..]); }\n    argv\n}",
            ),
            (
                "crates/mlc-policy/tests/wrappers.rs",
                "#[test]\nfn wrapped_rm() {\n    assert!(denied(\"env FOO=1 rm -rf /\"));\n}",
            ),
            (
                "crates/mlc-protocol/src/lib.rs",
                "pub enum Request { Status, ListAgents }\n\n#[derive(Serialize)]\npub struct Status {\n    pub agents: usize,\n    pub connected: bool,\n}",
            ),
            (
                "crates/mlc-ui-app/src/main.rs",
                "fn main() {\n    gpui::Application::new().run(open_workspace);\n}",
            ),
            (
                "crates/mlc-ui-app/src/app.rs",
                "pub struct Workspace {\n    pub project: String,\n    pub agents: Vec<Agent>,\n}",
            ),
            (
                "crates/mlc-ui-chat/src/chat.rs",
                "pub enum View { Chat, Trajectory }\n\npub struct Chat {\n    pub room: Room,\n    pub view: View,\n}",
            ),
            (
                "crates/mlc-ui-theme/src/lib.rs",
                "pub const ACCENT: u32 = 0x73dfb6;\npub const ROW_HEIGHT: f32 = 38.;",
            ),
        ] {
            add(path, content);
        }
        for package in ["mlc-cli", "mlc-client", "mlc-policy", "mlc-protocol", "mlc-ui-app", "mlc-ui-chat", "mlc-ui-theme"] {
            add(
                &format!("crates/{package}/Cargo.toml"),
                &format!("[package]\nname = \"{package}\"\nversion.workspace = true\nedition.workspace = true"),
            );
        }
        result.push(FixtureFile { path: "crates/mlc-ui-theme/assets/icon.png".into(), bytes: ICON_PNG.to_vec() });
    } else {
        add(".gitignore", "node_modules\n.next\n.env.local");
        add(".next/build-manifest.json", r#"{"pages":{"/":["static/chunks/app.js"]}}"#);
        add(
            "docs/setup.md",
            "# Development\n\nInstall packages with pnpm install.\nStart the local preview with pnpm dev.\nRun pnpm test before opening a pull request.",
        );
        add(
            "prisma/migrations/001_init/migration.sql",
            "CREATE TABLE Project (\n    id INTEGER PRIMARY KEY,\n    name TEXT NOT NULL UNIQUE\n);",
        );
        add(
            "prisma/schema.prisma",
            r#"datasource db {
  provider = "sqlite"
  url      = "file:./dev.db"
}

model Project {
  id    Int    @id @default(autoincrement())
  name  String @unique
}"#,
        );
        add("public/robots.txt", "User-agent: *\nAllow: /");
        add(
            "src/app/page.tsx",
            "import { Header } from '../components/Header'\n\nexport default function Home() {\n  return <Header title=\"__PROJECT__\" />\n}",
        );
        add(
            "src/app/layout.tsx",
            "export default function Layout({ children }) {\n  return <html lang=\"en\"><body>{children}</body></html>\n}",
        );
        add(
            "src/components/Header.tsx",
            "export function Header({ title }: { title: string }) {\n  return <header><h1>{title}</h1></header>\n}",
        );
        add(
            "src/lib/projects.ts",
            "export async function listProjects(db: Database) {\n  return db.project.findMany({ orderBy: { name: 'asc' } })\n}",
        );
        add(
            "tests/home.test.ts",
            "import { test, expect } from '@playwright/test'\n\ntest('renders the project name', async ({ page }) => {\n  await page.goto('/')\n  await expect(page.locator('h1')).toHaveText('__PROJECT__')\n})",
        );
        add("next.config.ts", "export default {\n  reactStrictMode: true,\n  output: 'standalone',\n}");
        let package = serde_json::json!({"name": name, "private": true, "scripts": {"dev": "next dev", "test": "playwright test", "build": "next build"}});
        add("package.json", &serde_json::to_string_pretty(&package).unwrap_or_default());
        add("pnpm-lock.yaml", "lockfileVersion: '9.0'\nsettings:\n  autoInstallPeers: true");
        add(
            "tsconfig.json",
            "{\n  \"compilerOptions\": {\n    \"strict\": true,\n    \"jsx\": \"preserve\"\n  },\n  \"include\": [\"src/**/*\"]\n}",
        );
        result.push(FixtureFile { path: "public/icon.png".into(), bytes: ICON_PNG.to_vec() });
    }
    result.sort_by(|a, b| a.path.cmp(&b.path));
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshots_are_root_relative_and_unique() {
        for (name, root) in [("website", "website"), ("malachite", "malachite"), ("../../custom", "../../custom"), ("transit-cli", "cli")] {
            let snapshot = files(name, root);
            assert!(snapshot.windows(2).all(|w| w[0].path < w[1].path));
            assert!(
                snapshot
                    .iter()
                    .all(|f| !f.bytes.is_empty() && f.path.split('/').all(|p| !matches!(p, "" | "." | "..")))
            );
            assert!(snapshot.iter().any(|f| f.path == "README.md" && String::from_utf8_lossy(&f.bytes).contains(name)));
            assert!(snapshot.iter().any(|f| mlc_protocol::files::looks_binary(&f.bytes)), "one binary file");
        }
        assert!(files("x", "malachite").iter().any(|f| f.path == "Cargo.toml"));
        assert!(files("x", "cli").iter().any(|f| f.path == "Cargo.toml"), "library `cli` folders are Rust");
        assert!(files("x", "website").iter().any(|f| f.path == "package.json"));
    }
}
