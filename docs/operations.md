# Running tdotme

One server process owns the Telegram sessions in a data directory. Pick a transport based on how many clients need that same set of accounts. [Set up the profile](setup.md) first.

| Use case | Server | Client |
| --- | --- | --- |
| One local client | The client starts `tdotme serve --transport stdio` | `tdotme config --client claude-desktop` or another [client format](setup.md#connect-one-client-over-stdio) |
| Several trusted local clients | `tdotme serve --transport http` | Direct Streamable HTTP, or `tdotme proxy` for stdio clients |
| Analysis from a local snapshot | `tdotme serve --offline --transport stdio` | Use `sql` against an existing mirror |

## Share an HTTP process

Close any stdio server using the profile before starting HTTP. `tdotme init` and first-time setup generate a random bearer token. A hand-written profile needs its own `TELEGRAM_MCP_HTTP_TOKEN`.

```sh
tdotme serve --transport http
```

Connect an HTTP client to `http://127.0.0.1:8765/mcp` with an `Authorization: Bearer <token>` header using its secret store. For a stdio client, open a second terminal and generate a proxy configuration.

```sh
tdotme config --client claude-desktop --mode proxy
tdotme config --client codex --mode proxy
```

The proxy reads its destination and token from the selected profile and only connects to loopback. Keep `MCP_HOST`, `MCP_PORT` and the token in that profile consistent with the server. Passing `--port` to the server alone leaves the proxy on its configured port.

| Check | What success proves |
| --- | --- |
| `curl -fsS http://127.0.0.1:8765/healthz` | The HTTP listener responds |
| MCP `health` | The token works and the server reports its accounts and grants |
| `data.accounts[].ready` | The individual account connected to Telegram |
| A small `messages` call with `chat="me"` and `limit=1` | The selected account can read Saved Messages |

A running process can have an offline account. Check each label. For a protected remote deployment, configure TLS and exact host and origin rules as described in [network access](../SECURITY.md#network-access). All clients share the same accounts and grants.

Run `tdotme stop` with the same profile to request shutdown of a standalone HTTP server. If a service manager automatically restarts the server, stop it through that manager. Reconnect clients after restarting.

## Local analysis

For a dedicated mirror reader, point `TG_DATA_DIR` at a private, consistent copy of the native data directory. Use a separate profile with these settings.

```dotenv
TG_UPDATE_CHECK=off
TELEGRAM_EXPOSED_TOOLS=health,sql
```

Launch `tdotme serve --offline --transport stdio --env-file /absolute/path/to/reader.env`. This skips Telegram and background workers. SQL can read every account present in the mirror. Set access boundaries before copying any data. [Check coverage](../SPEC.md#local-analysis) before interpreting missing rows.

## Docker

Build from a checkout. The default image supports OpenAI-compatible speech and Telegram Premium. Add `--build-arg WITH_FFMPEG=true` for video processing and audio extraction. To include [local speech](voice.md) and FFmpeg, build with `--build-arg WITH_LOCAL_ASR=true`. With that image and the same private volume, explicitly install and select a model using `setup --local-model parakeet_ultra --languages ru,en --env-file /data/tdotme.env`.

```sh
docker build -t tdotme .
docker volume create tdotme-private
docker run --rm -it -v tdotme-private:/data tdotme auth --env-file /data/tdotme.env
```

This creates a profile and signs in **with access to all cloud chats**. For a restricted profile, run `init` in place of `auth` first, set the chat allowlist in the private volume, then run `auth`. Use a private terminal for the QR code. Keep the volume across container upgrades.

```sh
docker run --rm --name tdotme \
  -v tdotme-private:/data \
  -e TG_DATA_DIR=/data/data \
  -p 127.0.0.1:8765:8765 \
  tdotme serve --env-file /data/tdotme.env --transport http --host 0.0.0.0
```

The image runs as UID 10001. In this example the profile lives at `/data/tdotme.env` and its relative `./data` setting puts sessions at `/data/data/sessions`. The environment override keeps the server on the same path as sign-in. The container listens on its internal network interface. Only the host's loopback port is published. Use a private Docker network and keep the bearer token in the client's secret store.

## Backup and recovery

1. Stop the process that owns the sessions. Confirm it has exited.
2. Save the private profile, the entire data directory, and any separate audit log or transfer directories you need. Include SQLite sidecar files. Encrypt backups and restrict access to the owner.
3. Restore the files together under a single account. Keep session directories private and session files at mode `0600` on Unix.
4. Run `tdotme doctor --offline` to check files. With other instances stopped, `tdotme doctor` also tests live connections. Review grants and webhook rules before reopening client access.

Never run a restored copy and its original against Telegram simultaneously. For independent instances, authorize separate sessions.

## Update or uninstall

`tdotme update --changelog` reads bundled notes. `tdotme update` checks GitHub for stable `tdotme-vX.Y.Z` releases. For other platforms, use the [source installation](setup.md#install-from-a-checkout).

- **Cargo.** Stop the server, then run `cargo install --locked --force --git https://github.com/kxddry/tdotme.git tdotme`. Use `cargo uninstall tdotme` to remove it.
- **Standalone.** The [Bash](../install.sh) and [PowerShell](../install.ps1) installers download a platform binary and verify its SHA-256 digest. `TDOTME_VERSION=X.Y.Z` pins a version. Run `tdotme update --apply` after stopping any running instances. Use `bash install.sh --uninstall` or `.\install.ps1 -Uninstall` from a checkout or release with the same `TDOTME_BIN_DIR`. The scripts check the adjacent installation receipt before replacement or removal. The Bash installer and updater preserve the local speech variant. To switch back, choose another provider first, uninstall and reinstall the standard binary.
- **Docker.** Rebuild the image, stop the old container and start the new image with the same private volume.

Before removing the executable, disconnect any registered client. `tdotme setup --disconnect codex` removes an unchanged Codex entry created by setup. Remove manually added entries in their clients. Uninstalling the binary leaves your profile, sessions and cached data in place. To retire an account, revoke its authorization in **Telegram → Settings → Devices**.
