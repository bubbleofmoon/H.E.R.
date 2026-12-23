import { beforeEach, expect, it, vi } from 'vitest';
import { ApiRequestError, apiRequest, fetchSettingsList, sessionRevisionNow, type SettingItemView } from './client';
import { applyRouteEdits, previewRouteEdits, type RouteEdit, type RoutePlan } from './routeEdits';

vi.mock('./client', async (importOriginal) => ({
  ...(await importOriginal<typeof import('./client')>()),
  apiRequest: vi.fn(), fetchSettingsList: vi.fn(), sessionRevisionNow: vi.fn(() => 1),
}));

const rev = 'a'.repeat(64), nextRev = 'b'.repeat(64), prop = 'c'.repeat(64);
const row = (key: string, value: unknown, routeRevision = rev) => ({ key, value, routeRevision } as SettingItemView);
const modelEdit: RouteEdit = { key: 'harness.model', value: 'm2', baseline: row('harness.model', 'm1') };
const previewResult = { ok: true, routeRevision: rev, proposalRevision: prop, beforeCount: 1, afterCount: 1, repairInvalidList: false, losesLastModel: false, decisionEffect: 'unchanged', decisionMissing: false };
const receipt = { ok: true, proposalRevision: prop, applied: [{ setting: 'harness.model', changed: true, revision: 2 }] };
type Lists = Awaited<ReturnType<typeof fetchSettingsList>>;
const live = (value: unknown = 'm2', revision = nextRev): Lists => ({ ok: true,
  settings: [row('harness.routes', ['r1'], revision), row('harness.model', value, revision), row('harness.decision.route', null, revision)] });
