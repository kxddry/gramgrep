# tdotme 0.1.1

New profiles use `read-only+draft`. An agent can read messages and save a reply in Telegram for you to review. It can also replace or clear an existing draft. Sending, forwarding and other account actions stay disabled.

The installer preserves existing profiles. An explicit `TELEGRAM_EXPOSED_TOOLS=read-only` still disables draft changes. If you omitted the setting or left it blank, the new default applies. Set it explicitly before upgrading if you need strictly read-only tools.

## Install

**macOS and Linux** (arm64 and x86_64, glibc on Linux)

```sh
curl -fsSL https://github.com/kxddry/tdotme/releases/latest/download/install.sh | bash
```

**Windows** (x64 PowerShell)

```powershell
& ([scriptblock]::Create((Invoke-RestMethod https://raw.githubusercontent.com/kxddry/tdotme/main/install.ps1)))
```

The installer checks the binary against `SHA256SUMS` and opens setup on the first interactive install. Have your Telegram [API ID and hash](https://my.telegram.org/apps) ready. Access includes all cloud chats by default. To choose a smaller scope before login, [skip setup and configure the profile](https://github.com/kxddry/tdotme/blob/main/docs/setup.md#choose-what-the-client-can-read).

# tdotme 0.1.0

The first Rust edition of tdotme brings Telegram to AI agents through the Model Context Protocol. The server, account login, local index, HTTP proxy and diagnostics ship in one executable.

## For people upgrading

This starts a new version line. The older Python releases used different session files, database schemas and installation tools. Keep their data separate. Start with a new profile, sign in with `tdotme setup` and reconnect your client. Native releases use tags of the form `tdotme-vX.Y.Z`.

## For agents

- Combine up to eight read steps in one `batch` call. Feed selected fields into later steps, filter rows and bound the response in bytes.
- Search messages and transcripts on disk with SQLite FTS5. Use live Telegram reads to check context or fill gaps in a partially synced mirror.
- Resume events with a boot ID and sequence number. The `service` flag distinguishes events such as pins from conversational messages.
- Inspect documents, image sheets and video frames. History and attachment reads agree on video type and duration even when Telegram also supplies audio metadata.

## For operators

- Version 0.1.0 introduced nine read tools and separate grants for drafts, sending, other changes, webhooks and persistent file transfers.
- Restrict access to chats or forum topics. Restrictions remove SQL and the schema and inbox resources.
- Connect one client over stdio or let multiple trusted clients share one authenticated HTTP process.
- Check files with `tdotme doctor --offline`. Run `tdotme doctor` with the server stopped to check live connectivity. The server validates update positions before use and releases session locks on shutdown.

See https://github.com/kxddry/tdotme for setup, migration and security guidance.
