import { apiRequest } from './client';
import type { DetailedModelRoute } from './config';
import { canonicalMode, MODE_OPTIONS } from '../utils/participationMode';

export interface SnowlumaHealth {
  connected: boolean;
  ready: boolean;
  accountOnline: boolean | null;
  good: boolean | null;
  goodSource: string | null;
  goodError: string | null;
  lastPacketAgoMs: number | null;
  lastPacketKind: string | null;
  silent: boolean;
  degraded: boolean;
  hint: string | null;
}

export interface QuotaBackoffPoolView {
  poolKey: string;
  untilMs: number;
  remainingSecs: number;
  hits: number;
  reason: string;
}

export interface QuotaBackoffStatus {
  active: boolean;
  dailyCapExceeded: boolean;
  untilMs: number | null;
  remainingSecs: number;
  pools: QuotaBackoffPoolView[];
  dailyTokensToday: number;
  dailyTokensCap: number;
  sleepMultiplier: number;
}

export interface StatusDetail {
  mode: string;
  updateAvailable?: string;
  closedAgentPreset?: string;
  role: string | null;
  roleMode: 'silent' | 'active' | null;
  ownerQQ?: number;
  allowGroups?: string[];
  allowPrivate?: string[];
  socialV2Paused: boolean | null;
  activity: string;
  snowluma?: SnowlumaHealth;
  quotaBackoff?: QuotaBackoffStatus;
}

export interface PendingQuestionOption {
  label: string;
}

export interface PendingQuestionItem {
  id?: string;
  question: string;
  options?: PendingQuestionOption[];
}

export interface PendingItem {
  key: string;
  kind: 'question' | 'approval' | 'reminderApproval';
  sessionId?: string;
  toolName?: string | null;
  target?: string;
  message?: string;
  requestId?: string;
  expiresAt?: number;
  status?: string;
  questions?: PendingQuestionItem[];
}

export interface TokenSeriesResponse {
  ok: boolean;
  currency: string;
  symbol: string;
  totals: {
    cost: number;
    tokens: number;
    turns: number;
    steps: number;
  };
}

export interface TokenSummaryResponse {
  ok: boolean;
  currency: string;
  symbol: string;
  totals: {
    cost: number;
    turns: number;
    steps: number;
    conversations: number;
    totalTokens: number;
    cacheHitRate: number;
    avgCostPerTurn: number;
  };
}

export interface SessionEntry {
  key: string;
  sessionId: string;
  owner: boolean;
}

export interface LiveRestartInfo {
  state: 'none' | 'required' | 'unknown';
  reason: string;
  serving?: string[];
}

export interface PersistedLiveRestart {
  info: LiveRestartInfo;
  watchdogRunId?: string | null;
}

export const LIVE_RESTART_STORAGE_KEY = 'herLiveRestartRequired';

export function readPersistedLiveRestart(): PersistedLiveRestart | null {
  if (typeof window === 'undefined') return null;
  try {
    const saved = window.sessionStorage.getItem(LIVE_RESTART_STORAGE_KEY);
    if (!saved) return null;
    const parsed = JSON.parse(saved) as PersistedLiveRestart | LiveRestartInfo;
    if ('info' in parsed && parsed.info) {
      return parsed;
    }
    if ('state' in parsed) {
      return { info: parsed };
    }
    return null;
  } catch {
    return null;
  }
}

export function persistLiveRestartBanner(
  info: LiveRestartInfo | null,
  watchdogRunId?: string | null,
): PersistedLiveRestart | null {
  const next: PersistedLiveRestart | null =
    info && info.state === 'required' ? { info, watchdogRunId: watchdogRunId ?? null } : null;
  if (typeof window !== 'undefined') {
    try {
      if (next) {
        window.sessionStorage.setItem(LIVE_RESTART_STORAGE_KEY, JSON.stringify(next));
      } else {
        window.sessionStorage.removeItem(LIVE_RESTART_STORAGE_KEY);
      }
    } catch {
      // Ignore storage failures cleanly.
    }
  }
  return next;
}