const plan = (): RoutePlan => ({ ...previewResult, decisionEffect: 'unchanged', settings: { 'harness.model': 'm2' }, session: 1, description: null });
beforeEach(() => {
  vi.clearAllMocks();
  vi.mocked(sessionRevisionNow).mockReset().mockReturnValue(1);
});
it('previews only edited settings under the captured group revision', async () => {
  vi.mocked(apiRequest).mockResolvedValueOnce(previewResult);
  const result = await previewRouteEdits([modelEdit]);
  expect(apiRequest).toHaveBeenCalledWith('/api/settings/routes/preview', { method: 'POST', body: { settings: { 'harness.model': 'm2' }, expectedRevision: rev } });
  expect(result).toMatchObject({ routeRevision: rev, proposalRevision: prop, settings: { 'harness.model': 'm2' }, description: null });
});
const badPreviews: Array<[string, unknown]> = [
  ['missing revision', { ...previewResult, proposalRevision: undefined }], ['bad revision', { ...previewResult, proposalRevision: 'A'.repeat(64) }],
  ['wrong group revision', { ...previewResult, routeRevision: nextRev }], ['bad count', { ...previewResult, beforeCount: -1 }],
  ['bad decision effect', { ...previewResult, decisionEffect: 'other' }], ['inconsistent model flag', { ...previewResult, losesLastModel: true }],
  ['bad repair option', { ...previewResult, repairInvalidList: 'no' }], ['bad decision flag', { ...previewResult, decisionMissing: null }],
  ['non-object', null],
];
it.each(badPreviews)('rejects malformed preview response: %s', async (_name, response) => {
  vi.mocked(apiRequest).mockResolvedValueOnce(response);
  await expect(previewRouteEdits([modelEdit])).rejects.toThrow();
});
const badProposals: Array<[string, RouteEdit[]]> = [
  ['empty edits', []], ['duplicate keys', [modelEdit, modelEdit]],
  ['mixed revisions', [modelEdit, { ...modelEdit, key: 'harness.routes', baseline: row('harness.routes', [], nextRev) }]],
  ['stale revision', [{ ...modelEdit, baseline: row('harness.model', 'm1', 'bad') }]],
];
it.each(badProposals)('rejects invalid proposals before any API call: %s', async (_name, edits) => {
  await expect(previewRouteEdits(edits)).rejects.toThrow();
  expect(apiRequest).not.toHaveBeenCalled();
});
it('does not apply a preview from another session', async () => {
  vi.mocked(sessionRevisionNow).mockReturnValue(2);
  await expect(applyRouteEdits(plan())).rejects.toThrow();
  expect(apiRequest).not.toHaveBeenCalled();
});
it('applies the proposal and validates the complete receipt', async () => {
  vi.mocked(apiRequest).mockResolvedValueOnce(receipt);
  await expect(applyRouteEdits(plan())).resolves.toBe('committed');
  expect(apiRequest).toHaveBeenCalledWith('/api/settings/routes/apply', { method: 'POST', body: { settings: { 'harness.model': 'm2' }, expectedRevision: rev, confirm: true, proposalRevision: prop } });
  expect(fetchSettingsList).not.toHaveBeenCalled();
});
const badReceipts: Array<[string, unknown]> = [
  ['duplicate receipt', { ...receipt, applied: [{ ...receipt.applied[0] }, { ...receipt.applied[0] }] }],
  ['missing receipt', { ...receipt, applied: [] }],
  ['tampered proposal', { ...receipt, proposalRevision: 'd'.repeat(64) }],
  ['malformed receipt', { ...receipt, applied: [{ setting: 'harness.model', changed: 'yes', revision: -1 }] }],
];
it.each(badReceipts)('recovers after invalid receipt: %s', async (_name, response) => {
  vi.mocked(apiRequest).mockResolvedValueOnce(response);
  vi.mocked(fetchSettingsList).mockResolvedValueOnce(live());
  await expect(applyRouteEdits(plan())).resolves.toBe('verified');
  expect(apiRequest).toHaveBeenCalledTimes(1); expect(fetchSettingsList).toHaveBeenCalledTimes(1);
});
it('recovers a lost response through readback without replaying apply', async () => {
  vi.mocked(apiRequest).mockRejectedValueOnce(new Error('lost'));
  vi.mocked(fetchSettingsList).mockResolvedValueOnce(live());
  await expect(applyRouteEdits(plan())).resolves.toBe('verified');
  expect(apiRequest).toHaveBeenCalledTimes(1); expect(fetchSettingsList).toHaveBeenCalledTimes(1);
});
it('rejects definite apply failures without readback', async () => {
  const stale = new ApiRequestError(409, 'stale');
  vi.mocked(apiRequest).mockRejectedValueOnce(stale);
  await expect(applyRouteEdits(plan())).rejects.toBe(stale);
  expect(fetchSettingsList).not.toHaveBeenCalled();
});
const badReadbacks: Array<[string, () => Promise<Lists>]> = [
  ['readback failure', () => Promise.reject(new Error('offline'))],
  ['old revision', () => Promise.resolve(live('m2', rev))],
  ['wrong model', () => Promise.resolve(live('m3'))],
];
it.each(badReadbacks)('rejects uncertain readback: %s', async (_name, readback) => {
  vi.mocked(apiRequest).mockRejectedValueOnce(new Error('lost'));
  vi.mocked(fetchSettingsList).mockImplementationOnce(readback);
  await expect(applyRouteEdits(plan())).rejects.toThrow();
  expect(fetchSettingsList).toHaveBeenCalledTimes(1);
});
it('rejects when the session changes before the apply reply', async () => {
  let session = 1; vi.mocked(sessionRevisionNow).mockImplementation(() => session);
  vi.mocked(apiRequest).mockImplementationOnce(async () => { session = 2; return receipt; });
  await expect(applyRouteEdits(plan())).rejects.toThrow(); expect(fetchSettingsList).not.toHaveBeenCalled();
});
it('rejects when the session changes during a lost-reply readback', async () => {
  let session = 1; vi.mocked(sessionRevisionNow).mockImplementation(() => session);
  vi.mocked(apiRequest).mockRejectedValueOnce(new Error('lost'));
  vi.mocked(fetchSettingsList).mockImplementationOnce(async () => { session = 2; return live(); });
  await expect(applyRouteEdits(plan())).rejects.toThrow();
  expect(apiRequest).toHaveBeenCalledTimes(1); expect(fetchSettingsList).toHaveBeenCalledTimes(1);
});
it.each([true, false])('verifies normalized options and ordering on a lost reply (%s)', async (preserve) => {
  const routes = [{id: 'a', model: 'm', retry429: false}, {id: 'b', model: 'm2', pool: 'other'}];
  const actual = routes.map(item => ({reasoningEffort: null, maxOutputTokens: 4096, ...item, retry429: item.retry429 ?? true}));
  const snapshot = live();
  snapshot.settings[0].value = preserve ? actual : actual.reverse();
  vi.mocked(apiRequest).mockRejectedValueOnce(new Error('lost'));
  vi.mocked(fetchSettingsList).mockResolvedValueOnce(snapshot);
  const pending = applyRouteEdits({ ...plan(), settings: { 'harness.routes': routes } });
  if (preserve) await expect(pending).resolves.toBe('verified');
  else await expect(pending).rejects.toThrow();
  expect(apiRequest).toHaveBeenCalledTimes(1);
});
