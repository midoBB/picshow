-- Listing pages are ordered by created_at (optionally filtered by type or favorite).
-- Without these the planner scanned every media_files row and sorted them in a temp b-tree
-- on each request; with them a page is a short index walk.
CREATE INDEX IF NOT EXISTS idx_media_files_created_at ON media_files (created_at);
CREATE INDEX IF NOT EXISTS idx_media_files_type_created_at ON media_files (media_type, created_at);
CREATE INDEX IF NOT EXISTS idx_media_files_favorite_created_at ON media_files (created_at) WHERE is_favorite = 1;
