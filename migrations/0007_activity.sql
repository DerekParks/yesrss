-- Set when the user followed a link in the article or played its media.
ALTER TABLE entries ADD COLUMN opened_at INTEGER;
-- Time the article was in front of the user in the web UI.
ALTER TABLE entries ADD COLUMN read_seconds INTEGER NOT NULL DEFAULT 0;

-- The ranking now learns from articles that were opened or read as well as saved.
ALTER TABLE entry_ranks ADD COLUMN engaged INTEGER NOT NULL DEFAULT 0;
UPDATE entry_ranks SET engaged = saved;
ALTER TABLE entry_ranks RENAME COLUMN feed_saved TO feed_engaged;
ALTER TABLE feed_history RENAME COLUMN saved TO engaged;