export interface ScopeChangeResponse {
  ok: boolean;
  conversation: string;
  action: 'admit' | 'remove';
  changed: string[];
  revoked: string[];
  liveRestart: LiveRestartInfo;
  scope: {
    notAllowed: string[];
    notServed: string[];
  };
}

export interface WakeConfigSnapshot {
  mode?: string;
  infinite?: boolean;
  sleepUntil?: string | null;
  confirmedAt?: number;
  noActionCount?: number;
  triggers?: Record<string, unknown>;
}

export interface ConversationSummaryItem {
  key: string;
  wakeConfig: WakeConfigSnapshot;
  unreadCount: number;
  recentCount: number;
  lastWakeReason: string | null;
  lastAiReplyAt: number;
  noActionCount: number;
}

export interface ConversationStateDetail {
  ok: boolean;
  key: string;
  wakeConfig: WakeConfigSnapshot;
  wakeSafety: {
    hard: boolean;
    timed: boolean;
    soft: boolean;
    guaranteed: boolean;
    stale: boolean;
  };
  unreadCount: number;
  recentCount: number;
  lastWakeReason: string | null;
  lastAiReplyAt: number;
}

export interface SendOutboxBatch {
  batchId: string;
  key: string;
  createdAt: number;
  total: number;
  sent: number;
  unknown: number[];
  pending: number[];
  items: {
    idx: number;
    state: string;
    text: string;
    messageId?: number | null;
    verified?: boolean;
  }[];
}

export interface TurnRecord {
  turnId: string;
  code?: string;
  key: string;
  backend?: string;
  reason?: string;
  state: string;
  sessionId?: string;
  beganAt?: number;
  endedAt?: number | null;
  pauseReason?: string | null;
  pauseDetail?: string | null;
  pausedAt?: number | null;
  resolution?: string | null;
  sends?: {
    batchId: string;
    total: number;
    sent: number;
    unknown: number[];
    pending: number[];
  }[];
}

export interface PausedTurnSummary {
  turnId: string;
  code?: string;
  key: string;
  reason: string;
  detail?: string | null;
}

export interface TurnsResponse {
  turns: TurnRecord[];
  paused: PausedTurnSummary[];
  pausedCount: number;
}

export interface InboundGap {
  id: number;
  conversation: string;
  fromMs: number;
  toMs: number;
  status: string;
  reason?: string;
  detail?: string;
  recoveredCount: number;
  openedMs: number;
  updatedMs: number;
  attempts: number;
}

export interface InboundGapsResponse {
  stages: Record<string, number>;
  duplicates: number;
  interrupted: string[];
  unresolvedGapCount: number;
  unresolvedGaps: InboundGap[];
  gaps: InboundGap[];
}

export interface PersonaListResponse {
  ok: boolean;
  default: string | null;
  overrides: Record<string, string>;
  rebriefDue?: string[];
  personas: {
    id: string;
    name: string;
    activeVersion: number | null;
    latestVersion: number | null;
    pendingVersions: number[];
  }[];
}

export type AutomaticVisualInputStatus = 'enabled' | 'disabled' | 'globalDisabled' | 'ineligibleRoute' | 'unavailable';

export interface ConversationSettingsListResponse {
  ok: boolean;
  note: string;
  storeError?: string;
  editRevisions?: Record<string, Record<string, string>>;
  settings: {
    key: string;
    scope: string;
    group: string;
    label: string;
    hint: string;
    applies: string;
    default: unknown;
    global: string;
  }[];
  conversations: {
    conversation: string;
    admitted: boolean;
    automaticVisualInputStatus?: AutomaticVisualInputStatus;
    settings: Record<string, { stored: unknown; storedNone?: boolean; value: unknown }>;
  }[];
}

