# Server contract

tdotme serves MCP over stdio or stateless Streamable HTTP. Both transports use the Rust MCP SDK and the same tools, validation and permissions. Diagnostics go to stderr.

## Discovery

Use `tools/list` to discover the enabled subset of 15 tools and their input schemas. Tool names include any configured `TG_TOOL_PREFIX`. Discovery returns private five-minute cache hints. Restart the server and reconnect clients after changing the profile.

The JSON examples show the `params` for MCP `tools/call` with no prefix. Send `arguments` as an object. The same Rust types define the schemas and parse direct calls and resolved batch arguments. Unknown fields and type mismatches fail validation. Use JSON booleans and string enum values such as `"my_chats"`. Keep `ids` and `include` as arrays even for a single value.

A tool returns a JSON text block followed by any JPEG blocks. The JSON envelope has `ok`, `meta` and either `data` or `error`. Check `error.code`, `error.message` and any `error.retry_after_sec` before retrying. Partial success can include item and account errors. The deadline covers the whole call and defaults to 55 seconds. A timeout leaves the outcome of a write uncertain.

| Resource | Contents |
| --- | --- |
| `telegram://health` | Account readiness, capabilities, event position, sync and rate state |
| `telegram://changelog` | Release notes embedded in the binary |
| `telegram://schema` | Mirror schema, identity and coverage information. Requires SQL |
| `telegram://inbox` | Local unread conversations. Requires SQL |

## Live Telegram data

Read each account's `label` and `ready` from `health.data.accounts`. Pass the label as `account` in tool calls. Start a listener with `health.data.boot_id` and `health.data.last_seq` to include events that arrive while the client finishes setup.

For new messages and edits, `wait` events and messages in `watch` webhooks include a boolean `service`. A value of `true` identifies a Telegram service notification such as a pinned message. Clients can skip these notifications without inspecting message text.

The server runs one update listener per available account. On a closed stream or temporary connection failure it marks that account offline and retries after `TELEGRAM_CONNECTION_CHECK_INTERVAL` seconds (default 60), respecting Telegram flood waits. Identity and authorization errors require intervention. A live `doctor` check opens connections without launching sync, speech or webhook workers.

Identify a message by account label, signed dialog ID and message ID. Peer fields such as `chat` take a signed 64-bit dialog ID or a string. Strings can be usernames, Telegram links, phone numbers starting with `+`, local aliases or `"me"`. Message, topic and story IDs are positive signed 32-bit integers. General is topic 1 in a forum. Threads in ordinary groups do not grant forum access.

- `chats` lists dialogs or inspects a chat. For lists, omitting `archived` or passing `false` selects the main folder. Pass `true` for the archive or explicit JSON `null` for both. When inspecting one chat, use `include` for topics, administrators, members, drafts, saved sections or full details.
- `messages` reads history, specific IDs, an interval around a message, comments, Saved Messages or a list of chats with incremental offsets. Special modes include pinned messages, scheduled messages, photos, files, voice notes, links and calls.
- `search` defaults to the current account's chats. Use `public_chats` for discovery, or `public_posts` for Telegram's quota-controlled search. Pass `check_only=true` to inspect post search availability. The server does not authorize paid search.
- `people` resolves peers, profiles, contacts, aliases, mutual chats, photos and stories.
- `wait` reads a buffer of 2,000 events. It defaults to future messages across accounts (`after_seq=-1`, `kinds=["new"]`). A chat name narrows the search to the selected or default account. To resume, pass `data.boot_id` as `boot_id` and `data.last_seq` as `after_seq`. If `data.gap` or `data.reset` is true, use a bounded history query to recover missing messages.

Use `account="all"` for dialog lists, a single normal chat history, search in your own chats, aliases and draft lists. Inspect `meta.account_errors` for unavailable accounts. Use `meta.next_cursor` with the original arguments for another page. Dialog and search cursors expire after 15 minutes or a restart. Results under a chat restriction can be incomplete when the scan budget runs out.

