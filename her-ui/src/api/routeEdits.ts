import { ApiRequestError, apiRequest, fetchSettingsList, runWithSettingWriteLock, sessionRevisionNow, type SettingItemView } from './client';

const ROUTE_KEYS = ['harness.routes', 'harness.model', 'harness.decision.route'] as const;
const GROUP_KEY = 'harness.routes';
const REVISION = /^[0-9a-f]{64}$/;
const SESSION_CHANGED = '登录会话已变化，请刷新页面后重试。';
const PREVIEW_INVALID = '路由更改预览返回无效数据，未应用任何更改。';
const RECEIPT_UNCERTAIN = '无法确认路由更改是否生效。请刷新页面核对当前设置，不要重复提交。';

export function isRouteKey(key: string): boolean { return (ROUTE_KEYS as readonly string[]).includes(key); }

export type RouteEdit = { key: string; value: unknown; baseline: SettingItemView };

export interface RoutePlan {
  settings: Record<string, unknown>; description: string | null;
  routeRevision: string; proposalRevision: string; session: number;
  repairInvalidList: boolean; losesLastModel: boolean;
  decisionEffect: 'unchanged' | 'lost' | 'restored' | 'changed-model'; decisionMissing: boolean;
}
const isRecord = (value: unknown): value is Record<string, unknown> => typeof value === 'object' && value !== null && !Array.isArray(value);
const isCount = (value: unknown): value is number => typeof value === 'number' && Number.isSafeInteger(value) && value >= 0;
const isDecisionEffect = (value: unknown): value is RoutePlan['decisionEffect'] =>
  value === 'unchanged' || value === 'lost' || value === 'restored' || value === 'changed-model';
const checkSession = (session: number): void => { if (sessionRevisionNow() !== session) throw new Error(SESSION_CHANGED); };

export function sameValue(a: unknown, b: unknown): boolean {
  if (Array.isArray(a) && Array.isArray(b)) return a.length === b.length && a.every((v, i) => sameValue(v, b[i]));
  if (!isRecord(a) || !isRecord(b)) return a === b;
  const keys = Object.keys(a);
  return keys.length === Object.keys(b).length && keys.every((k) => Object.prototype.hasOwnProperty.call(b, k) && sameValue(a[k], b[k]));
}

function settingsFromEdits(edits: RouteEdit[]): { settings: Record<string, unknown>; routeRevision: string } {
  if (edits.length === 0) throw new Error('请至少提交一项路由设置。');
  const settings: Record<string, unknown> = {}; let routeRevision: string | undefined;
  for (const edit of edits) {
    const revision = edit.baseline?.routeRevision;
    if (!isRouteKey(edit.key) || edit.value === undefined || edit.baseline?.key !== edit.key) throw new Error('路由更改请求无效。');
    if (typeof revision !== 'string' || !REVISION.test(revision)) throw new Error('路由设置缺少有效的分组修订，请刷新后重试。');
    if (routeRevision !== undefined && routeRevision !== revision) throw new Error('所选路由设置来自不同修订，请刷新后重试。');
    if (Object.prototype.hasOwnProperty.call(settings, edit.key)) throw new Error('路由更改包含重复的设置项。');
    routeRevision = revision; settings[edit.key] = edit.value;
  }
  return { settings, routeRevision: routeRevision! };
}

function parsePreview(raw: unknown, expectedRevision: string): Omit<RoutePlan, 'settings' | 'description' | 'session'> {
  if (!isRecord(raw) || raw.ok !== true || raw.routeRevision !== expectedRevision) throw new Error(PREVIEW_INVALID);
  const { proposalRevision, beforeCount, afterCount, repairInvalidList, losesLastModel, decisionEffect, decisionMissing } = raw;
  if (typeof proposalRevision !== 'string' || !REVISION.test(proposalRevision) ||
      !isCount(beforeCount) || !isCount(afterCount) ||
      typeof repairInvalidList !== 'boolean' || typeof losesLastModel !== 'boolean' ||
      typeof decisionMissing !== 'boolean' || !isDecisionEffect(decisionEffect) ||
      losesLastModel !== (beforeCount > 0 && afterCount === 0)) throw new Error(PREVIEW_INVALID);
  return { routeRevision: expectedRevision, proposalRevision, repairInvalidList, losesLastModel, decisionEffect, decisionMissing };
}

function describeEffects(plan: Pick<RoutePlan, 'repairInvalidList' | 'losesLastModel' | 'decisionEffect' | 'decisionMissing'>): string | null {
  const parts: string[] = [];
  if (plan.repairInvalidList) parts.push('当前全局路由列表无效，提交后将修复列表。');
  if (plan.losesLastModel) parts.push('提交后将没有可用的对话模型。');
  if (plan.decisionEffect === 'lost') {
    if (!plan.decisionMissing) parts.push('已保存的决策路由将不再匹配，决策调用会暂停。');
  } else if (plan.decisionEffect === 'restored') parts.push('已保存的决策路由将恢复匹配。');
  else if (plan.decisionEffect === 'changed-model') parts.push('决策路由仍然匹配，但将调用不同的模型或协议。');
  if (plan.decisionMissing) parts.push('最终路由列表中缺少已保存的决策路由，决策调用无法匹配。');
  return parts.length ? parts.join('') : null;
}

