-- v4: the time of every output line (when it was on screen in full), so a hit seeks to the
-- line that matched rather than to the start of its chunk. Rows indexed before stay NULL
-- (they seek to `t`) until `cinelog index --rebuild`.
ALTER TABLE outputs ADD COLUMN line_dt BLOB;
