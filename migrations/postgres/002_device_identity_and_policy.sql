-- AutoDroid v2 migration 002: device identity, waiting-by-default flags, and allocation policy fields (PostgreSQL)
-- All column names follow snake_case.

ALTER TABLE devices ADD COLUMN IF NOT EXISTS manual_selected BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE devices ADD COLUMN IF NOT EXISTS automatic_allocation BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE devices ADD COLUMN IF NOT EXISTS identity_status TEXT NOT NULL DEFAULT 'verified';
ALTER TABLE devices ADD COLUMN IF NOT EXISTS pending_identity_of TEXT NULL REFERENCES devices(id) ON DELETE SET NULL;
ALTER TABLE devices ADD COLUMN IF NOT EXISTS hardware_serial TEXT NULL;
ALTER TABLE devices ADD COLUMN IF NOT EXISTS android_id TEXT NULL;
ALTER TABLE devices ADD COLUMN IF NOT EXISTS platform TEXT NOT NULL DEFAULT 'android';
ALTER TABLE devices ADD COLUMN IF NOT EXISTS is_emulator BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE devices ADD COLUMN IF NOT EXISTS avd_name TEXT NULL;

ALTER TABLE allocation_policy ADD COLUMN IF NOT EXISTS mode TEXT NOT NULL DEFAULT 'manual';
ALTER TABLE allocation_policy ADD COLUMN IF NOT EXISTS max_parallel_emulators INTEGER NOT NULL DEFAULT 1;
ALTER TABLE allocation_policy ADD COLUMN IF NOT EXISTS max_cpu_percent DOUBLE PRECISION NOT NULL DEFAULT 80.0;
ALTER TABLE allocation_policy ADD COLUMN IF NOT EXISTS min_free_memory_mb BIGINT NOT NULL DEFAULT 2048;
ALTER TABLE allocation_policy ADD COLUMN IF NOT EXISTS idle_emulator_release_seconds INTEGER NOT NULL DEFAULT 300;
ALTER TABLE allocation_policy ADD COLUMN IF NOT EXISTS selected_device_ids_json JSONB NOT NULL DEFAULT '[]'::jsonb;

CREATE INDEX IF NOT EXISTS idx_devices_hardware_serial ON devices(hardware_serial);
CREATE INDEX IF NOT EXISTS idx_devices_android_id ON devices(android_id);
CREATE INDEX IF NOT EXISTS idx_devices_identity_status ON devices(identity_status);
CREATE INDEX IF NOT EXISTS idx_devices_platform ON devices(platform);
CREATE INDEX IF NOT EXISTS idx_device_group_members_device_id ON device_group_members(device_id);
