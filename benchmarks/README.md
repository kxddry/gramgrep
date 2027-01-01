# Warm mirror reads over MCP

An agent looking up references can request just `chat_id` and `msg_id`, then fetch the conversations it needs. For the same 20 matches in a 100,000-message mirror, selecting only those IDs reduced the response text by **83.5%**. Any follow-up reads cost extra.

| Columns returned by `sql` | Median round trip | p95 | Median response text |
| --- | ---: | ---: | ---: |
| Chat ID, message ID, sender name, message text | 0.848 ms | 0.883 ms | 3,487 bytes |
| Chat ID, message ID | 0.803 ms | 0.818 ms | 577 bytes |

This run used tdotme 0.1.0 built with Rust 1.100.1 on macOS 27.3 (Apple M6, 12 cores, 16 GiB RAM). The stripped arm64 release executable was 29,629,456 bytes (28.3 MiB). Timings vary with machine load and cache state. Response savings depend on message length.

## Reproduce

Run from the repository root with the default Cargo target directory. The commands below use the local Cargo cache. For a fresh checkout with missing dependencies, use `--locked` in place of `--frozen` to let Cargo download them.

```sh
cargo build --frozen --release --bin tdotme --example mirror_bench
wc -c < target/release/tdotme
target/release/examples/mirror_bench target/release/tdotme
```

The [Rust example](../examples/mirror_bench.rs) creates a temporary profile and on-disk mirror. It launches `tdotme serve --offline --transport stdio` with an empty environment and update checks disabled. It needs no Telegram account or credentials.

## Memory and tool discovery

On the same machine, a separate release process used **15,408 KiB of resident memory** after initialization. This is a startup baseline. Connected accounts, sync, SQLite caches and media processing can raise memory use substantially.

To repeat the observation, start `tdotme serve --offline --transport stdio` with a fresh empty data directory and `TG_UPDATE_CHECK=off`. Have a stdio client initialize MCP and call `health` once. With the connection open, run `ps -p <server-pid> -o rss=` one second after the response. The measurement covers only the server process.

The 0.3.0 catalog of 15 tools serialized to **16,168 bytes** of compact JSON without a tool prefix. Run `cargo test --locked --test offline tool_contracts -- --nocapture` to measure it. This counts the tool array, including descriptions and input schemas. A client can add its own formatting and instructions.

## What the numbers cover

- **Workload.** One synthetic account has 100 chats with 1,000 messages each. Every hundredth message contains `rollout`. Both queries match that term via FTS5, join to `messages`, exclude deleted rows and take the 20 highest message IDs. The client checks every returned ID pair and rejects truncated results.
- **Sampling.** One client sends one request at a time to the same server. For each column selection in table order, it discards 25 warm-up calls and measures 501 calls. The p95 uses the nearest rank.
- **Timing.** The timer surrounds the Rust MCP client's `call_tool` call. It includes JSON-RPC encoding and decoding, both stdio transfers, server dispatch and SQLite work. It excludes fixture creation, indexing, process startup, the MCP handshake and client-side checks. This measures local `sql` calls only. Live Telegram search, sync and model inference are outside the benchmark.
- **Size.** The client counts UTF-8 bytes in the MCP text block, including the JSON result and metadata. Wire framing and escaping by the outer JSON-RPC layer are excluded. Token counts depend on the model.
