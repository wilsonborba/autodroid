-- AutoDroid v2 migration 002: device identity, waiting-by-default flags, and allocation policy fields (SQLite)
-- All column names follow snake_case.

ALTER TABLE devices ADD COLUMN manual_selected INTEGER NOT NULL DEFAULT 0;
ALTER TABLE devices ADD COLUMN automatic_allocation INTEGER NOT NULL DEFAULT 0;
ALTER TABLE devices ADD COLUMN identity_status TEXT NOT NULL DEFAULT 'verified';
ALTER TABLE devices ADD COLUMN pending_identity_of TEXT NULL REFERENCES devices(id) ON DELETE SET NULL;
ALTER TABLE devices ADD COLUMN hardware_serial TEXT NULL;
ALTER TABLE devices ADD COLUMN android_id TEXT NULL;
ALTER TABLE devices ADD COLUMN platform TEXT NOT NULL DEFAULT 'android';
ALTER TABLE devices ADD COLUMN is_emulator INTEGER NOT NULL DEFAULT 0;
ALTER TABLE devices ADD COLUMN avd_name TEXT NULL;

ALTER TABLE allocation_policy ADD COLUMN mode TEXT NOT NULL DEFAULT 'manual';
ALTER TABLE allocation_policy ADD COLUMN max_parallel_emulators INTEGER NOT NULL DEFAULT 1;
ALTER TABLE allocation_policy ADD COLUMN max_cpu_percent REAL NOT NULL DEFAULT 80.0;
ALTER TABLE allocation_policy ADD COLUMN min_free_memory_mb INTEGER NOT NULL DEFAULT 2048;
ALTER TABLE allocation_policy ADD COLUMN idle_emulator_release_seconds INTEGER NOT NULL DEFAULT 300;
ALTER TABLE allocation_policy ADD COLUMN selected_device_ids_json TEXT NOT NULL DEFAULT '[]';

CREATE INDEX IF NOT EXISTS idx_devices_hardware_serial ON devices(hardware_serial);
CREATE INDEX IF NOT EXISTS idx_devices_android_id ON devices(android_id);
CREATE INDEX IF NOT EXISTS idx_devices_identity_status ON devices(identity_status);
CREATE INDEX IF NOT EXISTS idx_devices_platform ON devices(platform);
CREATE INDEX IF NOT EXISTS idx_device_group_members_device_id ON device_group_members(device_id);
