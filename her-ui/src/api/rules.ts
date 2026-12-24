import { apiRequest, getSessionRevision } from './client';

export type RuleCategory = 'redLine' | 'triggered' | 'boundary';

export interface RuleAuditSummary {
  entry: number;
  atMs: number;
  scope: 'global';
  setting: string;
  actor: string;
  source: string;
  old: boolean | null;
  oldStoredNone: boolean;
  new: boolean | null;
  newStoredNone: boolean;
}

export interface RuleEntryView {
  id: string;
  category: RuleCategory;
  label: string;
  description: string;
  enabled: boolean;
  effectiveEnabled?: boolean;
  dependencyNote?: string | null;
  default: boolean;
  requiresConfirm: boolean;
  lastAudit: RuleAuditSummary | null;
}

export interface RulesListResponse {
  ok: boolean;
  rules: RuleEntryView[];
  historyAvailable: boolean;
  recentAudit: RuleAuditSummary[];
}

export interface RuleToggleResponse {
  ok: boolean;
  id: string;
  enabled: boolean;
  changed: boolean;
  revision?: number;
  historyAvailable: boolean;
  rule: RuleEntryView;
}

function validRule(rule: RuleEntryView) {
  return typeof rule?.id === 'string' && rule.id.length > 0 &&
    ['redLine', 'triggered', 'boundary'].includes(rule.category) &&
    typeof rule.label === 'string' && typeof rule.description === 'string' &&
    typeof rule.enabled === 'boolean' && typeof rule.default === 'boolean' &&
    typeof rule.requiresConfirm === 'boolean' &&
    (rule.effectiveEnabled === undefined || typeof rule.effectiveEnabled === 'boolean') &&
    (rule.dependencyNote == null || typeof rule.dependencyNote === 'string');
}

function validValue(value: boolean | null, storedNone: boolean) {
  return typeof storedNone === 'boolean' && (value === null || (!storedNone && typeof value === 'boolean'));
}

function validAudit(row: RuleAuditSummary) {
  return row?.scope === 'global' && Number.isSafeInteger(row.entry) && Number.isSafeInteger(row.atMs) &&
    typeof row.setting === 'string' && typeof row.actor === 'string' && typeof row.source === 'string' &&
    validValue(row.old, row.oldStoredNone) && validValue(row.new, row.newStoredNone);
}

let pendingToggle: Promise<RuleToggleResponse> | null = null;

export async function fetchRules(): Promise<RulesListResponse> {
  // A new mount must observe the outcome even when the previous page no longer exists.
  const session = getSessionRevision();
  if (pendingToggle) await Promise.allSettled([pendingToggle]);
  if (session !== getSessionRevision()) throw new Error('浏览器会话已变化');
  const result = await apiRequest<RulesListResponse>('/api/rules', { method: 'GET' });
  const { rules, recentAudit } = result;
  if (result.ok !== true || !Array.isArray(rules) || !rules.every(validRule)) {
    throw new Error('规则集数据不可用');
  }
  const ids = new Set(rules.map(rule => rule.id));
  if (ids.size !== rules.length) throw new Error('规则集包含重复项');
  if (result.historyAvailable === true && Array.isArray(recentAudit) && recentAudit.length <= 20 &&
      recentAudit.every(row => validAudit(row) && ids.has(row.setting)) &&
      rules.every(rule => rule.lastAudit === null ||
        (validAudit(rule.lastAudit) && rule.lastAudit.setting === rule.id))) return result;
  return { ok: true, rules: rules.map(rule => ({ ...rule, lastAudit: null })), historyAvailable: false, recentAudit: [] };
}

export async function toggleRule(payload: {
  id: string;
  enabled: boolean;
  confirm?: boolean;
}): Promise<RuleToggleResponse> {
  if (pendingToggle) throw new Error('已有规则正在保存');
  pendingToggle = apiRequest<RuleToggleResponse>('/api/rules/toggle', { method: 'POST', body: payload });
  try {
    const result = await pendingToggle;
    if (result.ok !== true || result.id !== payload.id || result.enabled !== payload.enabled ||
        !validRule(result.rule) || result.rule.id !== payload.id || result.rule.enabled !== payload.enabled) {
      throw new Error('未能核实保存结果，请刷新规则');
    }
    return result;
  } finally {
    pendingToggle = null;
  }
}
