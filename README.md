# tg-mcp

<!-- mcp-name: io.github.kxddry/tg-mcp -->

A self-hosted MCP server for personal Telegram accounts. Search chats and open attachments from Codex, Cursor, Claude Code, OpenCode, T3 Code or another MCP client. **Read-only by default.**

[Install](#install) · [Website](https://ivakudry.me/tg-mcp) · [Watch the film (35s)](https://ivakudry.me/tg-mcp#film) · [Examples](#try-it) · [Tool guide](https://github.com/kxddry/tg-mcp/blob/main/docs/guide.md) · [Permissions](#permissions) · [Benchmark](#agent-benchmark) · [Updates](#updates) · [Uninstall](#uninstall)

## Install

Already have `tg-mcp` 1.x? [Update in place](#updates). Using `gramgrep` 2.0.0? [Keep your existing session](https://github.com/kxddry/tg-mcp/blob/main/docs/updating.md#from-gramgrep-200).

For a new install, get your **API ID** and **API hash** from [Telegram's API development tools](https://my.telegram.org/apps). Sign in there with your personal account and create an application if you need one. Keep these values private. You won't need a bot.

**macOS or Linux**

```bash
curl -fsSL https://raw.githubusercontent.com/kxddry/tg-mcp/main/install.sh | bash
```

**Windows PowerShell**

```powershell
& { irm https://raw.githubusercontent.com/kxddry/tg-mcp/main/install.ps1 | iex }
```

1. **Sign in at the terminal.** Enter the ID and hash. Scan the QR code in Telegram under Settings → Devices → Link Desktop Device, or use your phone number. Enter your two-step password if prompted.
2. **Choose a client.** For one client, keep the default stdio connection. For several, choose [shared HTTP](https://github.com/kxddry/tg-mcp/blob/main/docs/deployment.md#streamable-http) and start the server with the printed command. Pick your app by name or number. Pressing Enter at the picker prints settings without registering anything.
3. **Check access.** By default your client can read all cloud chats on the account. [Limit access](#permissions) first if needed. Confirm the new `telegram` entry, then reconnect your client.

Ask your agent to run `health` and check which accounts are ready and which tools it can use. Then try a question you know the answer to.

> What date did we agree on for the move? Quote the last message that changed it.

### Install options

The [Bash](https://github.com/kxddry/tg-mcp/blob/main/install.sh) and [PowerShell](https://github.com/kxddry/tg-mcp/blob/main/install.ps1) installers use uv and Python 3.13. They check the GitHub release commit and launcher. They leave your shell profile alone. If `tg-mcp` isn't on PATH, use `~/.local/bin/tg-mcp` or `$HOME\.local\bin\tg-mcp.exe`. [Run from source](https://github.com/kxddry/tg-mcp/blob/main/docs/deployment.md#local-checkout) if you prefer.

<details>
<summary>Preview the install or sign in later</summary>

To install without signing in, run the command for your platform. Add `--dry-run` or `-DryRun` to preview. Run `tg-mcp setup` when you're ready.

```bash
curl -fsSL https://raw.githubusercontent.com/kxddry/tg-mcp/main/install.sh | bash -s -- --no-setup
```

```powershell
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/kxddry/tg-mcp/main/install.ps1))) -NoSetup
```

</details>

<details>
<summary>Connect Codex, Cursor, Claude Code, OpenCode, T3 Code or another MCP client</summary>

Run `tg-mcp setup --list-clients` for IDs. Use `tg-mcp setup --connect codex` to register a client and `tg-mcp setup --disconnect codex` to remove its unchanged entry. The wizard uses [add-mcp](https://github.com/neon-solutions/add-mcp) for file-based clients and will leave conflicting entries alone.

For T3 Code, open the app on the same machine and enable the `t3` command. Setup asks for temporary Full access in the browser so it can add the server. It requests revocation afterwards. Start a new agent session.

For manual setup, print a snippet with `tg-mcp config --mode stdio --client cursor --env-file ~/.config/tg-mcp/.env`. Use the absolute launcher path in a GUI client. For a profile you already created with `init`, pass its path to `tg-mcp setup --env-file PATH`.

</details>

## Try it

> If I delete a folder, do the files go too? Check what Maya said in Telegram and the spec she sent.

![Maya says to keep the files. Her attachment specifies ON DELETE SET NULL.](https://raw.githubusercontent.com/kxddry/tg-mcp/main/docs/assets/decision.svg)

Searching for “folder” finds the question. Maya's answer doesn't contain that word. Reading the next two messages turns up her reply and the attachment.

**Keep the files in All Files.** The spec says `files.folder_id ON DELETE SET NULL`. A migration that cascades the delete would lose the files.

<details>
<summary>Show the three tool calls</summary>

```json
[
  {"name": "search", "arguments": {"query": "folder"}},
  {"name": "messages", "arguments": {"chat": 101, "around_id": 42, "context_size": 2}},
  {"name": "media", "arguments": {"action": "inspect", "chat": 101, "msg_id": 44}}
]
```

The [offline test](https://github.com/kxddry/tg-mcp/blob/main/tests/test_docs_contract.py) runs these calls against fictional chats and a Markdown attachment. [Run it yourself](#development) without a Telegram login.

</details>

| Ask your agent | How it can check |
| --- | --- |
| Who's still waiting for a reply? Skip muted chats. | List chats and [read the latest messages in a batch](https://github.com/kxddry/tg-mcp/blob/main/docs/guide.md#mirror-and-batching). |
| Did the mechanic mention a part that's missing from the estimate? | Compare a [voice transcript](https://github.com/kxddry/tg-mcp/blob/main/docs/guide.md#optional-speech-recognition) with the attached PDF. |
| What did the tester click just before the app froze? | [Inspect frames](https://github.com/kxddry/tg-mcp/blob/main/docs/guide.md#find-a-moment-in-a-video) in the screen recording with FFmpeg. |
| Which account did I use for that order? | Use live `search` across accounts or query the local SQLite FTS5 index with `sql`. Check coverage before relying on counts. |

To add another account, run `tg-mcp auth --account work --env-file ~/.config/tg-mcp/.env` and reconnect. Use an account label or `account="all"` on [supported reads](https://github.com/kxddry/tg-mcp/blob/main/docs/guide.md#live-reads). Check `meta.account_errors` for missing accounts.

## Permissions

**Your MCP client and its model can see the results.** The server uses Telegram's API through Telethon. It keeps sessions and a SQLite message index on the machine where you run it. The default retention window for messages is 90 days. The local index can still contain messages when Telegram is offline.

Set permissions in `~/.config/tg-mcp/.env` (Windows `$HOME\.config\tg-mcp\.env`). Restart the HTTP server or reconnect the stdio client after changing the file.

- To restrict access, set `TELEGRAM_ALLOWED_CHAT_IDS` to the chats or forum topics you choose, for example `-1001234567890:42,@team_channel`. This disables SQL. Tightening access later leaves previously stored data on disk.
- To allow drafts, set `TELEGRAM_EXPOSED_TOOLS=read-only+draft`. You still send the message yourself. [Other actions](https://github.com/kxddry/tg-mcp/blob/main/docs/guide.md#optional-actions) require separate permissions. The `all` preset includes deletion.
- To [forward existing messages](https://github.com/kxddry/tg-mcp/blob/main/docs/guide.md#forward-messages), set `TELEGRAM_EXPOSED_TOOLS=read-only+forward`. Telegram keeps the usual attribution unless you ask the agent to hide the original author (`hide_author=true`).
- Telegram Premium can transcribe voice notes on read with `TELEGRAM_TRANSCRIBE_ON_READ=true`. To [index new voice and round video notes in the background](https://github.com/kxddry/tg-mcp/blob/main/docs/guide.md#background-transcription), choose `TG_MIRROR_AUTO_STT_PROVIDER=telegram` and select accounts or chats. An optional external provider receives audio and may charge for it. Install `ffmpeg` and `ffprobe` for video frames and audio extraction.
- For [video uploads](https://github.com/kxddry/tg-mcp/blob/main/docs/guide.md#videos-and-long-uploads), install `ffprobe` on the server and `ffmpeg` for thumbnails. A slow upload returns an `upload_id` to continue the same send. Check `data.sent` before reporting delivery.

Read the [security guide](https://github.com/kxddry/tg-mcp/blob/main/SECURITY.md), [configuration reference](https://github.com/kxddry/tg-mcp/blob/main/.env.example) and [Telegram API terms](https://core.telegram.org/api/terms) before connecting an agent. This independent project has no affiliation with Telegram.

## Agent benchmark

In a [synthetic inbox](https://github.com/kxddry/tg-mcp/blob/main/benchmarks/inbox.txt), we asked for the latest ten messages in each of eight chats. One `batch` call returned all 80 IDs and message bodies in **1,602 tokens**. Asking for full message objects took 8,585 tokens.

![Request and response tokens for 80 messages across four MCP servers.](https://raw.githubusercontent.com/kxddry/tg-mcp/main/docs/assets/benchmark.svg)

Selecting just `id` and `text` used 60–74% fewer tokens than the other three servers on this task. For one message, chigwell used 66 tokens and tg-mcp used 114. We repeated both tg-mcp calls on 2.1.0 and got the same counts. The [benchmark](https://github.com/kxddry/tg-mcp/blob/main/benchmarks/README.md#method) used tg-mcp 1.5.0 and scripted tool calls. Counts cover requests and response text with `o200k_base`, excluding tool discovery and JSON-RPC overhead.

<details>
<summary>See the first two steps of the eight-chat batch</summary>

```json
{
  "steps": [
    {"id": "810000001", "tool": "messages", "args": {"chat": 810000001, "limit": 10}, "select": ["id", "text"]},
    {"id": "810000002", "tool": "messages", "args": {"chat": 810000002, "limit": 10}, "select": ["id", "text"]}
  ]
}
```

</details>

<a href="https://ivakudry.me/tg-mcp#film"><img src="https://ivakudry.me/media/tg-mcp-poster.webp?v=68257e4494e0" alt="Watch The Red Sail. Eight chats in one call." width="400"></a>

[The Red Sail (35s)](https://ivakudry.me/tg-mcp#film) shows the eight-chat test, then a separate demo with transcription and downloads enabled. An agent uses a voice note and a photo to update a fictional race website.

## Updates

Run `tg-mcp update` to check for a release. [Back up your data](https://github.com/kxddry/tg-mcp/blob/main/docs/updating.md#before-installing), disconnect stdio clients and run `tg-mcp update --apply`. A standalone HTTP server on 1.6.1 or later can stop and restart during the upgrade. Stop older servers and managed services yourself.

[From Gramgrep 2.0.0](https://github.com/kxddry/tg-mcp/blob/main/docs/updating.md#from-gramgrep-200) · [Older versions](https://github.com/kxddry/tg-mcp/blob/main/docs/updating.md#from-12-or-earlier) · [Release notes](https://github.com/kxddry/tg-mcp/releases)

## Uninstall

Run the same [install command](#install), choose **2** and confirm with **y**. Your configuration, sessions and message history stay on disk. Stop managed services and disconnect stdio clients first. For a custom profile, remove its managed connections first with `tg-mcp setup --env-file PATH --disconnect all`.

<details>
<summary>Uninstall without the confirmation prompt</summary>

Add `--dry-run` or `-DryRun` to preview.

```bash
curl -fsSL https://raw.githubusercontent.com/kxddry/tg-mcp/main/install.sh | bash -s -- --uninstall
```

```powershell
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/kxddry/tg-mcp/main/install.ps1))) -Uninstall
```

</details>

Check any manual client entries. To revoke access, end the session under Telegram → Settings → Devices. [Review the files left on disk](https://github.com/kxddry/tg-mcp/blob/main/docs/updating.md#after-uninstalling) before removing them.

## Development

```bash
uv sync --locked
uv run pytest -q -s -k readme_folder_demo
```

For the full suite, run `uv run pytest`, `uv run ruff check tg_mcp tests`, `uv run ruff format --check tg_mcp tests` and `uv run ty check tg_mcp`.

[Architecture](https://github.com/kxddry/tg-mcp/blob/main/SPEC.md) · [Docker and systemd](https://github.com/kxddry/tg-mcp/blob/main/docs/deployment.md) · [CI](https://github.com/kxddry/tg-mcp/actions/workflows/ci.yml) · [MIT license](https://github.com/kxddry/tg-mcp/blob/main/LICENSE)
