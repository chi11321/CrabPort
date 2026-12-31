-- Migration 16: cache the last detected OS/distro identifier (e.g. "ubuntu",
-- "debian", "macos", "openwrt") on each saved host so Home cards, tabs, and
-- quick-switchers display the host's OS icon immediately on startup and
-- refresh it whenever a new connection detects a different OS.
ALTER TABLE hosts ADD COLUMN os_id TEXT NOT NULL DEFAULT '';
