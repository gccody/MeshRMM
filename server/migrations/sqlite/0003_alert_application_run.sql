-- The latest failed application install or update that raised the alert.
-- Older alerts did not record which run failed, so leave those links empty.
ALTER TABLE alerts ADD COLUMN application_run_id TEXT;
