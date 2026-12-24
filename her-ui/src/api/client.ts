import type { Timing } from './scheduleTiming';

export interface AuthStatusResponse {
  ok: boolean;
  passwordSet: boolean;
  authenticated: boolean;
  authKind: 'browser' | 'desktop' | 'machine' | null;
  canonicalOrigin?: string;
  tokenFile?: string;
  requirePasswordLocally?: boolean;
  consecutiveFailures?: number;
  retryAfterMs?: number;
  retryAfterSeconds?: number;
  error?: string;
}

export interface ApiErrorPayload {
  ok: false;
  error?: string;
  passwordSet?: boolean;
  consecutiveFailures?: number;
  retryAfterMs?: number;
  retryAfterSeconds?: number;
}

export class ApiRequestError extends Error {
  status: number;
  payload: Record<string, unknown>;

  constructor(status: number, message: string, payload: Record<string, unknown> = {}) {
    super(message);
    this.status = status;
    this.payload = payload;
  }
}

export interface SettingItemView {
  key: string;
  scope?: string;
  label: string;
  hint: string;
  group: string;
  applies: string;
  confirm?: boolean;
  managedBy?: string;
  isSet?: boolean;
  keyCount?: number;
  boundElsewhere?: boolean;
  source?: 'settings' | 'file' | null;
  fallback?: { source?: string; value?: unknown };
  redacted?: boolean;
  overriddenBy?: { source?: string; value?: unknown };
  value?: unknown;
  default?: unknown;
  stored?: unknown;
  editRevision?: string;
  kind: {
    type: string;
    min?: number;
    max?: number;
    maxChars?: number;
    singleLine?: boolean;
    minItems?: number;
    maxItems?: number;
    minBytes?: number;
    maxBytes?: number;
    options?: string[];
    emotions?: string[];
    promptLangs?: string[];
    maxPathChars?: number;
    maxPromptChars?: number;
  };
}

type SearchRestriction = 'route' | 'managed' | 'off';
type SearchProvider = 'auto' | 'deepseek' | 'tavily' | 'bing' | 'responses';

export interface SettingsSearchPolicy {
  mode: SearchRestriction | null;
  automation: SearchRestriction | null;
  provider: SearchProvider | null;
  providerOrder: 'default' | 'explicit' | 'invalid';
  explicitModel: boolean;
  endpointRestricted: boolean;
  maxUsesConfigured: boolean;
}

export interface SettingsResponse {
  searchPolicy?: SettingsSearchPolicy | null;
  ok: boolean;
  settings: SettingItemView[];
  storeError?: string;
}

export interface ConversationStateSummary {
  key: string;
  name?: string;
  phase?: string;
  unread?: number;
  nextWakeAt?: number;
}

type UnauthorizedHandler = () => void;

let onUnauthorized: UnauthorizedHandler | null = null;
let sessionRevision = 0;
const sessionListeners = new Set<() => void>();

export function subscribeSession(listener: () => void): () => void {
  sessionListeners.add(listener);
  return () => { sessionListeners.delete(listener); };
}

export function sessionRevisionNow(): number {
  return sessionRevision;
}

export function getSessionRevision(): number {
  return sessionRevision;
}

// Requests from a prior browser session still reject, but cannot redirect its replacement.
export function markSessionChanged(): void {
  sessionRevision++;
  sessionListeners.forEach(listener => listener());
}

export function setUnauthorizedHandler(handler: UnauthorizedHandler | null): void {
  onUnauthorized = handler;
}

export function isDesktopOrigin(): boolean {
  return (
    typeof window !== 'undefined' &&
    (window.location.hostname === '127.0.0.1' || window.location.hostname === 'localhost')
  );
}

export function captureDesktopTokenFromUrl(): void {
  if (typeof window === 'undefined' || !isDesktopOrigin()) {
    return;
  }
  const url = new URL(window.location.href);
  const queryToken = url.searchParams.get('token');
  if (queryToken) {
    try {
      window.sessionStorage.setItem('consoleToken', queryToken);
      window.localStorage.setItem('consoleToken', queryToken);
    } catch {
      // Storage may be restricted; keep best-effort behavior.
    }
    url.searchParams.delete('token');
    const clean = `${url.pathname}${url.search}${url.hash}`;
    window.history.replaceState(null, '', clean || '/');
  }
}

