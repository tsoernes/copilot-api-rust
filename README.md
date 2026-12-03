# Copilot API Rust

A Rust implementation intended to be compatible with a **limited scope** of
[`caozhiyuan/copilot-api`](https://github.com/caozhiyuan/copilot-api). It is not
a complete port or a drop-in replacement: provider routing, many translations,
administration, plugins, and desktop features are not implemented. Responses
WebSockets are available behind an opt-in flag.
See [the compatibility notes](RUST_GUIDE.md#current-scope-and-known-gaps)
before using it.

![Idle process-tree RSS comparison: npx 307 MiB, bunx 111 MiB, Rust 16.9 MiB](assets/idle-rss-comparison.svg)

## Measured idle memory

On 2026-11-25, this host measured the launcher's process-tree RSS after the
same upstream `@jeffreycao/copilot-api@2.9.16` package (or the Rust binary) had
been idle for three seconds on an isolated port:

These are single-host, idle snapshot measurements, not a universal benchmark;
`bunx` still launched the package through its Node shebang on this machine.
RSS is summed across each launcher process group, and package/runtime caches
were warm. Large request bodies and concurrent traffic can raise any result.

[![Live overview of the Rust terminal monitor](assets/screenshots/overview.png)](docs/monitor-gallery.md)

[View the screenshot gallery of all six monitor panes](docs/monitor-gallery.md) · overview is a saved live capture; other panes use synthetic data

## One-command install, sign in, and launch

On Linux or macOS, install the latest checksummed release, run GitHub device
sign-in when credentials are missing, and open the combined server + terminal
monitor:

```bash
curl -fsSL https://raw.githubusercontent.com/tsoernes/copilot-api-rust/rust-port/install.sh | bash
```

The script installs to `~/.local/bin`, prints GitHub's device-login URL and
code when needed, and asks before installing and enabling the Linux systemd
user service. Press Enter to skip automatic startup. If enabled, the service
starts at login and the final command attaches the terminal monitor to it.
Otherwise the monitor starts a temporary API and stops that child when you quit.
In either case the monitor reuses an API already running on `127.0.0.1:4141`.

Review the installer before running it:

```bash
curl -fsSLO https://raw.githubusercontent.com/tsoernes/copilot-api-rust/rust-port/install.sh
less install.sh
bash install.sh
```

Set `COPILOT_API_RUST_INSTALL_SERVICE=1` to accept service installation
non-interactively, or `0` to decline without prompting. To install without
signing in, prompting for the service, or opening the monitor, set
`COPILOT_API_RUST_INSTALL_ONLY=1`. The installer is available for Linux and
macOS on x86_64 and ARM64. Windows users should use `cargo-binstall` or the
release ZIP below.

## What this provides from Copilot API

- GitHub Copilot device sign-in, token reuse, and token refresh.
- A basic proxy for `/models`, `/chat/completions`, `/embeddings`, and `/responses`, with `/v1` aliases, plus native `/v1/messages` pass-through. Upstream status codes and bodies are forwarded; response and SSE bodies are streamed. Model/route support depends on Copilot.
- Opt-in Responses WebSocket transport on `/responses` and `/v1/responses`.
  Run `serve --responses-websockets` (or set
  `COPILOT_API_RESPONSES_WEBSOCKETS=true`) and set the Codex provider's
  `supports_websockets = true`. The same sanitizer and usage accounting are
  used as HTTP; WebSocket traffic is one active request per connection and is
  relayed directly from Codex to GitHub Copilot.
- Local usage monitoring through both an HTTP viewer and a terminal dashboard. The monitor includes request, token, model, session, quota, and catalog views; reported usage is stored locally in SQLite and cost figures are estimates, not bills. The quota view estimates time to zero after observing a recent drop in GitHub-reported remaining balance; resets or usage changes can shift the estimate.
- A model catalog fetched from Copilot’s `/models` endpoint, with name filtering, price sorting, and separately identified GitHub reference prices.
- Automatic Codex catalog refresh at API startup, plus a CLI command (`update-codex-models`) and monitor action (`c`) for manual refresh. It builds and validates Codex's model catalog from models the local gateway currently serves, preserves exact IDs, disambiguates repeated display names with the model ID, sorts GPT models first by descending version, excludes embeddings and non-text outputs, and makes no inference requests. `--activate` updates Codex's `model_catalog_json` setting when needed.
- Automatic Codex provider setup when `$CODEX_HOME/config.toml` already exists. Startup updates the `copilot_api` provider and `copilot-api.config.toml` profile with TOML-aware, backed-up edits, without changing the selected provider. `setup-codex` provides explicit setup and `--activate` makes the provider the top-level default; otherwise launch with `codex --profile copilot-api`.
- Experimental Fusion pass-through under `/experimental/fusion/*` for the model catalog, task list/create/detail/events, and environment detail/connect routes. Task creation is an explicit POST and requires `COPILOT_API_KEY`; this undocumented API has unverified task-route authentication and no verified Standard/High/Max effort mapping.

This is the basic Copilot-focused subset currently implemented; it does not provide the original project's complete feature set.

## Build and run

Install a prebuilt Linux x64 binary without compiling it locally:

```fish
set version 0.1.2
set archive copilot-api-rust-v$version-x86_64-unknown-linux-gnu.tar.gz
set base https://github.com/tsoernes/copilot-api-rust/releases/download/v$version
curl -fLO $base/$archive
curl -fLO $base/$archive.sha256
sha256sum -c $archive.sha256
tar -xzf $archive
mkdir -p ~/.local/bin
install -m 755 copilot-api-rust-v$version-x86_64-unknown-linux-gnu/copilot-api-rust ~/.local/bin/copilot-api-rust
```

Available `v0.1.2` archives cover Linux x64/ARM64, Apple Silicon macOS, and
Windows x64. Choose the matching archive from the
[GitHub Releases page](https://github.com/tsoernes/copilot-api-rust/releases/tag/v0.1.2)
and verify its adjacent `.sha256` file.

The crate is published on [crates.io](https://crates.io/crates/copilot-api-rust).
Install a prebuilt binary with `cargo-binstall` (recommended when a matching
release asset is available):

```fish
cargo binstall copilot-api-rust@0.1.2
```

This downloads the matching GitHub Release archive for the current platform;
it does not compile the Rust source. To install or update `cargo-binstall`
itself, follow the [official cargo-binstall installation instructions](https://github.com/cargo-bins/cargo-binstall#installation).
The release assets also include adjacent `.sha256` files for manual verification.
`cargo-binstall` verifies its downloads over HTTPS and provides optional signing
verification, but this project currently publishes no signatures, so use
`--only-signed` only after signing support is added.

To compile from crates.io instead:

```fish
cargo install copilot-api-rust@0.1.2 --locked
```

To build from this repository instead:

```fish
cargo build --locked --release
./target/release/copilot-api-rust auth
./target/release/copilot-api-rust monitor
```

The monitor opens the terminal dashboard with keyboard and mouse support:
click a view, model, request, or session; use the wheel to move selections or
scroll details. It reuses a matching server if one is already running;
otherwise it starts its own. The server listens on
`127.0.0.1:4141` by default. GitHub device sign-in stores credentials
in the user data directory; alternatively set `COPILOT_API_GITHUB_TOKEN`.
An active GitHub Copilot entitlement is required. Protect credentials and
usage data; do not expose the service to an untrusted network.

When a matching server is already running, `monitor` attaches to it instead of
trying to bind a second listener. Quitting an attached dashboard leaves that
server running; a server started by `monitor` itself is stopped when its
dashboard exits. See the [user service setup](RUST_GUIDE.md#systemd-user-service)
to start the API automatically at login.

With the API running, use `./target/release/copilot-api-rust update-codex-models`
to refresh the local Codex catalog from `/models`. Add `--activate` if Codex's
`model_catalog_json` setting does not already point to the generated catalog.
In the monitor, press `c` to refresh and activate it. The refresh validates the
catalog with the installed Codex CLI and does not send prompts; restart an
already-running Codex session to load its new picker list.

Run `./target/release/copilot-api-rust setup-codex` to add or update Codex's
`copilot_api` provider and the `copilot-api` profile. Use
`codex --profile copilot-api` to select it for one session, or add `--activate`
to make it Codex's top-level provider. API startup performs the same setup
automatically when an existing Codex `config.toml` is detected, but never
activates the provider implicitly. Existing files are parsed as TOML and backed
up under the private model-catalog directory before they are replaced.

## Why Rust, and memory use

Rust was chosen partly to reduce runtime overhead and give tighter control of
allocations with a compiled executable. The measured idle comparison above
shows the current result on this host, but remains sensitive to runtime,
package version, workload and operating-system accounting.

Responses are streamed instead of collected into one buffer. Request JSON is
still buffered, parsed, and normalized before forwarding. There is no
gateway-level request-size cap, so Copilot decides whether valid JSON is too
large; a large or concurrent request can still consume substantial local RAM.

For all current usage, quota, catalog, security, and compatibility details, see
the [Rust implementation guide](RUST_GUIDE.md). User requirements and scope
decisions are recorded in [the port specification](docs/RUST_PORT_SPEC.md).
