# Moving from tg-mcp or gramgrep to tdotme

The GitHub repository now lives at [kxddry/tdotme](https://github.com/kxddry/tdotme). The Rust executable starts its own release line at 0.1.0. Earlier Python tags and their installation instructions belong to those versions.

## Keep the old installation recoverable

Stop the old server and any automatic restarts. Save the original profile, data directory and session files in private storage. Include any separate watch database, audit log and custom aliases.

Use a new directory for tdotme. Python session files and mirrors have different formats. Renaming them or pointing the new server at the old data directory will not convert them. There is no built-in importer. Telegram can refill recent cloud history, but locally stored transcripts, aliases, coverage markers and webhook rules require separate handling.

## Start the Rust server

1. [Install from source](setup.md#install-from-a-checkout). Run `tdotme init` and review the new profile. If the old launch environment exported `TG_ENV_FILE`, `TG_DATA_DIR` or Telegram credentials, remove those overrides from the new launch configuration.
2. Set the chat scope and start with `TELEGRAM_EXPOSED_TOOLS=read-only`. Sign in with `tdotme setup` and use `tdotme auth --account work` for a second account. Verify each identity before adding write permissions.
3. Generate fresh client settings. Disable old registrations so the agent sees one Telegram tool set. For multiple clients, use [one shared server](operations.md#share-an-http-process).
4. Call `health` and confirm each label and grant. Read one known message from Saved Messages. Inspect `telegram://schema` if SQL is enabled, and check the available history before relying on counts.
5. Recreate only the grants you need. Test readers first. Keep write automation and webhook delivery disabled until you have checked their targets.

## Update integrations

| Check | Native contract |
| --- | --- |
| Account readiness | Use `health.data.accounts[].label` and `ready`. Pass the label as the `account` argument. |
| Tool names | Read `tools/list`. Use `send` for text or files, `draft` for cloud drafts, and `media` for inspection or downloads. |
| Events | Start with `health.data.last_seq` and `boot_id`. Resume with `wait` and handle `gap` or `reset`. Filter `service` when you only want conversation. |
| Stored recordings | The cache checks the document identity in addition to account, chat and message. A message can have a replacement attachment. |
| Version checks | Native tags start with `tdotme-v`. The CLI ignores earlier projects' tags. |

See the [server contract](../SPEC.md) for request examples and error handling. To roll back, stop tdotme, restore the original client configuration and start the previous server with its own data. Keep only one copy of any automation enabled.