export function readDesktopBearer(): string {
  if (typeof window === 'undefined' || !isDesktopOrigin()) {
    return '';
  }
  try {
    return (
      window.sessionStorage.getItem('consoleToken') ||
      window.localStorage.getItem('consoleToken') ||
      ''
    );
  } catch {
    return '';
  }
}

export function clearDesktopBearer(): void {
  if (typeof window === 'undefined' || !isDesktopOrigin()) {
    return;
  }
  try {
    window.sessionStorage.removeItem('consoleToken');
    window.localStorage.removeItem('consoleToken');
  } catch {
    // Storage may be restricted; keep best-effort behavior.
  }
}

export const DEFAULT_API_TIMEOUT_MS = 15_000;
export const SLOW_API_TIMEOUT_MS = 60_000;

export async function apiRequest<T = Record<string, unknown>>(
  path: string,
  options: {
    method?: 'GET' | 'POST' | 'PATCH' | 'DELETE';
    body?: unknown;
    skipUnauthorizedRedirect?: boolean;
    quoteNonIntegerNumbers?: boolean;
    timeoutMs?: number;
  } = {},
): Promise<T> {
  const method = options.method ?? (options.body !== undefined ? 'POST' : 'GET');
  const headers: Record<string, string> = {};
  const requestSession = sessionRevision;
  const desktopBearer = readDesktopBearer();
  if (desktopBearer) {
    headers['x-console-token'] = desktopBearer;
  }
  let serialized: string | undefined;
  if (method !== 'GET') {
    headers['content-type'] = 'application/json';
    if (options.body !== undefined) {
      serialized = JSON.stringify(options.body);
    }
  }

  const timeoutMs = options.timeoutMs ?? DEFAULT_API_TIMEOUT_MS;
  const controller = new AbortController();
  let timedOut = false;
  const timer = globalThis.setTimeout(() => {
    timedOut = true;
    controller.abort();
  }, timeoutMs);

  let response: Response;
  let text = '';
  try {
    response = await fetch(path, {
      method,
      headers,
      credentials: 'same-origin',
      body: serialized,
      signal: controller.signal,
    });
    text = await response.text();
  } catch (err) {
    if (timedOut) {
      throw new ApiRequestError(408, '请求超时，请检查本地控制台连接后重试', {
        ok: false,
        timeout: true,
        timeoutMs,
      });
    }
    throw err;
  } finally {
    globalThis.clearTimeout(timer);
  }
  let parsed: Record<string, unknown> = {};
  if (text) {
    const jsonSource = options.quoteNonIntegerNumbers
      ? text.replace(
          /"(?:\\.|[^"\\])*"|-?\d+(?:\.\d+(?:[eE][+-]?\d+)?|[eE][+-]?\d+)/g,
          (match) => (match.startsWith('"') ? match : JSON.stringify(match)),
        )
      : text;
    try {
      parsed = JSON.parse(jsonSource) as Record<string, unknown>;
    } catch {
      parsed = { ok: false, error: text };
    }
  }

  if (response.status === 401 && requestSession === sessionRevision && !options.skipUnauthorizedRedirect && onUnauthorized) {
    const currentPath = typeof window !== 'undefined' ? window.location.pathname : '/';
    if (currentPath !== '/login' && currentPath !== '/setup') {
      onUnauthorized();
    }
  }

  if (!response.ok || parsed.ok === false) {
    const message =
      typeof parsed.error === 'string' && parsed.error
        ? parsed.error
        : `请求失败 (${response.status})`;
    throw new ApiRequestError(response.status, message, parsed);
  }

  return parsed as T;
}

export async function fetchAuthStatus(): Promise<AuthStatusResponse> {
  return apiRequest<AuthStatusResponse>('/api/auth/status', {
    method: 'GET',
    skipUnauthorizedRedirect: true,
  });
}

export async function submitFirstRunSetup(consoleToken: string, password: string): Promise<void> {
  await apiRequest('/api/auth/first-run', {
    method: 'POST',
    body: { consoleToken, password },
    skipUnauthorizedRedirect: true,
  });
  markSessionChanged();
}

export async function submitPasswordLogin(password: string): Promise<void> {
  await apiRequest('/api/auth/login', {
    method: 'POST',
    body: { password },
    skipUnauthorizedRedirect: true,
  });
  markSessionChanged();
}

