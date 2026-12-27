# tdotme

<!-- mcp-name: io.github.kxddry/tdotme -->

Give an MCP client access to your Telegram conversations. Find the message that changed a decision, read the replies around it and open the attached spec. tdotme connects to personal Telegram accounts over MTProto and keeps a searchable SQLite mirror on your machine.

**One Rust executable. Read-only by default.** The server, login flow, SQLite with FTS5, document previews and HTTP bridge run in the same binary. Video processing and audio extraction use optional FFmpeg tools.

## Start here

Build from this checkout with stable Rust and Cargo.

```sh
cargo install --locked --path .
```

By default, the client can read **all cloud chats** on the connected accounts, including drafts and attachments. Use a fresh profile and data directory. To limit access before signing in, run `tdotme init` and set `TELEGRAM_ALLOWED_CHAT_IDS` in `~/.config/tdotme/.env`. See the [profile reference](.env.example).

1. Create an application at [my.telegram.org/apps](https://my.telegram.org/apps). Keep its API ID and hash private.
2. Run `tdotme setup` and enter the credentials in your terminal. Scan the QR code in Telegram under **Settings → Devices → Link Desktop Device**. For a phone code, run `tdotme setup --phone`. Two-step verification is supported.
3. Choose your client to print a launch configuration. Use `tdotme setup --connect codex` for direct Codex registration, or `tdotme config --client t3` for a T3 Code snippet.
4. Ask the client to call `health`. Check that your account is ready and the listed tools match the permissions you intended.

## Try it

> Did we decide to keep the files when a folder is deleted? Find the reply and compare it with the attached specification.

Each example shows the `params` for one MCP `tools/call` request. Start with a search across your chats.

```json
{"name":"search","arguments":{"query":"folder"}}
```

Use the matching `chat_id` and message `id` to read the conversation around the question.

```json
{"name":"messages","arguments":{"chat":101,"around_id":42,"context_size":2}}
```

Inspect the attachment using the ID of the message that contains it.

```json
{"name":"media","arguments":{"action":"inspect","chat":101,"msg_id":44}}
```

For repeated analysis, [query the local mirror](SPEC.md#local-analysis). Try a two-step search over synthetic data from two accounts with `cargo test --locked --test offline mirror_batch -- --nocapture`. This requires no Telegram account.

## Choose the access level

| Profile setting | Access |
| --- | --- |
| `TELEGRAM_EXPOSED_TOOLS=read-only` | `health`, `chats`, `messages`, `people`, `search`, `media`, `wait`, `sql`, `batch` |
| `TELEGRAM_ALLOWED_CHAT_IDS=-1001234567890:42,123` | One forum topic and one private chat. Removes SQL and the schema and inbox resources. |
| `TELEGRAM_EXPOSED_TOOLS=read-only+draft` | Also list, save and clear drafts. |
| `TELEGRAM_EXPOSED_TOOLS=health,search,messages` | Only these three tools. |
| `TELEGRAM_EXPOSED_TOOLS=read-only+forward` | Also forward existing messages between authorized chats. |
| `TELEGRAM_EXPOSED_TOOLS=read-only+media` | Also save attachments under `TELEGRAM_ALLOWED_ROOTS`. |

Grant `send`, `message_action`, `triage` and `watch` independently. Uploads require `send` and `TELEGRAM_ALLOWED_ROOTS`. The `all` preset includes deletion, account actions, webhooks and file transfers. Review the [security guide](SECURITY.md) before enabling writes or an external transcription provider. Restart the server and reconnect clients after profile changes.

## Run one server or share it

Use `tdotme serve --transport stdio` for a single client. The client starts the executable. For multiple clients sharing a session, start one server and configure each client to run the local proxy.

```sh
tdotme serve --transport http
# In another terminal
tdotme config --client codex --mode proxy
```

HTTP defaults to `127.0.0.1:8765/mcp`. The setup wizard generates a bearer token in the profile. The proxy reads that file and connects only to its loopback endpoint. `tdotme stop` requests shutdown of the standalone HTTP server for the selected data directory.

Use `tdotme auth --account work` for another Telegram account. Use `--env-file PATH` to select a separate profile. `tdotme doctor --offline` checks the local profile, session files and stores. `tdotme serve --offline` skips Telegram connections and background workers. You can still query the mirror. [Manual network requests](SECURITY.md#network-access) remain possible.

Set `TG_DEFAULT_ACCOUNT` explicitly when you use several identities. Otherwise the server prefers `personal`, then `default`, then the alphabetically first label. `people(action="aliases")` reads local aliases even while the account is offline.

## Distribution

The [release workflow](.github/workflows/ci.yml) builds standalone binaries for macOS and Linux on arm64 and x86_64, plus Windows x86_64. The [Bash](install.sh) and [PowerShell](install.ps1) installers require a published native release and verify SHA-256 checksums.

`tdotme update --changelog` reads bundled notes. `tdotme update` checks GitHub. Stop running instances before using `tdotme update --apply` on a standalone installation. For a Cargo-managed installation use `cargo install --locked --path . --force` from the updated source.

For a container build, run `docker build -t tdotme .`. Add `--build-arg WITH_FFMPEG=true` to include video processing. The image runs as UID 10001. Mount a private writable volume at `/data` and a read-only profile at `/home/tdotme/.config/tdotme/.env`. For HTTP, set a bearer token in the profile, pass `serve --transport http --host 0.0.0.0` inside the container and publish the port only on the host's loopback interface with `-p 127.0.0.1:8765:8765`.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --release --locked
shellcheck install.sh
```

The test suite uses synthetic Telegram records, temporary databases, generated media, loopback HTTP and a child process speaking MCP. Run `cargo test --locked --test examples` to check the JSON examples offline. Install `ffmpeg` and `ffprobe` to exercise the media integration tests.

[Tool examples and architecture](SPEC.md) · [Security](SECURITY.md) · [Release notes](CHANGELOG.md) · [MIT](LICENSE)
