import { afterEach, describe, expect, it, vi } from 'vitest';
import { saveTiming } from './scheduleTiming';

type Applied = { setting: string; value: unknown; revision: unknown; changed?: unknown };
const save = () => saveTiming({ 'memory.digest.time': '02:17', 'memory.digest.checkMinute': 11 });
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