export async function submitLogout(): Promise<void> {
  await apiRequest('/api/auth/logout', {
    method: 'POST',
    body: {},
    skipUnauthorizedRedirect: true,
  });
  markSessionChanged();
}

export async function fetchConsoleStatus(): Promise<Record<string, unknown>> {
  return apiRequest<Record<string, unknown>>('/api/status', { method: 'GET' });
}

export async function fetchPendingItems(): Promise<{ pending?: unknown[]; items?: unknown[] }> {
  return apiRequest<{ pending?: unknown[]; items?: unknown[] }>('/api/pending', { method: 'GET' });
}

export async function fetchReleaseStatus(): Promise<{ available?: { tag?: string } | null }> {
  return apiRequest<{ available?: { tag?: string } | null }>('/api/releases', { method: 'GET' });
}

export function isRetiredModelSetting(key: string): boolean {
  return key === 'harness.maxSteps' || key === 'harness.maxTokens';
}

export async function fetchSettingsList(): Promise<SettingsResponse> {
  const result = await apiRequest<SettingsResponse>('/api/settings', { method: 'GET' });
  if (!Array.isArray(result.settings)) return result;
  return {
    ...result,
    settings: result.settings.filter(({ key, scope }) =>
      scope === 'global' && !isRetiredModelSetting(key),
    ),
  };
}

const settingWriteChains = new Map<string, Promise<unknown>>();
const activeSettingWrites = new Map<string, number>();

export function isSettingWriteLocked(key: string): boolean {
  return (activeSettingWrites.get(key) ?? 0) > 0;
}

async function runWithSettingWriteLock<T>(key: string, fn: () => Promise<T>): Promise<T> {
  activeSettingWrites.set(key, (activeSettingWrites.get(key) ?? 0) + 1);
  const prev = settingWriteChains.get(key) ?? Promise.resolve();
  const next = prev.catch(() => undefined).then(fn);
  const tracked = next.catch(() => undefined);
  settingWriteChains.set(key, tracked);
  try {
    return await next;
  } catch (error) {
    if (error instanceof ApiRequestError && error.status === 409 && error.payload.code === 'settingsRevisionConflict') {
      throw new ApiRequestError(error.status, '设置已在别处更改。草稿已保留，请核对当前值。', error.payload);
    }
    throw error;
  } finally {
    const remaining = (activeSettingWrites.get(key) ?? 1) - 1;
    if (remaining <= 0) {
      activeSettingWrites.delete(key);
    } else {
      activeSettingWrites.set(key, remaining);
    }
    if (settingWriteChains.get(key) === tracked) {
      settingWriteChains.delete(key);
    }
  }
}

export async function saveSettingValue(
  setting: string,
  value: unknown,
  confirm = false,
  expectedEndpoint?: string,
  expectedRevision?: string,
): Promise<Record<string, unknown>> {
  const body: Record<string, unknown> = confirm
    ? { setting, value, confirm: true }
    : { setting, value };
  if (expectedEndpoint !== undefined) {
    body.expectedEndpoint = expectedEndpoint;
  }
  if (expectedRevision !== undefined) body.expectedRevision = expectedRevision;
  return runWithSettingWriteLock(setting, () =>
    apiRequest('/api/settings/set', {
      method: 'POST',
      body,
    }),
  );
}

export async function resetSettingValue(
  setting: string,
  confirm = false,
  expectedRevision?: string,
  expectedTiming?: Timing,
): Promise<Record<string, unknown>> {
  const body: Record<string, unknown> = confirm ? { setting, confirm: true } : { setting };
  if (expectedRevision !== undefined) body.expectedRevision = expectedRevision;
  if (expectedTiming !== undefined) body.expectedTiming = expectedTiming;
  return runWithSettingWriteLock(setting, () =>
    apiRequest('/api/settings/reset', {
      method: 'POST',
      body,
    }),
  );
}

export async function fetchConversationStates(): Promise<Record<string, unknown>> {
  return apiRequest<Record<string, unknown>>('/api/socialV2/states', { method: 'GET' });
}

export async function fetchQqLoginState(): Promise<{ state?: string }> {
  return apiRequest<{ state?: string }>('/api/qq/login', { method: 'GET' });
}