### Incremental history

Use `after_id` and `before_id` as exclusive bounds. With only a lower bound, messages default to ascending order. Date filters `from_date` and `to_date` accept `YYYY-MM-DD` or ISO 8601 timestamps. Dates without a time zone use UTC. For `account="all"`, the server merges results before applying the overall limit.

For several chats, pass `chats` to `messages`. The server processes the first 20 entries. Ordinary scans return up to 30 messages per chat and `ids` lookups use the first 30 IDs. With `around_id`, `context_size` sets the number of messages on each side of the selected message (default 5, maximum 50). This allows up to 101 messages per chat even in a multi-chat request.

Each entry is a peer or an object with exactly one of `chat`, `chat_id` or `id`. Omit `account`, `topic_id` or `after_id` to inherit the outer value. Pass `null` to clear an inherited topic or lower bound. An explicit `account` must be a single account label. Multi-chat reads reject `account="all"`.

Use `after_map` to supply missing lower bounds. It maps chat identifiers such as `"work:101"` to nonnegative integer offsets. If you omit `chats`, the keys select the chats. Check `data.errors` and `meta.truncated` before advancing your offsets.

## Local analysis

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

Send one read-only `SELECT` or `WITH` statement. Bind `params` as an array for positional parameters or an object for named parameters. Values can be strings, numbers, booleans or `null`. Integers must fit in a signed 64-bit value. SQL results contain `columns` and positional `rows`. The default limits are 200 rows and 65,536 bytes. Check `meta.truncated` before using the results.

## Batch reads

`batch` runs one to eight steps in order. Each step needs a unique `id` and an enabled `tool`. Use 1 to 64 ASCII letters, digits or underscores for the ID. The names `item` and `index` are reserved. Pass tool arguments in `args`. Nested batches, waits, mutations and persistent file transfers are forbidden.

Use `chats`, `messages`, `people`, `search` and `sql` with their usual arguments. A `health` step takes no arguments. For `draft`, use `list` with optional `account` and `chat`. For `media`, use `info`, `sheet` or `transcribe` with target and pagination fields. Omit `action` for the default (`list` or `info`). An explicit `null` action is invalid in a batch. Transcription can send audio to the configured provider.

A reference such as `$step.field` reads the step's `data` and preserves its JSON type. A missing field resolves to `null`. Each call allows up to 4 MiB of substitutions. Use `select` to keep fields and `where` to filter object rows. Filter positional SQL rows in the query itself. With `for_each`, `$item` is the current element and `$index` is its zero-based index. The step's `limit` ranges from 1 to 15 items and defaults to 15.

This example reads the latest mirrored messages for up to five local aliases, even while Telegram is offline.

```json
{
  "name": "batch",
  "arguments": {
    "steps": [
      {
        "id": "peers",
        "tool": "people",
        "args": {"action":"aliases","account":"all","limit":5},
        "select": ["account","user_id","alias"]
      },
      {
        "id": "recent",
        "tool": "sql",
        "for_each": "$peers.aliases",
        "args": {
          "sql": "SELECT msg_id,text FROM messages WHERE account=? AND chat_id=? AND is_deleted=0 ORDER BY msg_id DESC LIMIT 3",
          "params": ["$item.account","$item.user_id"]
        }
      }
    ]
  }
}
```

Read `data.results` by step ID. For ordinary tool errors, `continue_on_error` defaults to `true` with `for_each` and `false` otherwise. Check `data.errors` for failed iterations and `meta.stopped_reason` for time or rate limits.

`max_bytes` controls the JSON response budget. It defaults to 96,000 bytes, with a minimum of 4,096 and a maximum of 200,000. Up to two JPEGs can follow the JSON block. Check `meta.truncated` for omitted results or images.

## Mirror updates

