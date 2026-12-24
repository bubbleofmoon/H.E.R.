import { afterEach, describe, expect, it, vi } from 'vitest';
import type { SettingItemView } from './client';
import { readTiming, restoreTiming, saveTiming } from './scheduleTiming';

type Applied = { setting: string; value: unknown; revision: unknown; changed?: unknown };
const baseline = { 'memory.digest.time': '03:00', 'backup.time': '04:00', 'memory.digest.checkMinute': 21 };
const save = () => saveTiming({ 'memory.digest.time': '02:17', 'memory.digest.checkMinute': 11 }, baseline);
const time = { setting: 'memory.digest.time', value: '02:17', revision: 1, changed: true };
const minute = { setting: 'memory.digest.checkMinute', value: 11, revision: 2, changed: false };
const ack = (applied: readonly Applied[]) => Response.json({ ok: true, applied });
const stubFetch = (impl: () => Promise<Response> | Response) => {
  const mock = vi.fn(impl);
  vi.stubGlobal('fetch', mock);
  return mock;
};
afterEach(() => { vi.unstubAllGlobals(); });

describe('saveTiming', () => {
  it.each([
    ['in request order', [time, minute]],
    ['reversed with changed false', [minute, time]],
  ] as const)('commits when %s', async (_name, applied) => {
    const fetchMock = stubFetch(async () => ack(applied));
    const result = await save();
    expect(result).toEqual({ state: 'committed' });
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it.each<[string, () => Response]>([
    ['missing', () => ack([time])],
    ['duplicate', () => ack([minute, minute])],
    ['unrelated', () => ack([{ setting: 'other', value: true, revision: 1, changed: true }])],
    ['extra', () => ack([time, minute, { setting: 'other', value: true, revision: 1, changed: false }])],
    ['wrong type', () => ack([time, { ...minute, value: '11' }])],
    ['mismatched value', () => ack([time, { ...minute, value: 12 }])],
    ['mismatched time', () => ack([{ ...time, value: '02:18' }, minute])],
    ['absent changed', () => ack([time, { setting: minute.setting, value: minute.value, revision: minute.revision }])],
    ['zero revision', () => ack([time, { ...minute, revision: 0 }])],
    ['negative revision', () => ack([time, { ...minute, revision: -1 }])],
    ['fractional revision', () => ack([time, { ...minute, revision: 1.5 }])],
    ['string revision', () => ack([time, { ...minute, revision: '2' }])],
    ['unsafe revision', () => ack([time, { ...minute, revision: Number.MAX_SAFE_INTEGER + 1 }])],
    ['invalid JSON', () => new Response('not json', { status: 200, headers: { 'content-type': 'application/json' } })],
    ['transport rejection', () => { throw new TypeError('network failure'); }],
  ])('treats %s as uncertain without replay', async (_name, makeResponse) => {
    const fetchMock = stubFetch(async () => makeResponse());
    const result = await save();
    expect(result).toMatchObject({ state: 'uncertain' });
    expect(result).toHaveProperty('error');
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it.each([
    [403, 'refused'],
    [409, 'refused'],
    [408, 'uncertain'],
    [500, 'uncertain'],
  ] as const)('maps HTTP %i to %s without replay', async (status, state) => {
    const fetchMock = stubFetch(async () => Response.json({ ok: false, error: 'failure' }, { status }));
    const result = await save();
    expect(result).toMatchObject({ state });
    expect(result).toHaveProperty('error');
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });
});

const rows = Object.entries(baseline).map(([key, value]) => ({
  key, value, scope: 'global', group: 'schedule', label: key, hint: '', applies: 'live', kind: { type: 'time' },
}));

describe('effective timing snapshots', () => {
  it('ignores other scopes and reads even a colliding triple for repair', () => {
    expect(readTiming([...rows, { ...rows[0], scope: 'conversation', value: '10:10' }])).toEqual(baseline);
    expect(readTiming(rows.map(row => row.key === 'backup.time' ? { ...row, value: '03:00' } : row)))
      .toEqual({ ...baseline, 'backup.time': '03:00' });
  });

  it.each([
    { rows: rows.slice(1) },
    { rows: [...rows, rows[0]] },
    { rows: [{ ...rows[0], value: '24:00' }, ...rows.slice(1)] },
    { rows: [...rows.slice(0, 2), { ...rows[2], value: 30 }] },
    { rows: [...rows.slice(0, 2), { ...rows[2], value: '21' }] },
  ])('refuses incomplete or unreliable timing snapshots', ({ rows }) => {
    expect(readTiming(rows)).toBeNull();
  });

  it('resets timing from the effective snapshot without an edit revision', async () => {
    const resetBodies: Record<string, unknown>[] = [];
    vi.stubGlobal('fetch', vi.fn(async (input, init) => {
      const path = String(input);
      if (path === '/api/settings/reset') {
        resetBodies.push(JSON.parse(String(init?.body)));
        return Response.json({
          ok: true,
          setting: 'memory.digest.time',
          value: '03:00',
          revision: 2,
          changed: true,
        });
      }
      if (path === '/api/settings') {
        return Response.json({ ok: true, settings: rows });
      }
      throw new Error(`unexpected request ${path}`);
    }));
    const item = {
      ...rows[0],
      value: '02:00',
      default: '03:00',
      confirm: false,
      editRevision: 'a'.repeat(64),
      applies: 'live',
      label: 'Digest time',
      hint: '',
    } as unknown as SettingItemView;

    const result = await restoreTiming(item, baseline);

    expect(result).toMatchObject({ state: 'committed' });
    expect(resetBodies).toEqual([{ setting: 'memory.digest.time', expectedTiming: baseline }]);
    expect(resetBodies[0]).not.toHaveProperty('expectedRevision');
  });
});
