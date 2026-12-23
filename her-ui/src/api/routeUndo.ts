import { ApiRequestError, fetchSettingsList, runWithSettingWriteLock, sessionRevisionNow } from './client';
import { fetchGlobalSettingsHistory, type SettingsHistoryEntry, undoGlobalSetting } from './config';
import { sameValue } from './routeEdits';

const UNCERTAIN = '无法确认设置是否已恢复，请刷新后核对。';
const isNone = (value?: boolean) => value === true;
const isDefinite = (error: unknown) => error instanceof ApiRequestError && error.status >= 400 && error.status < 500 && error.status !== 408;
const sameStored = (a: unknown, an: boolean | undefined, b: unknown, bn: boolean | undefined) => isNone(an) === isNone(bn) && sameValue(a, b);

export async function undoRoute(entry: SettingsHistoryEntry, revision: string, session: number): Promise<'committed' | 'verified'> {
  const fail = (): never => { throw new Error(UNCERTAIN); };
  const check = () => { if (sessionRevisionNow() !== session) fail(); };
  const verify = async (): Promise<'verified'> => {
    try {
      check();
      const [list, history] = await Promise.all([fetchSettingsList(), fetchGlobalSettingsHistory({ setting: entry.setting })]);
      check();
      const item = list.settings.find((candidate) => candidate.key === entry.setting);
      const [latest, previous] = history.entries
        .filter((row) => row.scope === 'global' && row.setting === entry.setting)
        .sort((a, b) => b.entry - a.entry);
      const valid = list.ok === true && !list.storeError && item && !item.redacted && item.scope === 'global' &&
        history.ok === true && latest && previous && latest.entry > entry.entry && latest.source === 'undo' && previous.entry === entry.entry &&
        sameValue(item.stored, latest.new) &&
        sameStored(latest.old, latest.oldStoredNone, entry.new, entry.newStoredNone) &&
        sameStored(latest.new, latest.newStoredNone, entry.old, entry.oldStoredNone) &&
        sameStored(previous.old, previous.oldStoredNone, entry.old, entry.oldStoredNone) &&
        sameStored(previous.new, previous.newStoredNone, entry.new, entry.newStoredNone);
      if (!valid) fail();
      return 'verified';
    } catch {
      return fail();
    }
  };

  check();
  const result = await runWithSettingWriteLock('harness.routes', async () => {
    check();
    let receipt: Awaited<ReturnType<typeof undoGlobalSetting>> | undefined;
    try {
      receipt = await undoGlobalSetting(entry.entry, true, revision);
    } catch (error) {
      check();
      if (isDefinite(error)) throw error;
      return verify();
    }
    check();
    const valid = receipt?.ok === true && receipt?.entry === entry.entry && receipt?.setting === entry.setting &&
      receipt?.stored !== undefined && receipt?.conversation == null;
    return valid ? 'committed' as const : verify();
  });
  check();
  return result;
}
