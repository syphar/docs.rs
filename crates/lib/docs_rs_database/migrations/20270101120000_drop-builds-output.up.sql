-- the legacy build logs were moved to S3 + `builds_logs`
ALTER TABLE builds DROP COLUMN output;