export async function previewRouteEdits(edits: RouteEdit[]): Promise<RoutePlan> {
  const { settings, routeRevision } = settingsFromEdits(edits);
  const session = sessionRevisionNow();
  return runWithSettingWriteLock(GROUP_KEY, async () => {
    checkSession(session);
    const raw = await apiRequest<unknown>('/api/settings/routes/preview', { method: 'POST', body: { settings, expectedRevision: routeRevision } });
    checkSession(session);
    const preview = parsePreview(raw, routeRevision);
    return { ...preview, settings, description: describeEffects(preview), session };
  });
}

function validateReceipt(raw: unknown, keys: string[], proposalRevision: string): void {
  if (!isRecord(raw) || raw.ok !== true || raw.proposalRevision !== proposalRevision || !Array.isArray(raw.applied)) throw new Error();
  const seen = new Set<string>();
  for (const item of raw.applied) {
    if (!isRecord(item) || typeof item.setting !== 'string' || seen.has(item.setting) || !keys.includes(item.setting) ||
        typeof item.changed !== 'boolean' || !isCount(item.revision)) throw new Error();
    seen.add(item.setting);
  }
  if (seen.size !== keys.length) throw new Error();
}

const isDefiniteRejection = (error: unknown): boolean => error instanceof ApiRequestError && error.status >= 400 && error.status < 500 && error.status !== 408;

// RouteSpec::setting_value supplies defaults and omits optional nulls.
function savedValue(key: string, value: unknown): unknown {
  if (key !== GROUP_KEY || !Array.isArray(value)) return typeof value === 'string' ? value.trim() : value;
  return value.map((row: unknown) => {
    if (!isRecord(row)) return row;
    const normalized: Record<string, unknown> = {
      ...row,
      protocol: row.protocol ?? 'chat_completions',
      reasoningEffort: row.reasoningEffort ?? null,
      maxOutputTokens: row.maxOutputTokens ?? 4096,
      retry429: row.retry429 ?? true,
    };
    for (const field of ['search', 'maxInputTokens', 'pool']) {
      if (normalized[field] === null) delete normalized[field];
    }
    if (typeof row.model === 'string') normalized.model = row.model.trim();
    if (typeof row.pool === 'string') normalized.pool = row.pool.trim();
    return normalized;
  });
}

async function recover(settings: Record<string, unknown>, session: number, originalRevision: string): Promise<'verified'> {
  const fail = (): never => { throw new Error(RECEIPT_UNCERTAIN); };
  checkSession(session);
  const response = await fetchSettingsList().catch(() => null);
  checkSession(session);
  if (!response || !response.ok || response.storeError || !Array.isArray(response.settings)) return fail();
  const items = new Map<string, SettingItemView>();
  for (const item of response.settings) {
    if (!item || typeof item.key !== 'string') return fail();
    if (!isRouteKey(item.key)) continue;
    if (items.has(item.key)) return fail();
    items.set(item.key, item);
  }
  if (items.size !== ROUTE_KEYS.length) return fail();
  const groupRevision = items.get(GROUP_KEY)!.routeRevision;
  if (typeof groupRevision !== 'string' || !REVISION.test(groupRevision) || groupRevision === originalRevision) return fail();
  for (const key of ROUTE_KEYS) {
    const live = items.get(key)!;
    if (live.routeRevision !== groupRevision || live.redacted) return fail();
  }
  for (const key of Object.keys(settings)) {
    const live = items.get(key);
    if (!live || !Object.prototype.hasOwnProperty.call(live, 'value') || !sameValue(savedValue(key, live.value), savedValue(key, settings[key]))) return fail();
  }
  return 'verified';
}

export async function applyRouteEdits(plan: RoutePlan): Promise<'committed' | 'verified'> {
  const { settings, routeRevision, session } = plan;
  const keys = Object.keys(settings);
  checkSession(session);
  return runWithSettingWriteLock(GROUP_KEY, async () => {
    checkSession(session);
    let raw: unknown;
    try {
      raw = await apiRequest<unknown>('/api/settings/routes/apply', { method: 'POST', body: { settings, expectedRevision: routeRevision, confirm: true, proposalRevision: plan.proposalRevision } });
    } catch (error) {
      if (!isDefiniteRejection(error)) return recover(settings, session, routeRevision);
      checkSession(session);
      throw error;
    }
    checkSession(session);
    try { validateReceipt(raw, keys, plan.proposalRevision); } catch { return recover(settings, session, routeRevision); }
    return 'committed';
  });
}
