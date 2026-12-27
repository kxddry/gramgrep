# tdotme

<!-- mcp-name: io.github.kxddry/tdotme -->

Give an MCP client access to your Telegram conversations. Find the message that changed a decision, read the replies around it and open the attached spec. tdotme connects to personal Telegram accounts over MTProto and keeps a searchable SQLite mirror on your machine.

**One Rust executable. Read-only by default.** The server, login flow, SQLite with FTS5, document previews and HTTP bridge run in the same binary. Video processing and audio extraction use optional FFmpeg tools.

## Start here

Build with stable Rust and Cargo. From this checkout run these commands.

```sh
cargo install --locked --path .
tdotme setup
```

1. Create an application at [my.telegram.org/apps](https://my.telegram.org/apps). Keep its API ID and hash private.
2. Enter the credentials in your terminal. Scan the QR code in Telegram under **Settings → Devices → Link Desktop Device**. For a phone code, run `tdotme setup --phone`. Two-step verification is supported.
3. Choose your client to print a launch configuration. Use `tdotme setup --connect codex` for direct Codex registration, or `tdotme config --client t3` for a T3 Code snippet.
4. Ask the client to call `health`. Check that your account is ready and the listed tools match the permissions you intended.

By default, the client can read **all cloud chats** on the connected accounts. To restrict access before login, run `tdotme init`, edit `~/.config/tdotme/.env` and run `tdotme setup`. The [profile reference](.env.example) lists settings. Use a fresh profile and data directory for this Rust server. Sign in once per account. Existing clients, sessions and indexes are left in place.

## Try it

> Did we decide to keep the files when a folder is deleted? Find the reply and compare it with the attached specification.

A client can search for the question, read nearby replies and open the document. Substitute the IDs returned by Telegram.

```json
[
  {"name":"search","arguments":{"query":"folder"}},
  {"name":"messages","arguments":{"chat":101,"around_id":42,"context_size":2}},
  {"name":"media","arguments":{"action":"inspect","chat":101,"msg_id":44}}
]
```

For repeated analysis, use `sql` over the mirror. To try a two-step search with synthetic data from two accounts, run `cargo test --locked --test offline mirror_batch -- --nocapture`. This requires no Telegram account.

## Choose the access level

| Profile setting | Access |
| --- | --- |
| `TELEGRAM_EXPOSED_TOOLS=read-only` | `health`, `chats`, `messages`, `people`, `search`, `media`, `wait`, `sql`, `batch` |
| `TELEGRAM_ALLOWED_CHAT_IDS=-1001234567890:42,123` | One forum topic and one private chat. Removes SQL and the schema and inbox resources. |
| `TELEGRAM_EXPOSED_TOOLS=read-only+draft` | Also list, save and clear drafts. |
| `TELEGRAM_EXPOSED_TOOLS=health,search,messages` | Only these three tools. |
| `TELEGRAM_EXPOSED_TOOLS=read-only+forward` | Also forward existing messages between authorized chats. |

Grant `send`, `message_action`, `triage` and `watch` independently. `all` includes deletion, account actions, webhooks and persistent file transfers. File transfers also need `TELEGRAM_ALLOWED_ROOTS`. Review the [security guide](SECURITY.md) before enabling writes or an external transcription provider. Reconnect after configuration changes.

## Run one server or share it

Use `tdotme serve --transport stdio` for a single client. The client starts the executable. For multiple clients sharing a session, start one server and configure each client to run the local proxy.

```sh
tdotme serve --transport http
# In another terminal
tdotme config --client codex --mode proxy
```

HTTP defaults to `127.0.0.1:8765/mcp`. The setup wizard generates a bearer token in the profile. The proxy reads that file and connects only to its loopback endpoint. `tdotme stop` requests shutdown of the standalone HTTP server for the selected data directory.

Use `tdotme auth --account work` for another Telegram account. Use `--env-file PATH` to select a separate profile. `tdotme doctor --offline` checks the local profile, session files and stores. `tdotme serve --offline` skips Telegram connections and background workers. Local tools still work.

Set `TG_DEFAULT_ACCOUNT` explicitly when you use several identities. Otherwise the server prefers `personal`, then `default`, then the alphabetically first label. `people(action="aliases")` reads local aliases even while the account is offline.

## Distribution

The [release workflow](.github/workflows/ci.yml) builds standalone binaries for macOS and Linux on arm64 and x86_64, plus Windows x86_64. The [Bash](install.sh) and [PowerShell](install.ps1) installers expect published release artifacts and verify SHA-256 checksums. Until the first native release is published, build from source.

`tdotme update --changelog` reads bundled notes. `tdotme update` checks GitHub. Stop running instances before using `tdotme update --apply` on a standalone installation. For a Cargo-managed installation use `cargo install --locked --path . --force` from the updated source.

For a container build, run `docker build -t tdotme .`. Add `--build-arg WITH_FFMPEG=true` to include video processing. The image runs as UID 10001 and uses `/data` for persistent state. Mount a private writable volume and a separate read-only profile with `TG_DATA_DIR=/data`. Publish HTTP only to loopback and set a token.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --release --locked
shellcheck install.sh
```

The test suite uses constructed Telegram records, temporary databases, generated media, loopback HTTP and an actual child process speaking MCP. Install `ffmpeg` and `ffprobe` to exercise the media integration tests.

[Tool examples and architecture](SPEC.md) · [Security](SECURITY.md) · [Release notes](CHANGELOG.md) · [MIT](LICENSE)
