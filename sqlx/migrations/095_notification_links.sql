-- Migration: 095_notification_links.sql
-- Optional in-app destination for a notification ("app:backup", "app:health",
-- ...). The bell panel turns the row into a link that opens that window; a
-- NULL link keeps the historical, read-only row.

ALTER TABLE notifications ADD COLUMN link TEXT;