Telegram updates feed the mirror, events, optional speech workers and webhooks. Background refresh scans dialogs, topics, drafts, pins and recent history with per-account limits. A partial scan preserves unseen membership. History writes check for intervening edits. Deleted rows retain tombstones. The default retention window is 90 days. To skip periodic scans, clear `TG_MIRROR_AUTO_STT` and set `TG_MIRROR_SYNC_ENABLED=false`. Live updates still run.

## Media

Call `media` with a chat and one of `msg_id`, `story_id` or a zero-based `profile_photo_index`. Use `info` (default) for metadata, `view` for one image, `sheet` for a grid, `inspect` for documents or video, `transcribe` for audio and `download` for a persistent transfer.

For several items, pass `msg_ids`, `story_ids` or `targets`. Each target object selects one item and can specify `account`, `chat` and, for messages, `topic_id`. Lists accept up to 30 items for `info`, 16 for `sheet` and 10 for `transcribe`.

Document inspection handles text, Markdown, HTML, PDF, ZIP, DOCX and XLSX. Preview output is bounded and may be truncated. Video inspection returns a JPEG and a frame manifest. Use `start_sec` and `end_sec` to restrict the interval, `frames` for 2 to 16 uniform samples, or `at_sec` alone for a specific frame. Full inspection may use an external speech provider. Focused visual requests skip audio uploads.

`TELEGRAM_TRANSCRIBE_ON_READ=true` enables Telegram Premium recognition of eligible voice notes while reading history. `TELEGRAM_TRANSCRIBE_OPENAI_API_KEY` enables an external provider for explicit media requests. Timed requests use `TELEGRAM_TRANSCRIBE_TIMED_MODEL` or a compatible ordinary model. Cached speech is keyed by account, chat, message and document identity. `TELEGRAM_TRANSCRIBE_PRIORITY` selects which text to return when both exist.

Background recognition uses `TG_MIRROR_AUTO_STT_PROVIDER` and `TG_MIRROR_AUTO_STT`. Selectors have the form `work:123` or `work:-1001234567890:42`. With provider `telegram`, `work:*` selects the whole account. Only new incoming voice and round video notes are eligible.

## Authorized changes

The MTProto client disables automatic replay after ambiguous I/O errors. File staging and message delivery have separate audit records. A receipt can confirm a message ID without confirming whether it was scheduled. In that case check the warning and the scheduled queue before reporting delivery.

- `draft` supports `list`, `save` and `clear`. Clearing a draft while sending also requires this grant.
- `send` accepts text, one `file_path` or an album of 2 to 10 `file_paths`. Reply quotes use UTF-16 offsets. Pending uploads return `sent=false` and an `upload_id`. Repeat the same arguments plus that ID within five minutes on the same server. To react, supply `msg_id` and a `reaction` string or array of strings.
- `forward` takes `chat`, `to_chat` and either `msg_id` or up to 100 distinct `msg_ids`. Hiding captions requires hiding the author. Incomplete confirmation returns `SEND_UNCONFIRMED`.
- `message_action` edits, deletes, forwards, pins, unpins, presses buttons and votes. For `vote_poll`, pass `options` as an array of the poll's string tokens. Use an empty array to retract a vote if the poll allows it.
- `triage` covers read receipts, manual unread marks, notifications, archiving, membership, blocking, topics, folders and aliases.
- `watch` stores rules in a separate SQLite database and supports `list`, `create`, `test` and `delete`. New rules default to incoming messages across accounts and disable themselves after one successful delivery. Set `account` to narrow the rule and `one_shot=false` to keep it active. Deduplicate retries with `X-TG-MCP-Replay-Key`.

Sync saves an update position after processing the entire Telegram batch. If a batch fails, some events can repeat after reconnection. Deduplicate new messages by account, chat and message ID. Replay keys for edits, deletes and reactions include the server boot ID and sequence number.

Read [SECURITY.md](SECURITY.md) for permissions, storage, network access and audit behavior.
