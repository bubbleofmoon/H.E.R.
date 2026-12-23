import { beforeEach, describe, expect, it, vi } from 'vitest';
import { ApiRequestError, fetchSettingsList, sessionRevisionNow, type SettingItemView } from './client';
import { fetchGlobalSettingsHistory, undoGlobalSetting, type SettingsHistoryEntry } from './config';
import { undoRoute } from './routeUndo';

vi.mock('./client', async (importOriginal) => ({
  ...(await importOriginal<typeof import('./client')>()),
  fetchSettingsList: vi.fn(),
  sessionRevisionNow: vi.fn(() => 1),
}));
vi.mock('./config', () => ({ fetchGlobalSettingsHistory: vi.fn(), undoGlobalSetting: vi.fn() }));

const UNCERTAIN = '无法确认设置是否已恢复，请刷新后核对。';
const setting = 'harness.model';
const entry: SettingsHistoryEntry = { entry: 7, atMs: 100, actor: 'alice', source: 'edit', scope: 'global', setting, old: 'm1', new: 'm2' };
const undo: SettingsHistoryEntry = { entry: 8, atMs: 200, actor: 'alice', source: 'undo', scope: 'global', setting, old: 'm2', new: 'm1' };
const item = (stored: unknown = 'm1') => ({ scope: 'global', key: setting, stored }) as SettingItemView;
const receipt = { ok: true, entry: 7, setting, stored: 'm1' };

beforeEach(() => {
  vi.clearAllMocks();
  vi.mocked(sessionRevisionNow).mockReturnValue(1);
  vi.mocked(fetchSettingsList).mockResolvedValue({ ok: true, settings: [item()] });
  vi.mocked(fetchGlobalSettingsHistory).mockResolvedValue({ ok: true, entries: [undo, entry], next: null });
  vi.mocked(undoGlobalSetting).mockResolvedValue(receipt);
});

describe('undoRoute', () => {
  it('verifies readback after a lost reply without replaying the write', async () => {
    vi.mocked(undoGlobalSetting).mockRejectedValue(new Error('reply lost'));
    await expect(undoRoute(entry, 'rev-2', 1)).resolves.toBe('verified');
    expect(undoGlobalSetting).toHaveBeenCalledTimes(1);
    expect(undoGlobalSetting).toHaveBeenCalledWith(7, true, 'rev-2');
    expect(fetchGlobalSettingsHistory).toHaveBeenCalledWith({ setting });
    expect(fetchSettingsList).toHaveBeenCalledWith();
  });

  it('returns committed for a valid receipt without readback', async () => {
    await expect(undoRoute(entry, 'rev-2', 1)).resolves.toBe('committed');
    expect(undoGlobalSetting).toHaveBeenCalledWith(7, true, 'rev-2');
    expect(fetchSettingsList).not.toHaveBeenCalled();
    expect(fetchGlobalSettingsHistory).not.toHaveBeenCalled();
  });

  it('refuses a stale settings readback', async () => {
    vi.mocked(undoGlobalSetting).mockRejectedValue(new Error('reply lost'));
    vi.mocked(fetchSettingsList).mockResolvedValue({ ok: true, settings: [item('m2')] });
    await expect(undoRoute(entry, 'rev-2', 1)).rejects.toThrow(UNCERTAIN);
  });

  it('refuses a readback with the wrong history predecessor', async () => {
    vi.mocked(undoGlobalSetting).mockRejectedValue(new Error('reply lost'));
    vi.mocked(fetchGlobalSettingsHistory).mockResolvedValue({
      ok: true, entries: [undo, { ...entry, entry: 6 }], next: null,
    });
    await expect(undoRoute(entry, 'rev-2', 1)).rejects.toThrow(UNCERTAIN);
  });

  it('handles explicit null and distinguishes it from an absent value', async () => {
    const nullEntry: SettingsHistoryEntry = { ...entry, old: null };
    const nullUndo: SettingsHistoryEntry = { ...undo, new: null };
    vi.mocked(undoGlobalSetting).mockRejectedValue(new Error('reply lost'));
    vi.mocked(fetchSettingsList).mockResolvedValue({ ok: true, settings: [item(null)] });
    vi.mocked(fetchGlobalSettingsHistory).mockResolvedValue({
      ok: true, entries: [nullUndo, nullEntry], next: null,
    });
    await expect(undoRoute(nullEntry, 'rev-2', 1)).resolves.toBe('verified');
    vi.mocked(fetchGlobalSettingsHistory).mockResolvedValue({
      ok: true, entries: [nullUndo, { ...nullEntry, oldStoredNone: true }], next: null,
    });
    await expect(undoRoute(nullEntry, 'rev-2', 1)).rejects.toThrow(UNCERTAIN);
  });

  it('refuses when the session changes during the write', async () => {
    vi.mocked(undoGlobalSetting).mockImplementation(async () => {
      vi.mocked(sessionRevisionNow).mockReturnValue(2);
      return receipt;
    });
    await expect(undoRoute(entry, 'rev-2', 1)).rejects.toThrow(UNCERTAIN);
    expect(undoGlobalSetting).toHaveBeenCalledTimes(1);
    expect(fetchSettingsList).not.toHaveBeenCalled();
  });

  it('propagates a definite 409 conflict without readback or replay', async () => {
    const conflict = new ApiRequestError(409, 'conflict');
    vi.mocked(undoGlobalSetting).mockRejectedValue(conflict);
    await expect(undoRoute(entry, 'rev-2', 1)).rejects.toBe(conflict);
    expect(undoGlobalSetting).toHaveBeenCalledTimes(1);
    expect(fetchSettingsList).not.toHaveBeenCalled();
    expect(fetchGlobalSettingsHistory).not.toHaveBeenCalled();
  });

  it.each(['redacted', 'wrong source', 'wrong scope'])('refuses %s on an ambiguous response', async (cause) => {
    vi.mocked(undoGlobalSetting).mockResolvedValue({ ok: true, entry: entry.entry });
    vi.mocked(fetchSettingsList).mockResolvedValue({ ok: true, settings: [{ ...item(), redacted: cause === 'redacted' }] });
    const latest = { ...undo, source: cause === 'wrong source' ? 'console' : 'undo', scope: cause === 'wrong scope' ? 'group:1' : 'global' };
    vi.mocked(fetchGlobalSettingsHistory).mockResolvedValue({ ok: true, entries: [latest, entry], next: null });
    await expect(undoRoute(entry, 'rev-2', 1)).rejects.toThrow(UNCERTAIN);
    expect(undoGlobalSetting).toHaveBeenCalledTimes(1);
  });
});
