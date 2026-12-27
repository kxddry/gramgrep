CREATE TABLE IF NOT EXISTS accounts (
    account TEXT PRIMARY KEY,
    user_id INTEGER,
    username TEXT,
    name TEXT,
    is_premium INTEGER DEFAULT 0,
    updated_at TEXT
);

CREATE TABLE IF NOT EXISTS chats (
    account TEXT NOT NULL,
    chat_id INTEGER NOT NULL,
    chat_type TEXT,
    title TEXT,
    username TEXT,
    in_dialogs INTEGER NOT NULL DEFAULT 0,
    is_saved_messages INTEGER NOT NULL DEFAULT 0,
    is_monoforum INTEGER NOT NULL DEFAULT 0,
    migrated_to INTEGER,
    backfill_msg_id INTEGER,
    backfill_before_id INTEGER,
    is_forum INTEGER DEFAULT 0,
    is_archived INTEGER DEFAULT 0,
    is_muted INTEGER DEFAULT 0,
    unread_count INTEGER DEFAULT 0,
    last_msg_id INTEGER,
    last_msg_at TEXT,
    last_msg_out INTEGER,
    about TEXT,
    folder_ids_json TEXT,
    is_bot INTEGER DEFAULT 0,
    is_pinned INTEGER DEFAULT 0,
    unread_mark INTEGER DEFAULT 0,
    unread_mentions_count INTEGER DEFAULT 0,
    unread_reactions_count INTEGER DEFAULT 0,
    read_inbox_max_id INTEGER,
    read_outbox_max_id INTEGER,
    raw_dialog_unread_count INTEGER,
    view_forum_as_messages INTEGER DEFAULT 0,
    synced_messages_count INTEGER DEFAULT 0,
    oldest_synced_msg_id INTEGER,
    oldest_synced_date_utc TEXT,
    history_complete INTEGER DEFAULT 0,
    last_backfill_at TEXT,
    updated_at TEXT,
    PRIMARY KEY (account, chat_id)
);

CREATE TABLE IF NOT EXISTS topics (
    account TEXT NOT NULL,
    chat_id INTEGER NOT NULL,
    topic_id INTEGER NOT NULL,
    title TEXT,
    is_closed INTEGER DEFAULT 0,
    is_pinned INTEGER DEFAULT 0,
    unread_count INTEGER DEFAULT 0,
    unread_mentions_count INTEGER DEFAULT 0,
    unread_reactions_count INTEGER DEFAULT 0,
    read_inbox_max_id INTEGER,
    is_muted INTEGER DEFAULT 0,
    is_hidden INTEGER DEFAULT 0,
    top_message_id INTEGER,
    last_activity_utc TEXT,
    updated_at TEXT,
    PRIMARY KEY (account, chat_id, topic_id)
);

CREATE TABLE IF NOT EXISTS messages (
    account TEXT NOT NULL,
    chat_id INTEGER NOT NULL,
    msg_id INTEGER NOT NULL,
    topic_id INTEGER,
    sender_id INTEGER,
    sender_name TEXT,
    sender_username TEXT,
    out INTEGER DEFAULT 0,
    date_utc TEXT,
    edit_date_utc TEXT,
    text TEXT,
    reply_to_id INTEGER,
    filename TEXT,
    mime_type TEXT,
    file_size INTEGER,
    duration REAL,
    media_json TEXT,
    poll_json TEXT,
    todo_json TEXT,
    reactions_json TEXT,
    recent_reactions_json TEXT,
    reply_quote TEXT,
    comments_count INTEGER,
    discussion_chat_id INTEGER,
    saved_peer_id INTEGER,
    saved_tags_json TEXT,
    anchors_json TEXT,
    code_json TEXT,
    media_type TEXT,
    links_json TEXT DEFAULT '[]',
    custom_emojis_json TEXT DEFAULT '[]',
    views INTEGER,
    forwards INTEGER,
    is_pinned INTEGER DEFAULT 0,
    is_deleted INTEGER DEFAULT 0,
    grouped_id INTEGER,
    forwarded_from_json TEXT,
    action_json TEXT,
    mentioned INTEGER DEFAULT 0,
    media_unread INTEGER DEFAULT 0,
    PRIMARY KEY (account, chat_id, msg_id)
);

CREATE TABLE IF NOT EXISTS contacts (
    account TEXT NOT NULL,
    user_id INTEGER NOT NULL,
    username TEXT,
    first_name TEXT,
    last_name TEXT,
    phone TEXT,
    is_bot INTEGER DEFAULT 0,
    alias TEXT,
    last_interaction_at TEXT,
    updated_at TEXT,
    PRIMARY KEY (account, user_id)
);

CREATE TABLE IF NOT EXISTS drafts (
    account TEXT NOT NULL,
    chat_id INTEGER NOT NULL,
    topic_id INTEGER DEFAULT 0,
    text TEXT,
    reply_to_id INTEGER,
    date_utc TEXT,
    chat_title TEXT,
    chat_username TEXT,
    chat_type TEXT,
    updated_at TEXT,
    PRIMARY KEY (account, chat_id, topic_id)
);

CREATE TABLE IF NOT EXISTS folders (
    account TEXT NOT NULL,
    folder_id INTEGER NOT NULL,
    title TEXT NOT NULL DEFAULT '',
    is_chatlist INTEGER NOT NULL DEFAULT 0,
    filter_json TEXT NOT NULL DEFAULT '{}',
    updated_at TEXT NOT NULL,
    PRIMARY KEY (account, folder_id)
);

CREATE TABLE IF NOT EXISTS transcripts (
    account TEXT NOT NULL,
    chat_id INTEGER NOT NULL,
    msg_id INTEGER NOT NULL,
    model TEXT,
    text TEXT,
    created_at TEXT,
    segments_json TEXT,
    source_id TEXT,
    origin TEXT NOT NULL DEFAULT 'external',
    telegram_text TEXT,
    PRIMARY KEY (account, chat_id, msg_id)
);

CREATE TABLE IF NOT EXISTS sync_state (
    key TEXT PRIMARY KEY,
    value TEXT,
    updated_at TEXT
);

CREATE INDEX IF NOT EXISTS idx_messages_chat_date
    ON messages(account, chat_id, date_utc DESC);
CREATE INDEX IF NOT EXISTS idx_messages_date
    ON messages(date_utc DESC);
CREATE INDEX IF NOT EXISTS idx_chats_last
    ON chats(account, last_msg_at DESC);
