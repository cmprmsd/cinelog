-- v5: the host of a command that ran somewhere else than its session: a command on a
-- remote host, taken from the shell hooks of a block terminal (ZischT, Warp; PROTOCOL.md
-- §9). No row: the session's host. A table of its own, because `commands` ends in a table
-- constraint and SQLite cannot add a column there that a fresh schema could spell the same.
-- Sessions indexed before have no rows until `cinelog index --rebuild`.
CREATE TABLE command_hosts(
  command_id INTEGER PRIMARY KEY REFERENCES commands ON DELETE CASCADE,
  host TEXT NOT NULL);
CREATE INDEX command_hosts_host ON command_hosts(host);
