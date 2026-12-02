import { apiRequest } from './client';

export type RuleCategory = 'redLine' | 'triggered' | 'boundary';

export interface RuleAuditSummary {
  id?: number;
  ts?: number;
  setting?: string;
  actor?: string;
  source?: string;
  oldValue?: unknown;
  newValue?: unknown;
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
  recentAudit: RuleAuditSummary[];
}

export interface RuleToggleResponse {
  ok: boolean;
  id: string;
  enabled: boolean;
  changed: boolean;
  revision?: number;
  rule: RuleEntryView;
  mirrorError?: string;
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
