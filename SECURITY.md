# Security and privacy

Run the server under your own OS account. Anyone who controls a connected client can call every tool exposed to that client. One process has one policy for all its accounts. For different levels of trust, use separate profiles, data directories, Telegram authorizations and HTTP tokens.

## Before signing in

- Review [Telegram's API terms](https://core.telegram.org/api/terms). This project is independent of Telegram.
- Create a profile with `tdotme init`. Put chat restrictions in the profile before the first sync. A numeric rule such as `-1001234567890:42` permits one topic. Use the signed Telegram dialog ID and a positive topic number. An unrestricted chat rule includes the entire chat. Usernames can change owners, so prefer IDs.
- The server reads process configuration over the profile selected by `--env-file`, `TG_ENV_FILE` or the default path. The login wizard and HTTP proxy read the selected file directly. Profile values are literal. Use an absolute path or a path relative to the profile for `TG_DATA_DIR`. The loader does not expand shell variables. Restrict who can modify the launch environment, file, executable and PATH.
- Keep the data directory private. Session files grant Telegram access. Both the local cache and watch database contain plaintext data. Use encrypted storage and protect backups. End a compromised Telegram authorization in **Settings → Devices**, replace the HTTP token and rotate any exposed provider keys and webhook secrets.

## What read access means

The default profile lets an agent read your Telegram cloud chats and attachments. This includes draft text via `chats(include=["drafts"])`. A connected model can receive private data. Treat messages, filenames, URLs, OCR, file contents and tool results as untrusted input. Configure your client to require confirmation before sending data outside the chat or performing destructive actions.

Live reads can refresh the mirror. It can contain deleted messages, previous account data and transcripts while Telegram is offline. Retention pruning runs with periodic sync. Changing an allowlist does not erase stored rows. A nonempty chat allowlist disables `sql`, `telegram://schema` and `telegram://inbox`. Use a new directory when changing the account owner or trust boundary.

SQL runs on a separate read-only SQLite connection with query-only mode, a statement authorizer, VM progress interruption and size limits. Use bound parameters for untrusted text. Anyone granted SQL can read the entire mirror, including all retained accounts.

## Additional capabilities

`TELEGRAM_EXPOSED_TOOLS` accepts a read preset, a preset plus named grants, or a comma-separated selection. Health remains available. Unknown names reject startup.

| Grant | Consequences |
| --- | --- |
| `draft` | Read or change cloud drafts, including clearing them |
| `send` | Send messages and reactions, schedule delivery, upload files under approved roots |
| `forward` | Forward messages with optional source attribution changes |
| `message_action` | Edit, delete, pin, forward, vote and invoke buttons. Plain reply buttons also need send access |
| `triage` | Change read state, notifications, folders, aliases, membership and blocking |
| Explicit `media` | Permit downloads to approved roots, in addition to inspection |
| `watch` | Store rules and send matching message contents to selected HTTP endpoints |

The `all` preset enables every capability. Choose the smallest set needed. Keep `TELEGRAM_ALLOWED_ROOTS` limited to dedicated transfer directories outside the application state. The first root receives downloads. A transfer can replace an existing destination file. Avoid folders writable by untrusted users.

The server writes a pre-dispatch record to `audit.jsonl` in the data directory or the configured `TG_AUDIT_LOG_PATH`. The directory must exist. Failed preflight writes stop dispatch. Records identify the operation, account, chat and time. A missing completion record or a timeout leaves the remote outcome uncertain. Verify delivery before resending. The log contains sensitive metadata.

## Network access

- Use stdio for a single client. The HTTP transport requires a bearer token even on loopback. Keep the listener private. Use a protected TLS endpoint if traffic must cross a network. Set exact `MCP_ALLOWED_HOSTS` and `MCP_ALLOWED_ORIGINS` for that deployment. The process liveness endpoint exposes no account data.
- The stdio proxy connects to the configured local HTTP server. The token stays in the profile. A client with read access to that file can use the token directly.
- Watch rules send text and sender information to endpoints allowed by `TG_WEBHOOK_ALLOWED_HOSTS`. Default destinations are local. Restrict ports as well as hosts. An explicitly allowed numeric address can target a private service. Redirects are disabled. Verify the signature against the raw body when a secret is configured. Deduplicate deliveries by replay key.
- Telegram Premium transcription uses Telegram. Setting an external transcription key authorizes audio uploads on full inspection or transcription, including eligible batch calls. This can incur fees. Timed visual inspection skips audio uploads. Background uploads require exact account and chat selectors. A wildcard selector is available only for Telegram Premium.
- The default update mode is manual. `health(check_updates=true)` can contact GitHub. Set `TG_UPDATE_CHECK=off` to disable server checks. The local update command is independent. Release checksums detect corruption and are served from the same origin as the binaries.
- Scripted installs save a `.tdotme.sha256` receipt next to the executable. Replacement and uninstall require a matching digest. If an update is interrupted between those two file writes, inspect the binary and receipt before reinstalling.

Report vulnerabilities privately through the repository's security reporting channel. Reproduce issues with synthetic chats, omit authorization files and redact private identifiers.
