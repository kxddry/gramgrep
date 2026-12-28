# Connect Telegram to an MCP client

## Install a native binary

The [one-command installer](../README.md#quickstart) downloads a ready-to-run binary for macOS and Linux with glibc on arm64 and x86_64, or Windows x64. Video processing and audio extraction additionally use `ffmpeg` and `ffprobe`.

| Platform | Default location | Install without signing in |
| --- | --- | --- |
| macOS and Linux | `~/.local/bin/tdotme` | `bash install.sh --no-setup` |
| Windows | `%LOCALAPPDATA%\Programs\tdotme\tdotme.exe` | `.\install.ps1 -NoSetup` |

Use the [release assets](https://github.com/kxddry/tdotme/releases/latest) to download and review either script first. Set `TDOTME_BIN_DIR` to an absolute directory to change the destination. The installer leaves shell profiles alone. If needed, add the printed directory to your user PATH.

First-time installs open `tdotme setup` in an interactive terminal. Reinstalling a managed copy or running without a terminal skips the wizard. Run `tdotme setup` at any time to resume. For updates and removal, see [operations](operations.md#update-or-uninstall).

## Install from a checkout

Use Git and stable Rust with Cargo. The [optional local speech build](voice.md#optional-local-speech) also needs CMake and a C++ toolchain.

```sh
git clone https://github.com/kxddry/tdotme.git
cd tdotme
cargo install --locked --path .
tdotme --version
```

If your shell cannot find `tdotme`, add Cargo's binary directory (usually `~/.cargo/bin`) to `PATH`.

## Choose what the client can read

**The default `read-only+draft` profile covers all cloud chats and attachments on every connected account.** Clients can list, save, replace and clear cloud drafts. Sending is disabled. To accept this default, start with [sign-in](#sign-in). For a narrower scope, skip automatic setup with the flag above or the corresponding command below.

```sh
curl -fsSL https://github.com/kxddry/tdotme/releases/latest/download/install.sh | bash -s -- --no-setup
```

```powershell
& ([scriptblock]::Create((Invoke-RestMethod https://raw.githubusercontent.com/kxddry/tdotme/main/install.ps1))) -NoSetup
```

Run `tdotme init` before signing in. It creates a private profile offline and preserves any existing file. Set `TELEGRAM_EXPOSED_TOOLS=read-only` to disable draft changes. An existing explicit setting takes precedence over the new default.

For search and reading in one forum topic, edit `~/.config/tdotme/.env` using your own IDs.

```dotenv
TELEGRAM_ALLOWED_CHAT_IDS=-1001234567890:42
TELEGRAM_EXPOSED_TOOLS=search,messages
```

- Keep the chat ID's minus sign. Append `:42` for topic 42. A bare ID grants the entire chat, even if you also list a topic. Topic access can reveal the parent chat's name.
- Separate entries with commas, as in `123456789,-1001234567890:42`. A blank list allows all chats. A nonempty list disables SQL and the schema and inbox resources.
- `health` is always available. Use `search,messages,draft` to also let the agent save and clear drafts.

## Sign in

1. Create an application at [my.telegram.org/apps](https://my.telegram.org/apps) for your Telegram user account.
2. Run `tdotme setup` in a private terminal. For phone login, use `tdotme setup --phone`. Enter the application's API ID and hash when prompted.
3. In Telegram on your phone, open **Settings → Devices → Link Desktop Device** and scan the QR code. For phone login, enter your number with country code and the verification code. Enter your two-step verification password if prompted.
4. Review chat access and tools, synchronization, [Voice transcription](voice.md) and the MCP client and transport. Each group starts with a yes/no question. Skip a group to keep its current values. You can defer sign-in and install a model first.
5. For a selected client, setup prints the configuration or offers to register Codex. Run setup again to change a group. Restart your server when you want the updated settings to take effect.

Without a terminal, setup retains its existing client configuration behavior and needs an authenticated profile for client setup. In a local speech build, the standalone `setup --local-model` option works without a session. `--list-clients`, `--client`, `--connect` and `--disconnect` skip the settings wizard.

Keep credentials and codes private. To sign in without configuring a client, use `tdotme auth` or `tdotme auth --phone`.

### Keep the profile private

Setup creates `~/.config/tdotme/.env` if needed. The default `TG_DATA_DIR=./data` puts sessions in `data/sessions/` and cached messages in `data/mirror.sqlite3` beside the profile. Keep both outside shared folders and source control. Session files grant account access. Narrowing a chat list leaves earlier cached data in place.

For an independent profile, use a fresh directory, for example `tdotme init --env-file "$HOME/.config/tdotme/work/.env"`. Repeat `--env-file` with that path on subsequent commands or set `TG_ENV_FILE` in your shell. See [the annotated settings](../.env.example).

## Connect one client over stdio

The client starts tdotme. Use one stdio client at a time per session. For simultaneous clients, see [operations](operations.md).

Run `tdotme config` from the installed binary to print its absolute path and the profile path without credentials. Merge the `tdotme` entry with existing servers.

| Client | Command | Where to use the result |
| --- | --- | --- |
| Claude Desktop | `tdotme config --client claude-desktop` | Merge the entry into `mcpServers` in `claude_desktop_config.json`. Quit and reopen the app. |
| Codex | `tdotme setup --connect codex` | Registers the server through the Codex CLI. Restart Codex to load it. |
| Codex, manual | `tdotme config --client codex` | Add the TOML section to `~/.codex/config.toml` or the `config.toml` in `CODEX_HOME`. Restart Codex. |
| T3 Code | `tdotme config --client t3` | Import the JSON in the MCP settings for the environment where you installed tdotme. Reconnect the server. |
| Cursor | `tdotme config --client cursor` | Merge the `mcpServers` entry into your MCP settings. |
| VS Code | `tdotme config --client vscode` | Merge the `servers` entry into `mcp.json`. |
| OpenCode | `tdotme config --client opencode` | Merge the `mcp` entry into `opencode.json`. |
| Other stdio clients | `tdotme config --client json` | Use the `mcpServers` JSON or copy `command` and each item of `args` into separate fields. Reconnect the server. |

Run `tdotme setup --list-clients` for all formats. To remove an unchanged Codex entry registered by setup, run `tdotme setup --disconnect codex` with the same profile.

After editing the profile, restart the client's tdotme process and reconnect. Ask the agent to call `health`. Check that the intended accounts show `ready=true`, the tool list matches your grants and `restricted=true` appears if you set a chat list.

## Add a second account

Disconnect the client and run `tdotme auth --account work`. Sign in with the second account. It reuses the application's credentials. Check that the profile keeps the original account as the default.

```dotenv
TELEGRAM_SESSION_NAME=default
TELEGRAM_SESSION_NAME_WORK=work
TG_DEFAULT_ACCOUNT=default
```

Reconnect and check both accounts with `health`. Pass `account="work"` to override the default on a call. Every client can select either account. Both share the same chat and tool rules. Use separate profiles for different permissions.

## Troubleshooting

| Symptom | What to check |
| --- | --- |
| Profile already exists | Edit it in place. Run `tdotme auth` to sign in or `tdotme config --client t3` to print settings again. |
| Missing or expired session | Run `tdotme doctor --offline` to check local files. For an expired session, disconnect the client and run `tdotme auth --account work` with the affected label. |
| `SESSION_BUSY` | Close the other client using that session. Run `tdotme doctor` for a live Telegram check before reconnecting. |
| Client cannot start tdotme | Regenerate the configuration if you moved the binary or profile. Check that the client can open both paths on the same machine. |
| Unexpected tools or chats | Check the profile path in `args`. The server and `doctor` honor `TG_*`, `TELEGRAM_*` and `MCP_*` environment overrides. Sign-in reads the selected file directly. Restart and check `health` again. |
