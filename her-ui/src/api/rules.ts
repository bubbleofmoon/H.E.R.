import { apiRequest } from './client';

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

export function fetchRules(): Promise<RulesListResponse> {
  return apiRequest<RulesListResponse>('/api/rules', { method: 'GET' });
}

export function toggleRule(payload: {
  id: string;
  enabled: boolean;
  confirm?: boolean;
}): Promise<RuleToggleResponse> {
  return apiRequest<RuleToggleResponse>('/api/rules/toggle', {
    method: 'POST',
    body: payload,
  });
}
