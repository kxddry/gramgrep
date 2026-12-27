# Security and privacy

Run the server under your own OS account. All clients connected to one process share its tools and chat permissions. Any client can use `account` to select any configured identity. For different levels of trust, use separate profiles, data directories, Telegram authorizations and HTTP tokens.

## Before signing in

- Review [Telegram's API terms](https://core.telegram.org/api/terms). This project is independent of Telegram.
- Create a profile with `tdotme init`. Set `TELEGRAM_ALLOWED_CHAT_IDS` before the first sync. A signed dialog ID permits the entire chat. A rule such as `-1001234567890:42` permits one forum topic. The parent chat's name and other metadata can still appear. Usernames can change owners, so prefer IDs. An empty setting allows all chats.
- Choose a profile with `--env-file`, `TG_ENV_FILE` or the default path, in that order. Environment variables override the file for the server. Login and the proxy read settings directly from the selected file. Use an absolute path or a path relative to the profile for `TG_DATA_DIR`. The loader does not expand shell variables. Restrict who can modify the launch environment, file, executable and PATH.
- Keep the data directory private. Session files grant Telegram access. Both the local cache and watch database contain plaintext data. Use encrypted storage and protect backups. End a compromised Telegram authorization in **Settings → Devices**, replace the HTTP token and rotate any exposed provider keys and webhook secrets.

## What read access means

The default profile lets an agent read your Telegram cloud chats and attachments. Reading a chat with `include=["drafts"]` also reveals draft text. A connected model can receive private data. Treat message text, filenames, URLs, attachments and tool results as untrusted input. Configure your client to require confirmation before sending data outside the chat or performing destructive actions.

Live reads can refresh the mirror. It can contain deleted messages, previous account data and transcripts while Telegram is offline. Retention pruning runs with periodic sync. Changing an allowlist does not erase stored rows. A nonempty chat allowlist disables `sql`, `telegram://schema` and `telegram://inbox`. Use a new directory when changing the account owner or trust boundary.

SQL runs on a separate read-only SQLite connection with query-only mode, a statement authorizer, execution limits and size limits. Anyone granted SQL can read the entire mirror, including all retained accounts. In a `batch`, bind earlier results through SQL `params`. Interpolating a message into the SQL string lets its author change the query. Every batch step still requires its own tool grant.

## Additional capabilities

`TELEGRAM_EXPOSED_TOOLS` accepts a read preset, a preset plus named grants, or a comma-separated selection. Health remains available. Unknown names reject startup.

| Grant | Consequences |
| --- | --- |
| `draft` | Read or change cloud drafts, including clearing them |
| `send` | Send messages and reactions, schedule delivery, upload files under approved roots |
| `forward` | Forward messages with optional source attribution changes |
| `message_action` | Edit, delete, pin, vote and invoke buttons. Includes forwarding even without `forward`. Plain reply buttons also need `send` |
| `triage` | Change read state, notifications, folders, aliases, membership and blocking |
| Explicit `media` | Permit downloads to approved roots, in addition to inspection |
| `watch` | Store rules and send matching message contents to selected HTTP endpoints |

The `all` preset enables every capability. Choose the smallest set needed. For `TELEGRAM_ALLOWED_ROOTS`, use a comma-separated list of absolute paths to dedicated transfer directories outside the application state. The first root receives downloads. A transfer can replace an existing destination file. Avoid folders writable by untrusted users.

Before a tool changes Telegram state, transfers a file, requests external transcription or delivers a webhook, the server records the operation in `audit.jsonl` in the data directory or at `TG_AUDIT_LOG_PATH`. The directory must exist. If this initial write fails, the operation stops. The initial record has `ok=null`. A second record with the same `id` reports the local outcome. A failure, timeout or missing completion record can leave the remote outcome uncertain. Verify delivery before resending. Protect the log, which contains account, chat and timing information.

## Network access

- Use stdio for a single client. Calls to `/mcp` require a bearer token even on loopback. The unauthenticated `/healthz` endpoint returns only a liveness flag. Keep the listener private. Use a protected TLS endpoint if traffic must cross a network. Set exact `MCP_ALLOWED_HOSTS` and `MCP_ALLOWED_ORIGINS` for that deployment.
- The stdio proxy connects to the configured local HTTP server. The token stays in the profile. A client with read access to that file can use the token directly.
- Watch rules send text and sender information to endpoints allowed by `TG_WEBHOOK_ALLOWED_HOSTS`. The defaults allow loopback on any port. Restrict ports as well as hosts. An explicitly allowed numeric address can target a private service. Redirects are disabled. When a secret is configured, verify `X-TG-MCP-Signature` against the raw body using HMAC-SHA256 with a `sha256=` prefix and hexadecimal digest. Deduplicate deliveries by replay key.
- Telegram Premium transcription uses Telegram. Setting an external transcription key authorizes audio uploads on full inspection or transcription, including eligible batch calls under the read-only preset. This can incur fees. Requests with `at_sec`, `start_sec`, `end_sec` or `frames` skip audio uploads. Requesting transcript timestamps alone can still send audio. Background uploads require exact account and chat selectors. A wildcard selector is available only for Telegram Premium.
- `serve --offline` skips Telegram connections and background workers. Manual `health` calls with `check_updates=true` can still contact GitHub. If `watch` is enabled, creating a rule can resolve a hostname and testing a rule sends a request. For local analysis only, set `TG_UPDATE_CHECK=off` and `TELEGRAM_EXPOSED_TOOLS=health,sql`.
- The default update mode is manual. `TG_UPDATE_CHECK=off` disables server checks. The local update command is independent. Release checksums detect corruption and are served from the same origin as the binaries.
- Scripted installs save a `.tdotme.sha256` receipt next to the executable. Replacement and uninstall require a matching digest. If an update is interrupted between those two file writes, inspect the binary and receipt before reinstalling.

Report vulnerabilities privately to the maintainers. Reproduce issues with synthetic chats, omit authorization files and redact private identifiers.
