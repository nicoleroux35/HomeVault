/* =============================================================================
 * File          : storageDisplay.test.ts
 * Author        : Nicolas Le Roux
 * Created       : 22/11/2026
 *
 * Description:
 *   Unit tests for the Storage/RAID display rules. Each case here is a defect
 *   seen live on the scratch instance: "0 GB / 0 GB" for a 300 MB array, and
 *   English enum values ("Data", "Unknown", "clean", "idle") printed inside a
 *   French screen.
 * ============================================================================= */

import { describe, expect, it } from 'vitest';
import {
  byteParts,
  diskRoleKey,
  poolHealthKey,
  scrubStateKey,
  smartStatusKey,
} from './storageDisplay';

describe('storageDisplay — byteParts', () => {
  it('renders a sub-gigabyte array in MB instead of "0 GB"', () => {
    // 313 524 224 B = the 300 MiB loop-backed array that displayed as 0 GB.
    expect(byteParts(313_524_224)).toEqual({ value: '299.0', unit: 'MB' });
  });

  it('keeps one decimal for GB and TB', () => {
    expect(byteParts(1_500_000_000_000)).toEqual({ value: '1.4', unit: 'TB' });
    expect(byteParts(500_000_000_000)).toEqual({ value: '465.7', unit: 'GB' });
  });

  it('steps down to KB and B', () => {
    expect(byteParts(40_960)).toEqual({ value: '40', unit: 'KB' });
    expect(byteParts(512)).toEqual({ value: '512', unit: 'B' });
  });

  it('treats missing or nonsensical input as zero', () => {
    expect(byteParts(null)).toEqual({ value: '0', unit: 'B' });
    expect(byteParts(undefined)).toEqual({ value: '0', unit: 'B' });
    expect(byteParts(-5)).toEqual({ value: '0', unit: 'B' });
    expect(byteParts(Number.NaN)).toEqual({ value: '0', unit: 'B' });
  });
});

describe('storageDisplay — enumerations', () => {
  it('maps every disk role the backend can report', () => {
    expect(diskRoleKey('System')).toBe('storage.role_system');
    expect(diskRoleKey('Data')).toBe('storage.role_data');
    expect(diskRoleKey('RAID')).toBe('storage.role_raid');
    expect(diskRoleKey('ZFS Pool')).toBe('storage.role_zfs');
    expect(diskRoleKey('Btrfs')).toBe('storage.role_btrfs');
    expect(diskRoleKey('Unassigned')).toBe('storage.role_unassigned');
    expect(diskRoleKey('')).toBeNull();
    expect(diskRoleKey('Something new')).toBeNull();
  });

  it('maps the S.M.A.R.T. verdict', () => {
    expect(smartStatusKey('Healthy')).toBe('storage.smart_healthy');
    expect(smartStatusKey('Failed')).toBe('storage.smart_failed');
    expect(smartStatusKey('Unknown')).toBe('storage.smart_unknown');
    expect(smartStatusKey(null)).toBe('storage.smart_unknown');
  });

  it('maps mdadm, ZFS and Btrfs health words', () => {
    expect(poolHealthKey('clean')).toBe('storage.vd_health_healthy');
    expect(poolHealthKey('ONLINE')).toBe('storage.vd_health_healthy');
    expect(poolHealthKey('degraded')).toBe('storage.vd_health_degraded');
    expect(poolHealthKey('clean, degraded')).toBe('storage.vd_health_degraded');
    expect(poolHealthKey('FAULTED')).toBe('storage.vd_health_failed');
    expect(poolHealthKey('inactive')).toBe('storage.vd_health_inactive');
    // The empty string is what a native-metadata mdadm array used to report.
    expect(poolHealthKey('')).toBe('storage.vd_health_unknown');
  });

  it('maps mdadm sync actions and leaves descriptive sentences alone', () => {
    expect(scrubStateKey('idle')).toBe('storage.scrub_idle');
    expect(scrubStateKey('')).toBe('storage.scrub_idle');
    expect(scrubStateKey('check')).toBe('storage.scrub_check');
    expect(scrubStateKey('resync')).toBe('storage.scrub_resync');
    expect(scrubStateKey('reshape')).toBe('storage.scrub_reshape');
    // A ZFS `scan:` line is a progress report, not an enum.
    expect(scrubStateKey('scan: scrub repaired 0B in 00:00:01 with 0 errors')).toBeNull();
  });
});
