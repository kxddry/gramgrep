# Server contract

The native executable runs an MCP server over stdio or stateless Streamable HTTP. Both transports use the Rust MCP SDK and the same tool catalog, argument validation and permissions. Diagnostics go to stderr. The client can select an account and request any exposed read directly.

## Discovery

The server advertises the configured subset of 15 tools. Schemas are generated from closed Serde types with Schemars. The same types validate direct calls and resolved batch arguments. The integration suite caps the complete serialized catalog at 18 KiB. Discovery returns private five-minute cache hints. Reconnect after changing the profile or tool prefix.

A tool returns a JSON text block and optionally one or more JPEG blocks. The JSON envelope has `ok`, `meta` and either `data` or `error`. Read `error.code`, `error.message` and any `retry_after_sec` before deciding how to recover. Partial success can include item and account errors. A tool-level deadline applies to the whole call. A timeout is inconclusive for writes.

| Resource | Contents |
| --- | --- |
| `telegram://health` | Account readiness, capabilities, event position, sync and rate state |
| `telegram://changelog` | Release notes embedded in the binary |
| `telegram://schema` | Mirror schema, identity and coverage information. Requires SQL |
| `telegram://inbox` | Local unread conversations. Requires SQL |

## Live Telegram data

The server runs one update listener per available account. On a closed stream or temporary connection failure it marks that account offline and retries after `TELEGRAM_CONNECTION_CHECK_INTERVAL` seconds (default 60), respecting Telegram flood waits. Identity and authorization errors require intervention. A live `doctor` check opens connections without launching sync, speech or webhook workers.

A message is identified by account, signed dialog ID and message ID. The session layer resolves numbers, usernames, links, aliases and `me`. Message-specific operations verify the returned peer and applicable topic. General is topic 1 in a forum. Threads in ordinary groups do not grant forum access.

- `chats` lists dialogs or inspects a chat. Set `archived` to true for the archive or null for both folders. Include topics, administrators, members, drafts, saved sections or full details when needed.
- `messages` reads history, specific IDs, an interval around a message, comments, Saved Messages or a list of chats with incremental offsets. Special modes include pinned messages, scheduled messages, photos, files, voice notes, links and calls.
- `search` defaults to the current account's chats. Use `public_chats` for discovery, or `public_posts` for Telegram's quota-controlled search. Pass `check_only=true` to inspect post search availability. The server does not authorize paid search.
- `people` resolves peers, profiles, contacts, aliases, mutual chats, photos and stories.
- `wait` reads the bounded event history. Use `after_seq=-1` for future events. Keep the returned boot identifier and sequence to continue. Recover from gaps or restarts with a bounded history query.

Use `account="all"` for dialog lists, a single normal chat history, search in your own chats, aliases and draft lists. Inspect `meta.account_errors` for unavailable accounts. Use `meta.next_cursor` with the original arguments for another page. Dialog and search cursors expire after 15 minutes or a restart. Results under a chat restriction can be incomplete when the scan budget runs out.

## Local analysis

Incremental history with `after_id` and no upper bound defaults to ascending order. The server merges account results before applying the overall limit. For a multi-chat history, name each account in its chat entry or use the selected default. The outer `account="all"` mode is reserved for a single ordinary history query.

The mirror stores messages and transcripts separately. FTS5 indexes are maintained by SQLite triggers in the same transaction. Each index joins to its own table by rowid. Join other tables by account and peer. Check `chats.in_dialogs`, `history_complete`, `oldest_synced_date_utc` and `synced_messages_count` before reporting totals. Exclude deleted messages explicitly.

```json
{
  "name": "sql",
  "arguments": {
    "sql": "SELECT m.account,m.chat_id,m.msg_id,m.text FROM messages m JOIN messages_fts f ON m.rowid=f.rowid WHERE messages_fts MATCH ? AND m.is_deleted=0 ORDER BY m.date_utc DESC LIMIT 10",
    "params": ["folder"]
  }
}
```

