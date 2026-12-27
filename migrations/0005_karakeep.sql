CREATE TABLE karakeep_accounts (
    user_id    INTEGER PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    url        TEXT    NOT NULL,
    token      TEXT    NOT NULL,
    synced_at  INTEGER,
    last_error TEXT,
    created_at INTEGER NOT NULL
);

CREATE TABLE karakeep_saves (
    user_id     INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    bookmark_id TEXT    NOT NULL,
    url_key     TEXT    NOT NULL,
    title_key   TEXT,
    saved_at    INTEGER NOT NULL,
    PRIMARY KEY (user_id, bookmark_id)
) WITHOUT ROWID;

-- One row per recent or saved entry, rewritten each time the ranking runs.
CREATE TABLE entry_ranks (
    entry_id   INTEGER PRIMARY KEY REFERENCES entries(id) ON DELETE CASCADE,
    day        INTEGER NOT NULL DEFAULT 0,
    score      REAL    NOT NULL DEFAULT 0,
    pick       INTEGER NOT NULL DEFAULT 0,
    saved      INTEGER NOT NULL DEFAULT 0,
    feed_saved INTEGER NOT NULL DEFAULT 0,
    feed_seen  INTEGER NOT NULL DEFAULT 0,
    terms      TEXT    NOT NULL DEFAULT ''
);
CREATE INDEX entry_ranks_pick ON entry_ranks(entry_id) WHERE pick = 1;

-- What the ranking still needs to know about entries that retention has deleted.
CREATE TABLE feed_history (
    feed_id INTEGER PRIMARY KEY REFERENCES feeds(id) ON DELETE CASCADE,
    seen    INTEGER NOT NULL,
    saved   INTEGER NOT NULL
);