export interface ModelRoutesResponse {
  ok: boolean;
  setting: string;
  firstRoute: string | null;
  error?: string;
  routes: (DetailedModelRoute & {
    reasoningEffort: string | null;
    retry429: boolean;
    health: { state: 'ok' | 'failed' | 'unknown'; since?: number; class?: string };
  })[];
  allFailed: boolean;
  healthError?: string;
  storeError?: string;
  conversations: {
    conversation: string;
    admitted: boolean;
    stored: string | null;
    storedNone?: boolean;
    route: string | null;
    inChain: boolean;
    order: string[];
  }[];
}

export async function fetchStatusDetail(): Promise<StatusDetail> {
  const status = await apiRequest<StatusDetail>('/api/status', { method: 'GET' });
  return { ...status, ...normalizeModeSelection(status) };
}

export interface ModeSelection {
  mode: string;
  closedAgentPreset: string;
}

function normalizeModeSelection(status: unknown): ModeSelection {
  const value = status && typeof status === 'object'
    ? status as { mode?: unknown; closedAgentPreset?: unknown }
    : {};
  if (typeof value.mode !== 'string' || !value.mode.trim() ||
      (value.closedAgentPreset !== undefined && typeof value.closedAgentPreset !== 'string')) {
    throw new Error('参与状态不可用');
  }
  return { mode: canonicalMode(value.mode), closedAgentPreset: value.closedAgentPreset ?? '' };
}

export function selectionOf(status: StatusDetail): ModeSelection {
  return normalizeModeSelection(status);
}

export function sameSelection(a: ModeSelection, b: ModeSelection): boolean {
  return a.mode === b.mode && a.closedAgentPreset === b.closedAgentPreset;
}

export async function saveMode(next: ModeSelection, expected: ModeSelection | 'retired'): Promise<ModeSelection> {
  const mode = canonicalMode(next.mode);
  if (!MODE_OPTIONS.some(option => option.value === mode)) throw new Error('请选择支持的参与模式');
  const response = await apiRequest<unknown>('/api/mode', {
    method: 'POST',
    body: expected === 'retired'
      ? { mode, expected: { retired: true } }
      : mode === 'closed-agent'
        ? { mode, closedAgentPreset: next.closedAgentPreset, expected }
        : { mode, expected },
  });
  return normalizeModeSelection(response);
}

export async function saveRoleMode(
  mode: 'silent' | 'active',
  expected: 'silent' | 'active',
): Promise<{ ok: boolean; roleMode: 'silent' | 'active' }> {
  return apiRequest('/api/role-mode', {
    method: 'POST',
    body: { mode, expected },
  });
}

export async function saveSocialV2Activity(
  paused: boolean,
  expected: boolean,
): Promise<{ ok: boolean; paused: boolean }> {
  return apiRequest('/api/socialV2/activity', {
    method: 'POST',
    body: { paused, expected },
  });
}

export interface PendingQueue {
  pending: PendingItem[];
  sources: { interactions: boolean; reminders: boolean };
}

export function pendingIdentity(item: PendingItem): string {
  return JSON.stringify([item.kind, item.key, item.sessionId, item.requestId]);
}

export function withoutExpiredQuestions(queue: PendingQueue): PendingQueue {
  const now = Date.now();
  const pending = queue.pending.filter(item => item.kind !== 'question' || (item.expiresAt ?? 0) > now);
  return pending.length === queue.pending.length ? queue : { ...queue, pending };
}

