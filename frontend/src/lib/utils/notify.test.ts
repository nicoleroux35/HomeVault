/**
 * notify — the one toast path for action failures and silent successes.
 *
 * The point is the fallback order: the server's own reason first, then the
 * translated generic key. A mutation that fails must never look like a click
 * that did nothing.
 */
import { beforeEach, describe, expect, it, vi } from 'vitest';

const toast = vi.hoisted(() => ({ error: vi.fn(), success: vi.fn() }));
const translate = vi.hoisted(() => vi.fn((key: string) => `T(${key})`));

vi.mock('svelte-sonner', () => ({ toast }));
vi.mock('$lib/stores/i18n', () => ({ translate }));

import { notifyError, notifySuccess } from '$lib/utils/notify';

describe('notifyError', () => {
  beforeEach(() => {
    toast.error.mockReset();
    toast.success.mockReset();
    translate.mockClear();
  });

  it('shows the server message verbatim', () => {
    notifyError({ success: false, message: 'share is in use' });
    expect(toast.error).toHaveBeenCalledWith('share is in use');
    expect(translate).not.toHaveBeenCalled();
  });

  it('falls back to the error field', () => {
    notifyError({ success: false, error: 'network down' });
    expect(toast.error).toHaveBeenCalledWith('network down');
  });

  it('uses the translated generic key when the server gave no reason', () => {
    notifyError(null);
    expect(toast.error).toHaveBeenCalledWith('T(common.action_failed)');

    notifyError({ success: false }, 'custom.failed');
    expect(toast.error).toHaveBeenLastCalledWith('T(custom.failed)');
  });
});

describe('notifySuccess', () => {
  beforeEach(() => {
    toast.success.mockReset();
    translate.mockClear();
  });

  it('translates the key and forwards the variables', () => {
    notifySuccess('file.saved', { name: 'report.pdf' });
    expect(translate).toHaveBeenCalledWith('file.saved', { name: 'report.pdf' });
    expect(toast.success).toHaveBeenCalledWith('T(file.saved)');
  });
});