SQL results contain `columns` and positional `rows`. Use `batch` for one to eight reads. A later step can refer to an earlier result with `$step.field`, iterate a list with `for_each`, filter with `where` or project fields with `select`. Each iteration can read `$item`. Fan-out is capped at 15 items per step. Batch rejects nested batches, waits, mutations and persistent file transfers. Draft lists and media info, sheets and transcription are eligible with the corresponding grants.

```json
{
  "name": "batch",
  "arguments": {
    "steps": [
      {"id":"inbox","tool":"chats","args":{"unread_only":true,"unmuted_only":true,"limit":5},"select":["id","title"]},
      {"id":"recent","tool":"messages","for_each":"$inbox.chats","args":{"chat":"$item.id","limit":3},"select":["id","text"]}
    ]
  }
}
```

Telegram updates feed the mirror, events, optional speech workers and webhooks. Background refresh scans dialogs, topics, drafts, pins and recent history with per-account limits. A partial scan preserves unseen membership. History writes check for intervening edits. Deleted rows retain tombstones. The default retention window is 90 days. Set `TG_MIRROR_SYNC_ENABLED=false` to skip periodic scans and automatic speech recognition. Live updates still run.

## Media

Call `media` with a chat and `msg_id`, or identify a story or profile photo. Use `info` to inspect metadata, `view` for one image, `sheet` for a grid, `inspect` for documents or video, `transcribe` for audio and `download` for a persistent transfer. Multiple targets are accepted for info, sheets and transcription.

Document inspection handles text, Markdown, HTML, PDF, ZIP, DOCX and XLSX. Preview output is bounded and may be truncated. Video inspection returns a JPEG and a frame manifest. Use `start_sec` and `end_sec` to restrict the interval, `frames` for 2–16 uniform samples, or `at_sec` alone for a specific frame. Full inspection may use an external speech provider. Focused visual requests skip audio uploads.

`TELEGRAM_TRANSCRIBE_ON_READ=true` enables Telegram Premium recognition of eligible voice notes while reading history. `TELEGRAM_TRANSCRIBE_OPENAI_API_KEY` enables an external provider for explicit media requests. Timed requests use `TELEGRAM_TRANSCRIBE_TIMED_MODEL` or a compatible ordinary model. Cached speech is keyed by account, chat, message and document identity. `TELEGRAM_TRANSCRIBE_PRIORITY` selects which text to return when both exist.

Background recognition uses `TG_MIRROR_AUTO_STT_PROVIDER` and `TG_MIRROR_AUTO_STT`. Selectors have the form `work:123` or `work:-1001234567890:42`. With provider `telegram`, `work:*` selects the whole account. Only new incoming voice and round video notes are eligible.

## Authorized changes

The MTProto client disables automatic replay after ambiguous I/O errors. File staging and message delivery have separate audit records. A receipt can confirm a message ID without confirming whether it was scheduled. In that case check the warning and the scheduled queue before reporting delivery.

- `draft` supports list, save and clear. `send` accepts text, one file, an album or a reaction. Reply quotes use UTF-16 offsets. Clearing drafts while sending requires draft access. Pending uploads return `sent=false` and an `upload_id`. Resume with the same arguments plus that ID.
- `forward` accepts a source, destination and one or more message IDs. Hiding captions requires hiding the author. Incomplete confirmation returns `SEND_UNCONFIRMED`.
- `message_action` edits, deletes, forwards, pins, unpins, presses buttons and votes. `triage` covers read receipts, manual unread marks, notifications, archiving, membership, blocking, topics, folders and aliases.
- `watch` stores selectors in a separate SQLite database and supports list, create, test and delete. Rules can coalesce bursts, expire or disable themselves after firing. Receivers should deduplicate retries with `X-TG-MCP-Replay-Key`.

Sync saves an update position after processing the entire Telegram batch. If a batch fails, some events can repeat after reconnection. Deduplicate new messages by account, chat and message ID. Replay keys for edits, deletes and reactions include the server boot ID and sequence number.

Read [SECURITY.md](SECURITY.md) for permissions, storage, network access and audit behavior.