export async function fetchPendingDetailed(): Promise<PendingQueue> {
  const { pending, sources } = await apiRequest<PendingQueue>('/api/pending', { method: 'GET' });
  if (!Array.isArray(pending) || typeof sources?.interactions !== 'boolean' ||
      typeof sources.reminders !== 'boolean' || !(sources.interactions || sources.reminders)) {
    throw new Error('待处理队列不可用');
  }
  const identities = new Set<string>();
  for (const item of pending) {
    const reminder = item?.kind === 'reminderApproval' || (item?.kind === 'approval' &&
      (item.toolName === 'reminder_create' || item.toolName === 'reminder_change'));
    if (typeof item?.key !== 'string' || !item.key.trim() ||
        !['approval', 'reminderApproval', 'question'].includes(item.kind) ||
        !(reminder ? sources.reminders : sources.interactions)) {
      throw new Error('待处理项来源未确认');
    }
    if (item.kind === 'question') {
      const id = pendingIdentity(item);
      if (typeof item.requestId !== 'string' || !item.requestId.trim() ||
          typeof item.sessionId !== 'string' || !item.sessionId.trim() ||
          !Number.isSafeInteger(item.expiresAt) || identities.has(id) ||
          !Array.isArray(item.questions) || !item.questions.length || item.questions.some(q =>
            typeof q?.question !== 'string' || !q.question.trim() ||
            (q.options !== undefined && (!Array.isArray(q.options) || q.options.some(o => typeof o?.label !== 'string'))))) {
        throw new Error('待答问题信息不完整');
      }
      identities.add(id);
    }
  }
  return { pending, sources };
}

export async function fetchTokenSeries24h(): Promise<TokenSeriesResponse> {
  return apiRequest<TokenSeriesResponse>('/api/tokens/series?hours=24&buckets=24', {
    method: 'GET',
  });
}

export async function fetchTokenSummary(): Promise<TokenSummaryResponse> {
  return apiRequest<TokenSummaryResponse>('/api/tokens/summary?limit=50', { method: 'GET' });
}

export async function fetchAllStates(): Promise<{ conversations: ConversationSummaryItem[] }> {
  const res = await apiRequest<{ conversations?: ConversationSummaryItem[] }>(
    '/api/socialV2/states',
    { method: 'GET' },
  );
  return { conversations: Array.isArray(res.conversations) ? res.conversations : [] };
}

export async function fetchSessions(): Promise<{
  sessions: SessionEntry[];
}> {
  const res = await apiRequest<{
    sessions?: SessionEntry[];
  }>('/api/sessions', { method: 'GET' });
  return {
    sessions: Array.isArray(res.sessions) ? res.sessions : [],
  };
}

export async function clearConversationHistory(key: string): Promise<{ ok: boolean; key: string }> {
  return apiRequest('/api/session/clear-history', {
    method: 'POST',
    body: { key, confirm: true },
  });
}

export async function resetSession(key: string): Promise<{ ok: boolean; archived: string }> {
  return apiRequest('/api/session/reset', {
    method: 'POST',
    body: { key },
  });
}

export async function changeConversationScope(
  conversation: string,
  action: 'admit' | 'remove',
  confirm: boolean,
): Promise<ScopeChangeResponse> {
  return apiRequest<ScopeChangeResponse>('/api/conversations/scope', {
    method: 'POST',
    body: { conversation, action, confirm },
  });
}

export async function triggerWatchdogTask(): Promise<{
  ok: boolean;
  runId?: string;
  state?: string;
  duplicate?: boolean;
}> {
  return apiRequest('/api/schedule/system:watchdog/run', {
    method: 'POST',
    body: { requestId: `ui-watchdog-${Date.now()}`, confirm: true },
  });
}

export async function fetchConversationState(key: string): Promise<ConversationStateDetail> {
  return apiRequest<ConversationStateDetail>(
    `/api/socialV2/state?key=${encodeURIComponent(key)}`,
    { method: 'GET' },
  );
}

export async function wakeConversation(
  key: string,
  reason = 'admin',
): Promise<{ ok: boolean; reason: string; firstWake: boolean }> {
  return apiRequest('/api/socialV2/wake', {
    method: 'POST',
    body: { key, reason },
  });
}

export async function fetchInitialPrompt(key: string): Promise<{
  ok: boolean;
  exists: boolean;
  text: string;
  maxChars: number;
  writable: boolean;
}> {
  return apiRequest(`/api/socialV2/initial-prompt?key=${encodeURIComponent(key)}`, {
    method: 'GET',
  });
}

