-- Substack cuts off posts for subscribers and ends them with a "Read more" link.
ALTER TABLE entries ADD COLUMN is_preview INTEGER NOT NULL DEFAULT 0;
UPDATE entries SET is_preview = 1
WHERE replace(replace(substr(content, -200), char(10), ''), ' ', '') LIKE '%>Readmore</a></p>'
  AND content LIKE '%<p>' || char(10) || '          <a href=%';
CREATE INDEX entries_feed_preview ON entries(feed_id) WHERE is_preview = 1;

-- The user pays for this feed, so its previews can be read in full on its site.
ALTER TABLE feeds ADD COLUMN paid INTEGER NOT NULL DEFAULT 0;

-- Previews from other feeds arrive already read.
ALTER TABLE users ADD COLUMN skip_previews INTEGER NOT NULL DEFAULT 0;

CREATE VIEW highlights AS
SELECT r.entry_id FROM entry_ranks r JOIN entries e ON e.id = r.entry_id JOIN feeds f ON f.id = e.feed_id
WHERE r.pick = 1 AND (f.paid = 1 OR e.is_preview = 0);
