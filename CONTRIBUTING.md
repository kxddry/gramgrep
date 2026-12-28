# Contributing to tdotme

For a bug report, include the output of `tdotme --version`, your OS, the transport, the tool name and a minimal request using invented data. Include the error code. Remove account names, identifiers, private links, message text, file paths and credentials. Follow [security reporting](SECURITY.md#incident-response) for sensitive issues.

## Run locally

Use stable Rust with Cargo, rustfmt and Clippy. For `--features local-asr`, add CMake and a C++ toolchain. Install ShellCheck for the Bash installer and both `ffmpeg` and `ffprobe` for media tests. Run these commands from a checkout.

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --release --locked
shellcheck install.sh
```

The tests use temporary profiles, synthetic Telegram records, generated media and loopback HTTP. They run without a Telegram login. A quick first run is `cargo test --locked --test examples`. The [benchmark](benchmarks/README.md) runs the release executable over stdio against a disposable SQLite mirror.

For an opt-in test with real weights and generated Ogg/Opus audio, see [voice checks](docs/voice.md#test-a-build).

## Find the right module

| Change | Start here | Check |
| --- | --- | --- |
| Tool arguments and permissions | [Catalog](src/catalog.rs), [configuration](src/config.rs), [dispatch](src/lib.rs) | The schema, direct calls and resolved batch arguments agree. |
| Agent response size | [Batch](src/batch.rs), [projection](src/batch/projection.rs) | Errors and continuation information survive filtering. |
| Telegram connections | [Sessions](src/session.rs), [runtime](src/runtime.rs) | A failure in one account leaves the others usable. |
| Message and media identity | [Records](src/record.rs), [mirror](src/mirror.rs), [speech](src/speech.rs) | A deleted or replaced recording cannot reuse an old transcript. |
| Live events | [Sync](src/sync.rs), [events](src/events.rs), [webhooks](src/watch.rs) | Edits, service messages and reconnects preserve their meaning. |
| Client integration | [CLI](src/cli/mod.rs), [transport](src/transport.rs) | A real client can initialize, discover and call the tool. |

## Keep the agent contract small

Prefer adding a typed option to an existing tool when it expresses the same operation. Give it a focused description and test invalid arguments before they can trigger a network request. Keep read permissions separate from mutations and check every account, chat and topic a call touches.

- Exercise the change through [offline tests](tests/offline.rs) or the [MCP process tests](tests/process.rs). Changed behavior should have a regression test that fails on the previous code.
- Update the [contract](SPEC.md), [profile template](.env.example) and [security guide](SECURITY.md) when behavior or defaults change. Fenced JSON examples in the README, specification and agent guide are executable test inputs.
- For performance claims, include the workload, build profile, host, timing boundary and returned data. Compare equivalent results and state what each projection omits.
- Keep generated data, credentials, personal transcripts and test logs out of commits.

## Distribution

[CI](.github/workflows/ci.yml) checks formatting, Clippy, tests and installer fixtures. The native matrix covers Linux and macOS on x86_64 and arm64 plus Windows x86_64. Update the version in the Cargo manifest, lockfile and [MCP metadata](server.json) together. The executable embeds [CHANGELOG.md](CHANGELOG.md).

A push to `main` runs checks. A matching `tdotme-vX.Y.Z` release tag additionally builds assets, generates `SHA256SUMS` and publishes a GitHub release after the required jobs pass.