export async function saveInitialPrompt(key: string, text: string): Promise<{ ok: boolean }> {
  return apiRequest('/api/socialV2/initial-prompt', {
    method: 'POST',
    body: { key, text },
  });
}

export async function fetchSendOutbox(
  key: string,
): Promise<{ ok: boolean; batches: SendOutboxBatch[] }> {
  return apiRequest(`/api/socialV2/send-outbox?key=${encodeURIComponent(key)}`, {
    method: 'GET',
  });
}

export async function fetchTurns(): Promise<TurnsResponse> {
  return apiRequest<TurnsResponse>('/api/turns', { method: 'GET' });
}

export async function resolveTurn(
  turnId: string,
  action: 'abandon' | 'retry',
  confirm = false,
): Promise<{ ok: boolean }> {
  return apiRequest('/api/turns/resolve', {
    method: 'POST',
    body: confirm ? { turnId, action, confirm: true } : { turnId, action },
  });
}

export async function fetchInboundGaps(): Promise<InboundGapsResponse> {
  return apiRequest<InboundGapsResponse>('/api/inbound/gaps', { method: 'GET' });
}

export async function retryInboundGaps(conversation: string): Promise<{ ok: boolean; reset: number }> {
  return apiRequest('/api/inbound/gaps/retry', {
    method: 'POST',
    body: { conversation },
  });
}

export async function fetchPersonasList(): Promise<PersonaListResponse> {
  return apiRequest<PersonaListResponse>('/api/personas', { method: 'GET' });
}

export async function assignConversationPersona(
  conversation: string,
  persona: string | null,
): Promise<{
  ok: boolean;
  rebriefed?: string[];
  rebriefFailed?: { conversation?: string; error?: string }[];
}> {
  return apiRequest('/api/personas/assign', {
    method: 'POST',
    body: { conversation, persona },
  });
}

export interface SettingsHistoryEntry {
  entry: number | string;
  atMs: number;
  setting: string;
  conversation?: string | null;
  old: unknown;
  oldStoredNone?: boolean;
  new: unknown;
  newStoredNone?: boolean;
  source?: string;
  actor?: string;
}

export async function fetchConversationSettingsHistory(
  conversation: string,
): Promise<{ ok: boolean; entries: SettingsHistoryEntry[] }> {
  return apiRequest(
    `/api/settings/history?conversation=${encodeURIComponent(conversation)}`,
    { method: 'GET' },
  );
}

export async function undoSetting(
  entry: number | string,
): Promise<{ ok: boolean }> {
  return apiRequest('/api/settings/undo', {
    method: 'POST',
    body: { entry },
  });
}

export async function fetchConversationSettings(): Promise<ConversationSettingsListResponse> {
  return apiRequest<ConversationSettingsListResponse>('/api/settings/conversations', {
    method: 'GET',
  });
}

export async function fetchModelRoutes(): Promise<ModelRoutesResponse> {
  return apiRequest<ModelRoutesResponse>('/api/settings/models', { method: 'GET' });
}

export type ConversationSettingKey =
  | 'conversation.route'
  | 'conversation.search'
  | 'conversation.temporary'
  | 'conversation.automaticVisualInput'
  | 'conversation.voiceTranscription'
  | 'conversation.voiceTts'
  | 'conversation.forwardLongReplies';

export async function setConversationSetting(
  conversation: string,
  setting: ConversationSettingKey,
  value: unknown,
  expectedRevision?: string,
): Promise<{ ok: boolean }> {
  return apiRequest('/api/settings/conversation/set', {
    method: 'POST',
    body: { conversation, setting, value, expectedRevision },
  });
}

export async function resetConversationSetting(
  conversation: string,
  setting: ConversationSettingKey,
  expectedRevision?: string,
): Promise<{ ok: boolean }> {
  return apiRequest('/api/settings/conversation/reset', {
    method: 'POST',
    body: { conversation, setting, expectedRevision },
  });
}
