# tdotme 0.1.0

The first native Rust edition combines Telegram login, the MCP server, a local
SQLite mirror with FTS5 search and a stdio proxy for a shared HTTP server.

- New profiles expose nine read tools. Enable writes and file transfers separately.
- Direct calls and resolved batch steps use the same typed arguments. Unknown
  fields and incorrect JSON types fail validation.
- Pass `null` for `archived` in `chats` to include both folders. Omitting the
  field selects the main folder.
- Query the mirror and look up local aliases while Telegram is offline.
