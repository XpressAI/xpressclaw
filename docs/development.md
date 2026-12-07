# XpressClaw Developer Guide

This guide covers source builds, repository architecture, native runner image
development, tests, and release mechanics. Installation and ordinary product
usage stay in the [README](../README.md).

## Prerequisites

- [Rust](https://rustup.rs/) stable toolchain
- [Node.js](https://nodejs.org/) 20+
- The [Tauri system dependencies](https://v2.tauri.app/start/prerequisites/)
  when building Desktop
- Docker or Podman for isolated ACP harnesses

Clone the repository and its submodules:

```bash
git clone --recurse-submodules https://github.com/XpressAI/xpressclaw.git
cd xpressclaw
```

## Build from source

Build the CLI/server and Desktop app:

```bash
./build.sh
```

The CLI/server is one executable with the web frontend embedded. Build it
without Desktop:

```bash
npm ci --prefix frontend
npm run build --prefix frontend
cargo build --release -p xpressclaw-cli
./target/release/xpressclaw up --instance "$HOME/.xpressclaw"
```

On Windows, use `build.ps1`; the CLI output is
`target\release\xpressclaw.exe`.

Individual Rust targets can also be built directly:

```bash
cargo build -p xpressclaw-core
cargo build -p xpressclaw-server
cargo build --release -p xpressclaw-cli
```

For a signed and notarized macOS Desktop build, use `./build-signed.sh`.

## Development mode

Run the Rust control plane and frontend development server separately:

```bash
# Terminal 1
cargo run -- up --instance .

# Terminal 2
cd frontend && npm run dev
```

The frontend proxies API calls to `localhost:8935`. `--instance .`
deliberately selects this checkout's development `xpressclaw.yaml`; omit it
when exercising normal `~/.xpressclaw` discovery.

## Build storage

`target/` contains compiler intermediates, dependency libraries, test binaries,
and caches from previous builds. It can be much larger than the compressed
application installer. Cargo does not automatically remove every artifact left
by changed features, dependencies, toolchains, or old source worktrees.

The checked-in `.cargo/config.toml` disables incremental compilation and uses
line-table debug information for development builds and tests. Backtraces retain
file names and line numbers. Recompiling a changed crate can take longer, and
inspecting variables in a debugger requires opting into full debug information:

```bash
CARGO_INCREMENTAL=1 CARGO_PROFILE_DEV_DEBUG=2 cargo build -p xpressclaw-cli
CARGO_INCREMENTAL=1 CARGO_PROFILE_TEST_DEBUG=2 cargo test -p xpressclaw-core
```

These are standard [Cargo profile overrides](https://doc.rust-lang.org/cargo/reference/profiles.html).
Release builds keep their existing profile.

Put task worktrees under `.worktrees/<task>` instead of inside `target/`. For
direct Cargo checks/tests across worktrees, reuse the main checkout's cache:

```bash
CARGO_TARGET_DIR="$(git rev-parse --path-format=absolute --git-common-dir)/../target" \
  cargo test -p xpressclaw-core
```

Use a separate shared target directory for container builds or a different
toolchain. Do not apply this override to `build.sh`/`build.ps1`: those packaging
scripts expect binaries in the current checkout's normal `target/` paths.

Before cleanup, stop builds and check for programs running from the selected
target directory, including `target/debug/xpressclaw`. `cargo clean --profile dev`
removes debug/test executables as well as compiler caches, while retaining release
output. Stop those programs first and preserve any executable needed for restart
outside the target directory. If a program must remain running, skip profile-wide
cleanup and remove only inspected cache directories that contain neither active
executables nor source worktrees.

When using a shared target, pass the same `CARGO_TARGET_DIR` for cleanup. Check
`git worktree list` first: older checkouts may contain source worktrees under
`target/`, so deleting the entire directory or using unrestricted `cargo clean`
would delete that source too.

## Repository architecture

XpressClaw is a Cargo workspace with four crates:

| Crate | Purpose |
|---|---|
| `xpressclaw-core` | Projects, Conversations, Agents, sessions, tasks, workflows, SQLite, and worker isolation |
| `xpressclaw-server` | Axum API, SSE streaming, and the embedded SvelteKit frontend |
| `xpressclaw-cli` | Local control-plane lifecycle, server, health, and synchronization commands |
| `xpressclaw-tauri` | Native Desktop app and system tray |

The main runtime pieces are:

```text
xpressclaw
+-- Axum server and embedded SvelteKit frontend
+-- Projects, Conversations, Agents, Tasks, shared memory, and files
+-- Durable SQLite state and event logs
+-- ACP clients and task/Conversation dispatchers
+-- Docker/Podman manager for retained per-Agent containers
```

Harnesses own their instructions, tools, reasoning loops, and subagents.
XpressClaw owns durable coordination, isolation, orchestration, and
presentation.

### API timestamp contract

All server timestamps represent UTC. SQLite-backed fields may be serialized as
`YYYY-MM-DD HH:mm:ss` without an explicit zone; RFC 3339 producers retain their
existing `Z` or numeric offset. Frontend code must parse both forms through
`frontend/src/lib/serverTime.ts` so a zone is added only to zone-less SQLite
values.

Work timing is phase-specific. `response_queued_at` anchors queue wait and
`response_started_at` anchors active response generation. Legacy `created_at`
and `started_at` fields remain available for compatibility but must not be used
as current-turn response-latency anchors when the explicit fields are present.

## Desktop feature permissions

The main window and secondary workspace windows use the selected instance origin. New workspace windows inherit the main window configuration, including HTML drag-and-drop. The frontend uses profile-scoped commands for operations on the Desktop machine.

| Feature | Desktop implementation |
| --- | --- |
| Dictation | WebKitGTK handles audio-only requests with a native consent dialog. WKWebView uses the signed macOS app's audio-input entitlement and microphone usage description. WebView2 uses the Windows microphone permission flow. Capture requires a secure context. |
| Read aloud | A user click starts Web Audio playback through the system output device. |
| Clipboard | Copy and paste use the WebView’s clipboard gesture first. Desktop can write text or read a bounded PNG when the WebView cannot complete the operation. A remote profile also needs confirmation for either native fallback. |
| Action confirmations and alerts | Destructive actions await the result of a window-parented Desktop dialog. Cancel, closing the dialog, or a rejected request cancels the action. |
| File selection and drag-and-drop | File inputs use the WebView's file chooser. Workspace and board drag events use HTML drag-and-drop in both window types. |
| Download and browser links | A profile-checked download streams to a file selected in a native Save dialog. HTTP(S) browser links go through the profile-checked system opener. |
| Workspace and window controls | Desktop creates secondary windows only for workspace URLs on the verified instance. Titlebar actions target the calling window. |
| Embedded content | Preview frames have sandbox and Permissions Policy attributes. The instance document permits its own microphone access and disables camera and display capture. |
| Profile login and credentials | The native profile commands check the selected origin and instance identity. The local login flow installs a WebView session using OS credential storage. |
| Live updates, terminal, and workspace persistence | SSE, WebSockets, and web storage use the instance origin. PWA service worker registration is browser-only. |

After building the Desktop crate, run `node --test scripts/tests/desktop-bridge.test.mjs` with the frontend dependencies installed to check frontend IPC names against the registered handlers and generated profile ACLs. Linux CI runs `scripts/tests/desktop-permissions.py` with both local and remote profiles. It uses real WebKitGTK windows, X11 file and clipboard interactions, a virtual microphone and output device, and a loopback speech provider. The macOS release check inspects the bundled usage description and the signed executable's entitlement.

## Responsive workspace layout

Workspace panes use the measured workspace width to decide how many panes fit.
Task details and Conversation task lists use their own pane width. Narrowing the
window keeps the focused pane visible; the other panes remain mounted so their
drafts, editor models, and scroll positions survive reopening the larger layout.

When the browser exposes `window.viewport.segments`, the workspace intersects
those rectangles with the area available above the keyboard. It places panes
inside the resulting regions, with navigation and task sheets constrained to
the selected region. Resize, visual-viewport, and device-posture events update
the layout without changing the saved pane arrangement.

The browser tests simulate segment rectangles and keyboard geometry in Chromium
and WebKit, covering the [Duo viewport sizes documented by WebKit](https://webkit.org/blog/18486/webkit-features-for-safari-27-1/#viewport-sizes):

```bash
npm --prefix frontend run test:e2e -- --grep 'adaptive workspace|mobile editing'
```

## Native runner images

Native runners use the CLI version installed in their image, independently of
the host's CLI version. Rootful macOS runtimes retain the image's user so its
home directory is writable. Linux runtimes use the host UID/GID, and rootless
engines use container root to map bind mounts to the engine's user. Changes to
this policy use the normal retained-environment recovery, preserving files.

Build all standard and host-engine runner variants:

```bash
./build.sh --with-runners
```

Build only selected products:

```bash
./build.sh --runner=codex --runner=deepseek-harness
```

Or build one image directly:

```bash
docker buildx build --load \
  -f harnesses/native/codex/Dockerfile \
  -t xpressclaw-runner-codex:latest \
  -t localhost/xpressclaw-runner-codex:latest \
  harnesses/native
```

The Codex Dockerfile verifies its presentation runtime by creating, rendering,
and validating a real PPTX during the build. After a custom build, confirm the
capability contract as well:

```bash
docker image inspect xpressclaw-runner-codex:latest \
  --format '{{ index .Config.Labels "io.xpressclaw.presentations" }} {{ index .Config.Labels "io.xpressclaw.presentations.pptxgenjs" }}'
docker run --rm xpressclaw-runner-codex:latest \
  /opt/xpressclaw/presentation-runtime/bin/xpressclaw-presentation-runtime
```

The expected values are `xpressclaw-pptx-v1`, `4.0.1`, and absolute paths
inside `/opt/xpressclaw/presentation-runtime`. See
[`docs/presentations.md`](presentations.md) for the publication boundary and
custom-image contract.

Parameterized npm runners, including DeepSeek Harness, should normally be
built through the shared script so the pinned package, runtime preparation,
and ACP smoke arguments remain identical to CI:

```bash
./scripts/build-runner-images.sh deepseek-harness
```

Set `CONTAINER_RUNTIME=docker` or `CONTAINER_RUNTIME=podman` when invoking
`scripts/build-runner-images.sh` to override automatic runtime detection.
Use the `runner-host` Dockerfile target only for trusted harnesses that need
Docker CLI, Compose, Buildx, and access to the host container engine.

Each newly published GHCR package must be public before a release can proceed.
The release workflow verifies that every runner image can be pulled without
credentials. See `harnesses/native/README.md` for image customization and the
separation between Agent runners and development environments.

## Harness capabilities

When host login is enabled, XpressClaw mounts the selected native harness's
configuration directory so its skills, plugins, hooks, custom agents, and user
settings remain available. Repository configuration is discovered through the
Agent workspace. Extra configuration trees can be attached with Agent volume
mounts and environment values.

MCP servers are defined once and enabled per harness. Stdio commands must be
absolute paths inside that harness image; remote HTTP and SSE endpoints do not
need to be installed in the image. After the first turn, composers and
workflow editors show the commands, modes, models, and reasoning controls the
ACP harness actually advertises.

The DeepSeek Harness image smoke launches the real `dsh-acp` adapter against a
loopback DeepSeek-compatible stream. It verifies authentication, image
ingestion, two coexisting sessions, MCP propagation, streamed reasoning/text,
plans, tools, diffs, permissions, active cancellation, session list/load,
persistence across process restart, and clean shutdown without a paid or
external provider call.

## Tests and formatting

```bash
# Rust tests
cargo test -p xpressclaw-core -p xpressclaw-server -p xpressclaw-cli

# Frontend
npm --prefix frontend run check
cd frontend
npx playwright install chromium webkit
npm run test:e2e
cd ..

# Installer
sh -n install.sh
bash scripts/test-install.sh

# Rust formatting and linting
./scripts/rustfmt.sh --check
cargo clippy \
  -p xpressclaw-core \
  -p xpressclaw-server \
  -p xpressclaw-cli \
  -p xpressclaw-tauri \
  --all-targets -- -D warnings
```

Use `./scripts/rustfmt.sh`, not `cargo fmt --all`; Cargo's workspace traversal
can otherwise modify the third-party `external/ready-agent-cog` submodule.

## Release versioning and artifacts

The release line comes from `[workspace.package]` in `Cargo.toml`. Verify that
Tauri, frontend, lockfile, and bundled MCP metadata agree with it:

```bash
node scripts/release-metadata.mjs --check
```

Automated prereleases use the next numeric build as the patch version. The
release workflow builds Desktop packages and standalone CLI/server archives
from the same binaries, then publishes `SHA256SUMS` for every asset.

Stable releases are explicit numeric tags such as `v0.3.0`. Main pushes and
manual branch builds continue to publish prereleases and never become GitHub's
latest stable release. To prepare a stable promotion:

1. Select a successful prerelease and record its tag, source commit, and pinned
   runner revision in `.github/stable-release.json` with the desired version.
2. Run `node scripts/release-metadata.mjs --set-version 0.3.0` to synchronize the
   release line. Add release notes in `docs/releases/0.3.0.md`, validate with
   `node --test scripts/release-*.test.mjs`, and review the release commit.
3. After CI and review pass, push the matching numeric tag at that commit.
   The workflow checks the source tag against its recorded commit and ancestry,
   rebuilds all packages with the exact stable version, retains the source
   prerelease's native build number and runner images, and publishes the stable
   release as GitHub's latest after all platform builds and image checks pass.

For local verification, `node scripts/release-metadata.mjs --build 123 --version
0.3.0` stamps a stable marketing version independently of the native build
number. Version stamping changes files in place; use an isolated checkout.
Setting `GITHUB_REF_TYPE=tag GITHUB_REF_NAME=v0.3.0` when running
`node scripts/release-plan.mjs` previews the stable plan without modifying files.

The installer uses stable archive names:

- `xpressclaw-cli-aarch64-apple-darwin.tar.gz`
- `xpressclaw-cli-x86_64-apple-darwin.tar.gz`
- `xpressclaw-cli-x86_64-unknown-linux-gnu.tar.gz`
- `xpressclaw-cli-x86_64-pc-windows-msvc.zip`

By default, `install.sh` follows GitHub's `releases/latest`, which excludes
prereleases. Test or install a specific prerelease explicitly:

```bash
curl -fsSL https://raw.githubusercontent.com/XpressAI/xpressclaw/main/install.sh \
  | XPRESSCLAW_VERSION=v0.3.0-rc.1 sh
```
