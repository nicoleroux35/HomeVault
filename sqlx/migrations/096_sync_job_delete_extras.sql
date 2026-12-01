-- Migration: 096_sync_job_delete_extras.sql
-- Give a persisted Cloud Sync (rclone) job the admin's "delete extra files"
-- choice.
--
-- Until now `request_for` hardcoded `delete: false` for every saved job, so the
-- transfer ran as `rclone sync` (which always deletes) while the screen said
-- it was non-destructive: an extra file that only existed on the destination
-- was destroyed by a scheduled run nobody had asked to be destructive. The
-- direction was fixed in the handler (`copy` when delete is off, `sync` when
-- it is on) and the choice now has to survive a restart instead of being
-- invented per run.
--
-- `DELETE` is a keyword in SQLite, hence `delete_extras`. Default 0 keeps
-- every existing row exactly as safe as it was meant to be: a job that never
-- expressed an opinion copies and leaves destination-only files alone.

ALTER TABLE sync_jobs ADD COLUMN delete_extras INTEGER NOT NULL DEFAULT 0;