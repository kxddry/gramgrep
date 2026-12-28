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

- New profiles expose nine read tools. Enable drafts, sending, other changes, webhooks and persistent file transfers separately.
- Restrict access to chats or forum topics. Restrictions remove SQL and the schema and inbox resources.
- Connect one client over stdio or let multiple trusted clients share one authenticated HTTP process.
- Check files with `tdotme doctor --offline`. Run `tdotme doctor` with the server stopped to check live connectivity. The server validates update positions before use and releases session locks on shutdown.

See https://github.com/kxddry/tdotme for setup, migration and security guidance.
