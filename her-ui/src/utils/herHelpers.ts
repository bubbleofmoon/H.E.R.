import { type KeyboardEvent as ReactKeyboardEvent, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { apiRequest, ApiRequestError, sessionRevisionNow, fetchSettingsList, isSettingWriteLocked, resetSettingValue, saveSettingValue, SettingItemView } from '../api/client';
import { applyRouteEdits, isRouteKey, previewRouteEdits, type RoutePlan } from '../api/routeEdits';
import { useConsole, usePageEditor } from '../stores/consoleStore';
import { formatErrorMessage } from './format';
import {
  containsRedactedMarker,
  parseSafePositiveIntToken,
  unicodeScalarLength,
  utf8ByteLength,
  validateSettingDraft,
} from './settingValidation';

export { unicodeScalarLength, utf8ByteLength };

export function normalizeEndpointDraftValue(
  item: Pick<SettingItemView, 'key' | 'kind'> | undefined,
  rawValue: unknown,
): unknown {
  if (
    (item?.kind.type === 'model endpoint' || item?.key === MODEL_ENDPOINT_KEY) &&
    typeof rawValue === 'string' &&
    rawValue === ''
  ) {
    return null;
  }
  return rawValue;
}

export function parseSettingDraftForSave(item: SettingItemView | undefined, rawValue: unknown): unknown {
  if (!item) return rawValue;
  if (item.kind.type === 'model endpoint' || item.key === MODEL_ENDPOINT_KEY) {
    return normalizeEndpointDraftValue(item, rawValue);
  }
  if (item.kind.type === 'loopback origin' && typeof rawValue === 'string' && rawValue === '') {
    return null;
  }
  if (
    (item.kind.type === 'integer' ||
      item.kind.type === 'number' ||
      item.kind.type === 'probability') &&
    typeof rawValue === 'string'
  ) {
    const trimmed = rawValue.trim();
    if (!trimmed) return rawValue;
    const n = Number(trimmed);
    return Number.isFinite(n) ? n : rawValue;
  }
  if (item.kind.type === 'owner id' && typeof rawValue === 'string') {
    const parsed = parseSafePositiveIntToken(rawValue.trim());
    return parsed !== null ? parsed : rawValue;
  }
  if (item.kind.type === 'route list') {
    let resolved: unknown = rawValue;
    if (typeof rawValue === 'string') {
      const text = rawValue.trim();
      if (!text) {
        throw new Error('请填写完整的路由 JSON 数组（如需清空请使用恢复默认）');
      }
      try {
        resolved = JSON.parse(text);
      } catch {
        throw new Error('路由配置必须是合法的 JSON 数组');
      }
      if (!Array.isArray(resolved)) {
        throw new Error('路由配置顶层必须是 JSON 数组 [...]');
      }
    }
    if (containsRedactedMarker(resolved)) {
      throw new Error('不能提交包含 [REDACTED] 脱敏占位符的路由配置，请填写完整数组');
    }
    return resolved;
  }
  if (item.kind.type === 'id list' && typeof rawValue === 'string') {
    return rawValue
      .split(/[\s,]+/)
      .map((s) => s.trim())
      .filter(Boolean)
      .map((token) => parseSafePositiveIntToken(token) ?? token);
  }
  if (item.kind.type === 'conversation list' && typeof rawValue === 'string') {
    return rawValue
      .split(/[\s,]+/)
      .map((s) => s.trim())
      .filter(Boolean);
  }
  if (item.kind.type === 'route tokens' || item.kind.type === 'emotion refs') {
    let resolved: unknown = rawValue;
    if (typeof rawValue === 'string') {
      const text = rawValue.trim();
      if (!text) {
        throw new Error('请输入合法的 JSON 对象（如 {}）');
      }
      try {
        resolved = JSON.parse(text);
      } catch {
        throw new Error(
          item.kind.type === 'emotion refs'
            ? '情绪参考映射必须是合法的 JSON 对象 {...}'
            : '上下文窗口配置必须是合法的 JSON 对象 {...}',
        );
      }
    }
    if (!resolved || typeof resolved !== 'object' || Array.isArray(resolved)) {
      throw new Error(
        item.kind.type === 'emotion refs'
          ? '情绪参考映射必须是情绪名到参考对象的 JSON 对象 {...}'
          : '上下文窗口配置必须是路由 ID 到整数的 JSON 对象 {...}',
      );
    }
    return resolved;
  }
  if (item.kind.type === 'ordered list' && Array.isArray(rawValue)) {
    return rawValue;
  }
  if (item.kind.type === 'password list' && Array.isArray(rawValue)) {
    return rawValue;
  }
  return rawValue;
}

export function isSettingDraftDirty(item: SettingItemView, draftValue: unknown): boolean {
  if (draftValue === undefined) return false;
  if (item.kind.type === 'password list') {
    return Array.isArray(draftValue) && draftValue.length > 0;
  }
  if (item.redacted && item.kind.type === 'route list') {
    return typeof draftValue === 'string' ? draftValue.trim().length > 0 : true;
  }
  if (item.kind.type === 'route tokens' || item.kind.type === 'emotion refs') {
    try {
      return !settingValuesEqual(parseSettingDraftForSave(item, draftValue), item.value);
    } catch {
      return true;
    }
  }
  if (
    item.kind.type === 'id list' ||
    item.kind.type === 'conversation list' ||
    item.kind.type === 'integer' ||
    item.kind.type === 'number' ||
    item.kind.type === 'probability' ||
    item.kind.type === 'owner id'
  ) {
    return !settingValuesEqual(parseSettingDraftForSave(item, draftValue), item.value);
  }
  return !settingValuesEqual(draftValue, item.value);
}

export interface ExtraDirtySource {
  count: number;
  label: string;
  editIdentity?: object;
  hasValidationErrors?: boolean;
  prepareSave?: () => ((resolvedEndpoint?: string | null) => Promise<void>) | null;
  onSave: (resolvedEndpoint?: string | null) => Promise<void>;
  onDiscard: () => void;
}

export const MODEL_ENDPOINT_KEY = 'harness.apiBaseUrl';
export const MODEL_CREDENTIAL_KEYS = new Set(['harness.apiKey']);

export function canonicalModelEndpoint(url: unknown): string | undefined {
  if (typeof url !== 'string') return undefined;
  const trimmed = url.replace(/\/+$/, '');
  return trimmed.length > 0 ? trimmed : undefined;
}

export function resolveActiveModelEndpoint(
  items: SettingItemView[],
  overrideEndpoint?: unknown,
): string | undefined {
  const endpointItem = items.find((s) => s.key === MODEL_ENDPOINT_KEY);
  const fallback = canonicalModelEndpoint(endpointItem?.fallback?.value);
  if (overrideEndpoint !== undefined) {
    return canonicalModelEndpoint(overrideEndpoint) ?? fallback;
  }
  return canonicalModelEndpoint(endpointItem?.value) ?? fallback;
}

export function utf16Length(value: string): number {
  return value.length;
}

function hasControlOrLineSeparator(value: string): boolean {
  for (let i = 0; i < value.length; i += 1) {
    const code = value.charCodeAt(i);
    if (code <= 0x1f || code === 0x7f || code === 0x2028 || code === 0x2029) {
      return true;
    }
  }
  return false;
}

export function isSingleLineWithin(value: string, maxUnits: number): boolean {
  return !hasControlOrLineSeparator(value) && utf16Length(value) <= maxUnits;
}

export function useLatestCallback<Args extends unknown[], R>(
  fn: (...args: Args) => R,
): (...args: Args) => R {
  const fnRef = useRef(fn);
  useEffect(() => {
    fnRef.current = fn;
  });
  return useCallback((...args: Args) => fnRef.current(...args), []);
}

function normalizeForSettingCompare(value: unknown): unknown {
  if (value === undefined || value === null || value === '') {
    return null;
  }
  if (Array.isArray(value)) {
    return value.map(normalizeForSettingCompare);
  }
  if (typeof value === 'object') {
    const obj = value as Record<string, unknown>;
    const sorted: Record<string, unknown> = {};
    for (const key of Object.keys(obj).sort()) {
      const normalized = normalizeForSettingCompare(obj[key]);
      if (normalized !== null) {
        sorted[key] = normalized;
      }
    }
    return sorted;
  }
  return value;
}

export function settingValuesEqual(a: unknown, b: unknown): boolean {
  return (
    JSON.stringify(normalizeForSettingCompare(a)) ===
    JSON.stringify(normalizeForSettingCompare(b))
  );
}

export async function haveCurrentSettings(items: SettingItemView[]): Promise<boolean> {
  const current = await fetchSettingsList();
  if (!current.ok || current.storeError || !Array.isArray(current.settings)) return false;
  return items.every((prior) => {
    const live = current.settings.find(({ key }) => key === prior.key);
    return live && prior.editRevision === live.editRevision && prior.source === live.source && Boolean(prior.redacted) === Boolean(live.redacted) &&
      settingValuesEqual(prior.stored, live.stored) && settingValuesEqual(prior.value, live.value);
  });
}

export async function requireCurrentSetting(baseline: SettingItemView | undefined): Promise<void> {
  if (!baseline || !await haveCurrentSettings([baseline])) {
    throw new Error('设置已在别处更改或暂不可读取。草稿已保留，请核对当前值。');
  }
}

export function formatSettingWriteError(item: SettingItemView | undefined, error: unknown, fallback: string) {
  if (error instanceof ApiRequestError && error.status === 409) {
    return '设置或模型接口已在别处更改。草稿已保留，请核对当前值。';
  }
  return item?.kind.type === 'password' || item?.kind.type === 'password list'
    ? fallback
    : formatErrorMessage(error, fallback);
}

export async function previewRouteReset(undo?: { entry: number; setting: string }): Promise<{ description: string; revision: string }> {
  const raw = await apiRequest<unknown>(undo ? '/api/settings/routes/undo-preview' : '/api/settings/routes/reset-preview', {
    method: 'POST',
    body: undo ? { entry: undo.entry } : {},
  });
  const invalid = () => new Error('路由预览返回无效数据，未应用更改。');
  if (typeof raw !== 'object' || raw === null || Array.isArray(raw)) throw invalid();
  const record = raw as Record<string, unknown>;
  if (record.ok !== true || record.setting !== (undo?.setting ?? 'harness.routes') ||
      (undo && (record.entry !== undo.entry || typeof record.decisionMissing !== 'boolean'))) throw invalid();
  const { routeRevision, beforeCount, afterCount, repairInvalidList, losesLastModel, decisionEffect } = record;
  const isCount = (value: unknown): value is number =>
    typeof value === 'number' && Number.isSafeInteger(value) && value >= 0;
  if (
    typeof routeRevision !== 'string' ||
    !/^[0-9a-f]{64}$/.test(routeRevision) ||
    !isCount(beforeCount) ||
    !isCount(afterCount) || (!undo && afterCount > 1) ||
    typeof repairInvalidList !== 'boolean' ||
    losesLastModel !== (beforeCount > 0 && afterCount === 0) ||
    (decisionEffect !== 'unchanged' &&
      decisionEffect !== 'lost' &&
      decisionEffect !== 'restored' &&
      decisionEffect !== 'changed-model')
  ) {
    throw invalid();
  }
  const effects = {
    unchanged: '决策路由的匹配状态不变。',
    lost: '已保存的决策路由将不再匹配，决策调用会暂停。',
    restored: '已保存的决策路由将恢复匹配。',
    'changed-model': '决策路由仍然匹配，但将调用不同的模型或协议。',
  };
  const parts = undo ? [
    `只撤销 ${undo.setting} 的第 ${undo.entry} 条变更。可用对话路由从 ${beforeCount} 条变为 ${afterCount} 条。`,
    repairInvalidList ? '撤销会修复无效的路由列表。' : '',
    record.decisionMissing ? '撤销后决策路由无法匹配，决策调用会暂停。' : effects[decisionEffect],
  ] : [
    repairInvalidList ? '当前列表无效，重置将清除无效列表。' : '将清除全局路由列表。',
    `可用对话路由从 ${beforeCount} 条变为 ${afterCount} 条。回退模型和已保存的决策路由 ID 均保留。`,
    effects[decisionEffect],
  ];
  if (losesLastModel) parts.push(undo ? '撤销后将没有可用的对话模型。' : '重置后将没有可用的对话模型。');
  return { description: parts.join(''), revision: routeRevision };
}

export function useSettingsDrafts(
  items: SettingItemView[],
  labelPrefix: string,
  options: {
    manageDirtyBar?: boolean;
    extraDirty?: ExtraDirtySource | null;
    onSettled?: (keys: string[]) => void | Promise<void>;
    activeEndpoint?: string | null;
    checkLiveBaseline?: boolean;
    writeBlocked?: (key: string) => boolean;
  } = {},
) {
  const { resetSetting, openConfirm, pushToast, refreshLiveData, setDirtyEntry, settingsAvailable } = useConsole();
  const [drafts, setDrafts] = useState<Record<string, unknown>>({});
  const [saving, setSaving] = useState(false);
  const savingRef = useRef(false);
  usePageEditor(saving);
  const mountedRef = useRef(true);
  const block = options.writeBlocked;
  const writeBlocked = useLatestCallback((key: string) => block?.(key) ?? false);
  const itemsRef = useRef(items);
  const activeEndpointRef = useRef(options.activeEndpoint);
  const draftRevRef = useRef<Record<string, number>>({});
  const draftBaseRef = useRef<Record<string, SettingItemView>>({});
  const credentialEndpointRef = useRef<string | null>(null);
  const checkLiveBaseline = options.checkLiveBaseline === true;
  const manageDirtyBar = options.manageDirtyBar !== false;
  const extraDirty = options.extraDirty ?? null;
  const extraIdentity = extraDirty?.editIdentity ?? extraDirty;
  const revision = useRef(0);
  useLayoutEffect(() => {
    revision.current++;
  }, [drafts, extraIdentity]);
  const onSettledRef = useRef(options.onSettled);

  // An edit can arrive as soon as a newly loaded control is visible.
  useLayoutEffect(() => {
    itemsRef.current = items;
    activeEndpointRef.current = options.activeEndpoint;
    onSettledRef.current = options.onSettled;
  }, [items, options.activeEndpoint, options.onSettled]);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      if (manageDirtyBar) {
        setDirtyEntry(null);
      }
    };
  }, [manageDirtyBar, setDirtyEntry]);

  const dirtyKeys = useMemo(
    () =>
      Object.entries(drafts)
        .filter(([key, val]) => {
          const item = items.find((s) => s.key === key);
          return !item || isSettingDraftDirty(item, val);
        })
        .map(([key]) => key),
    [drafts, items],
  );

  const validationErrors = useMemo(() => {
    const errors: Record<string, string> = {};
    for (const key of dirtyKeys) {
      const item = items.find((s) => s.key === key);
      if (!item) {
        errors[key] = '设置暂不可用，草稿已保留。';
        continue;
      }
      const err = block?.(key) ? '设置暂不可核实，草稿已保留。' : validateSettingDraft(item, drafts[key]);
      if (err) {
        errors[key] = err;
      }
    }
    return errors;
  }, [dirtyKeys, drafts, items, block]);

  const hasValidationErrors = Object.keys(validationErrors).length > 0 ||
    (checkLiveBaseline && dirtyKeys.length > 0 && !settingsAvailable);

  const setDraft = useCallback((key: string, value: unknown) => {
    const item = itemsRef.current.find((setting) => setting.key === key);
    if ((checkLiveBaseline || isRouteKey(key)) && item) {
      if (!isSettingDraftDirty(item, value)) delete draftBaseRef.current[key];
      else if (!draftBaseRef.current[key]) {
        draftBaseRef.current[key] = item;
        if (MODEL_CREDENTIAL_KEYS.has(key)) {
          credentialEndpointRef.current = activeEndpointRef.current !== undefined
            ? activeEndpointRef.current
            : resolveActiveModelEndpoint(itemsRef.current) ?? null;
        }
      }
    }
    draftRevRef.current[key] = (draftRevRef.current[key] ?? 0) + 1;
    setDrafts((prev) => ({ ...prev, [key]: value }));
  }, [checkLiveBaseline]);

  const getDraftBaseline = useCallback((key: string) => draftBaseRef.current[key], []);

  const clearDraft = useCallback((key: string) => {
    delete draftBaseRef.current[key];
    draftRevRef.current[key] = (draftRevRef.current[key] ?? 0) + 1;
    setDrafts((prev) => {
      if (!(key in prev)) return prev;
      const next = { ...prev };
      delete next[key];
      return next;
    });
  }, []);

  const discardAll = useCallback(() => {
    for (const key of Object.keys(draftRevRef.current)) {
      draftRevRef.current[key] = (draftRevRef.current[key] ?? 0) + 1;
    }
    draftBaseRef.current = {};
    setDrafts({});
  }, []);

  const executeSaveBatch = useCallback(
    async (
      snapshots: {
        key: string;
        value: unknown;
        rev: number;
        confirm: boolean;
        item?: SettingItemView;
        expectedRevision?: string;
        credentialEndpoint?: string | null;
      }[],
      captured?: {
        initialEndpoint: string | null;
        defaultEndpoint: string | null;
        suppressErrorToast?: boolean;
        routePlan?: RoutePlan | null;
      },
    ): Promise<{ saved: number; failed: string[]; resolvedEndpoint?: string | null }> => {
      if (snapshots.length === 0) {
        return { saved: 0, failed: [] };
      }

      const stillCurrentDraft = ({ key, rev }: { key: string; rev: number }) =>
        (draftRevRef.current[key] ?? 0) === rev;
      const routeSnapshots = snapshots.filter(({ key }) => isRouteKey(key));
      const routePlan = captured?.routePlan;
      if (routeSnapshots.some((item) => !stillCurrentDraft(item))) {
        return { saved: 0, failed: ['路由草稿已更新，请重新保存。'] };
      }
      let active = snapshots.filter(stillCurrentDraft);
      if (active.length === 0) return { saved: 0, failed: [] };

      if (checkLiveBaseline) {
        const baselines = active.flatMap(({ key }) =>
          draftBaseRef.current[key] ? [draftBaseRef.current[key]] : [],
        );
        let reason: string | null = null;
        try {
          if (baselines.length !== active.length || !await haveCurrentSettings(baselines)) {
            reason = '设置已在别处更改或暂不可读取。草稿已保留，请核对当前值后重新编辑。';
          }
        } catch {
          reason = '无法验证当前设置。草稿已保留。';
        }
        if (reason) {
          if (!captured?.suppressErrorToast) pushToast(reason, 'warn');
          return { saved: 0, failed: [reason] };
        }
        active = active.filter(stillCurrentDraft);
        if (routeSnapshots.some((snapshot) => !stillCurrentDraft(snapshot))) {
          const reason = '路由草稿已更新，请重新保存。';
          if (!captured?.suppressErrorToast) pushToast(reason, 'warn');
          return { saved: 0, failed: [reason] };
        }
        if (active.length === 0) return { saved: 0, failed: [] };
      }

      const saveOne = async ({
        key,
        value,
        rev,
        confirm,
        item,
        expectedEndpoint,
        expectedRevision,
      }: {
        key: string;
        value: unknown;
        rev: number;
        confirm: boolean;
        item?: SettingItemView;
        expectedEndpoint?: string;
        expectedRevision?: string;
      }) => {
        try {
          if (writeBlocked(key)) throw new Error('设置暂不可核实，草稿已保留。');
          if (item) {
            const validationError = validateSettingDraft(item, value);
            if (validationError) {
              return {
                key,
                rev,
                ok: false as const,
                error: `${key}: ${validationError}`,
              };
            }
          }
          const parsedValue = parseSettingDraftForSave(item, value);
          const isClearedEndpoint =
            (item?.kind.type === 'model endpoint' || key === MODEL_ENDPOINT_KEY) &&
            parsedValue === null;
          const res = isClearedEndpoint
            ? await resetSettingValue(key, confirm, expectedRevision)
            : await saveSettingValue(key, parsedValue, confirm, expectedEndpoint, expectedRevision);
          const warn = typeof res.wakeRefreshError === 'string' ? res.wakeRefreshError : null;
          return { key, rev, ok: true as const, warn, value: res.value };
        } catch (err) {
          return {
            key,
            rev,
            ok: false as const,
            error: `${key}: ${formatSettingWriteError(item, err, '保存失败')}`,
          };
        }
      };

      const routeEntries = active.filter((entry) => isRouteKey(entry.key));
      const writableEntries = active.filter((entry) => !isRouteKey(entry.key));
      const endpointEntry = writableEntries.find((entry) => entry.key === MODEL_ENDPOINT_KEY);
      const otherEntries = writableEntries.filter((entry) => entry.key !== MODEL_ENDPOINT_KEY);
      const outcomes: Awaited<ReturnType<typeof saveOne>>[] = [];
      const fallbackEndpoint: string | null = captured
        ? captured.defaultEndpoint
        : (resolveActiveModelEndpoint(itemsRef.current, null) ?? null);
      let resolvedEndpoint: string | null = captured
        ? captured.initialEndpoint
        : (activeEndpointRef.current !== undefined
            ? activeEndpointRef.current
            : (resolveActiveModelEndpoint(itemsRef.current) ?? null));
      if (routeEntries.length > 0 && routePlan) {
        try {
          await applyRouteEdits(routePlan);
          for (const entry of routeEntries) {
            outcomes.push({
              key: entry.key,
              rev: entry.rev,
              ok: true as const,
              warn: null,
              value: undefined,
            });
          }
        } catch (err) {
          const error = formatSettingWriteError(routeEntries[0].item, err, '路由设置保存失败');
          if (!captured?.suppressErrorToast) pushToast(error, 'danger');
          return { saved: 0, failed: [error], resolvedEndpoint };
        }
      }
      let skipRest = false;
      if (endpointEntry) {
        const epOutcome = await saveOne(endpointEntry);
        outcomes.push(epOutcome);
        if (!epOutcome.ok) {
          skipRest = true;
        } else {
          resolvedEndpoint =
            epOutcome.value === null || epOutcome.value === undefined
              ? fallbackEndpoint
              : typeof epOutcome.value === 'string'
                ? canonicalModelEndpoint(epOutcome.value) ?? epOutcome.value
                : fallbackEndpoint;
        }
      }

      // Reserve every remaining key's per-key write lock in api/client.ts synchronously on tick 0.
      const restOutcomes: Awaited<ReturnType<typeof saveOne>>[] = skipRest ? [] : await Promise.all(otherEntries.filter(stillCurrentDraft).map((entry) => {
        if (!MODEL_CREDENTIAL_KEYS.has(entry.key)) return saveOne(entry);
        const endpoint = endpointEntry || entry.credentialEndpoint === undefined
          ? resolvedEndpoint : entry.credentialEndpoint;
        if (!endpoint || endpoint !== resolvedEndpoint) {
          return {
            key: entry.key,
            rev: entry.rev,
            ok: false as const,
            error: `${entry.key}: 模型接口地址已更改或不可用。密钥草稿已保留。`,
          };
        }
        if (endpointEntry) credentialEndpointRef.current = endpoint;
        return saveOne({ ...entry, expectedEndpoint: endpoint });
      }));
      outcomes.push(...restOutcomes);

      const failed: string[] = [];
      const warnings: string[] = [];
      const savedEntries: { key: string; rev: number }[] = [];

      for (const out of outcomes) {
        if (out.ok) {
          savedEntries.push({ key: out.key, rev: out.rev });
          if (out.warn) warnings.push(`${out.key}: ${out.warn}`);
        } else {
          failed.push(out.error);
        }
      }

      if (savedEntries.length > 0) {
        for (const { key, rev } of savedEntries) {
          if ((draftRevRef.current[key] ?? 0) === rev) delete draftBaseRef.current[key];
        }
        await refreshLiveData();
        await onSettledRef.current?.(savedEntries.map((e) => e.key));
        if (mountedRef.current) {
          setDrafts((prev) => {
            let changed = false;
            const next = { ...prev };
            for (const { key, rev } of savedEntries) {
              if (key in next && (draftRevRef.current[key] ?? 0) === rev) {
                delete next[key];
                changed = true;
              }
            }
            return changed ? next : prev;
          });
        }
      }

      if (failed.length > 0) {
        if (!captured?.suppressErrorToast) {
          pushToast(`部分${labelPrefix}保存失败：${failed[0]}`, 'danger');
        }
      } else if (warnings.length > 0) {
        pushToast(
          `已保存 ${savedEntries.length} 项${labelPrefix}（唤醒计划刷新失败：${warnings.join('；')}）`,
          'warn',
        );
      } else if (savedEntries.length > 0) {
        pushToast(`已保存 ${savedEntries.length} 项${labelPrefix}`, 'success');
      }

      return { saved: savedEntries.length, failed, resolvedEndpoint };
    },
    [checkLiveBaseline, refreshLiveData, pushToast, labelPrefix, writeBlocked],
  );

  const saveAll = useCallback(
    async (
      afterExtraSave?: (resolvedEndpoint?: string | null) => Promise<void>,
    ): Promise<{
      saved: number;
      failed: string[];
      deferred?: boolean;
      resolvedEndpoint?: string | null;
    }> => {
      if (dirtyKeys.length === 0) {
        return { saved: 0, failed: [] };
      }
      const invalidMessages: string[] = [];
      for (const key of dirtyKeys) {
        const item = itemsRef.current.find((s) => s.key === key);
        const err = item ? validateSettingDraft(item, drafts[key]) : null;
        if (err) {
          invalidMessages.push(`${key}: ${err}`);
        }
      }
      if (invalidMessages.length > 0) {
        pushToast(`存在无效设置草稿：${invalidMessages[0]}`, 'warn');
        return { saved: 0, failed: invalidMessages };
      }
      const capturedEndpoint: string | null =
        activeEndpointRef.current !== undefined
          ? activeEndpointRef.current
          : (resolveActiveModelEndpoint(itemsRef.current) ?? null);
      const capturedDefaultEndpoint: string | null =
        resolveActiveModelEndpoint(itemsRef.current, null) ?? null;
      const snapshots = dirtyKeys.map((key) => {
        const item = itemsRef.current.find((s) => s.key === key) ??
          (isRouteKey(key) ? draftBaseRef.current[key] : undefined);
        return {
          key,
          value: drafts[key],
          rev: draftRevRef.current[key] ?? 0,
          confirm: Boolean(item?.confirm),
          expectedRevision: draftBaseRef.current[key]?.editRevision,
          credentialEndpoint: checkLiveBaseline ? credentialEndpointRef.current : undefined,
          item,
        };
      });
      const confirmKeys = snapshots.filter((s) => s.confirm).map((s) => s.key);
      const routeSnapshots = snapshots.filter((snapshot) => isRouteKey(snapshot.key));
      let routePlan: RoutePlan | null = null;
      if (routeSnapshots.length > 0) {
        try {
          const edits = routeSnapshots.map(({ key, value, item }) => {
            if (!item) throw new Error('设置暂不可用，草稿已保留。');
            if (writeBlocked(key)) throw new Error('设置暂不可核实，草稿已保留。');
            return {
              key,
              value: parseSettingDraftForSave(item, value),
              baseline: draftBaseRef.current[key] ?? item,
            };
          });
          routePlan = await previewRouteEdits(edits);
          if (
            routeSnapshots.some(
              (snapshot) => (draftRevRef.current[snapshot.key] ?? 0) !== snapshot.rev,
            )
          ) {
            const reason = '路由草稿已更新，请重新保存。';
            pushToast(reason, 'warn');
            return { saved: 0, failed: [reason] };
          }
        } catch (err) {
          const reason = formatSettingWriteError(routeSnapshots[0].item, err, '路由设置预览失败');
          pushToast(reason, 'warn');
          return { saved: 0, failed: [reason] };
        }
      }
      const routeDescription = routePlan?.description ?? null;
      if (confirmKeys.length > 0 || routeDescription !== null) {
        const title =
          confirmKeys.length > 0
            ? `确认修改 ${confirmKeys.length} 项安全设置？`
            : '确认保存路由设置更改？';
        const descParts: string[] = [];
        if (confirmKeys.length > 0) {
          descParts.push(
            `待保存的受保护设置：${confirmKeys.join('、')}。\n确认后将立即生效，并在必要时重新评估访问权限。`,
          );
        }
        if (routeDescription !== null) {
          descParts.push(routeDescription);
        }
        openConfirm({
          title,
          description: descParts.join('\n\n'),
          confirmLabel: '确认保存',
          danger: true,
          onConfirm: async () => {
            if (mountedRef.current) setSaving(true);
            try {
              const batch = await executeSaveBatch(snapshots, {
                initialEndpoint: capturedEndpoint,
                defaultEndpoint: capturedDefaultEndpoint,
                suppressErrorToast: true,
                routePlan,
              });
              if (batch.failed.length > 0) {
                throw new Error(batch.failed.join('；'));
              }
              if (afterExtraSave) {
                await afterExtraSave(batch.resolvedEndpoint);
              }
            } finally {
              if (mountedRef.current) setSaving(false);
            }
          },
        });
        return { saved: 0, failed: [], deferred: true };
      }
      return executeSaveBatch(snapshots, {
        initialEndpoint: capturedEndpoint,
        defaultEndpoint: capturedDefaultEndpoint,
        routePlan,
      });
    },
    [checkLiveBaseline, dirtyKeys, drafts, executeSaveBatch, openConfirm, pushToast, writeBlocked],
  );

  useEffect(() => {
    if (!manageDirtyBar) return;
    const extraCount = extraDirty?.count ?? 0;
    const totalCount = dirtyKeys.length + extraCount;
    if (totalCount > 0) {
      const label =
        dirtyKeys.length > 0 && extraCount > 0
          ? `${labelPrefix}有 ${dirtyKeys.length} 项设置与 ${extraDirty?.label}`
          : dirtyKeys.length > 0
            ? `${labelPrefix}有 ${dirtyKeys.length} 项未保存更改`
            : extraDirty?.label || `有 ${totalCount} 项未保存更改`;
      setDirtyEntry({
        count: totalCount,
        revision: revision.current,
        label,
        hasValidationErrors: hasValidationErrors || Boolean(extraDirty?.hasValidationErrors),
        onSave: async () => {
          if (savingRef.current) return;
          const runExtra = extraDirty?.prepareSave
            ? extraDirty.prepareSave()
            : extraDirty && extraDirty.count > 0
              ? extraDirty.onSave
              : undefined;
          if (extraDirty?.prepareSave && !runExtra) {
            return;
          }
          savingRef.current = true;
          if (mountedRef.current) setSaving(true);
          try {
            let resolvedEndpoint: string | null | undefined;
            if (dirtyKeys.length > 0) {
              const outcome = await saveAll(runExtra ?? undefined);
              if (outcome.deferred || outcome.failed.length > 0) {
                return;
              }
              resolvedEndpoint = outcome.resolvedEndpoint;
            }
            if (runExtra) {
              await runExtra(resolvedEndpoint);
            }
          } finally {
            savingRef.current = false;
            if (mountedRef.current) setSaving(false);
          }
        },
        onDiscard: () => {
          discardAll();
          extraDirty?.onDiscard();
        },
      });
    } else {
      setDirtyEntry(null);
    }
  }, [
    manageDirtyBar,
    dirtyKeys.length,
    hasValidationErrors,
    labelPrefix,
    extraDirty,
    setDirtyEntry,
    saveAll,
    discardAll,
  ]);

  const handleReset = useCallback(
    async (key: string) => {
      const item = itemsRef.current.find((s) => s.key === key);
      const baseline = checkLiveBaseline ? draftBaseRef.current[key] ?? item : undefined;
      const rev = draftRevRef.current[key] ?? 0;
      const session = sessionRevisionNow();
      const current = () => mountedRef.current && session === sessionRevisionNow();
      let preview: Awaited<ReturnType<typeof previewRouteReset>> | undefined;
      if (key === 'harness.routes') {
        try {
          preview = await previewRouteReset();
        } catch (err) {
          if (current()) pushToast(formatSettingWriteError(item, err, '无法核实重置影响。'), 'danger');
          return;
        }
        if (!current() || (draftRevRef.current[key] ?? 0) !== rev) return;
      }
      const needsConfirm = Boolean(item?.confirm);
      openConfirm({
        title: preview ? '确认重置路由链？' : needsConfirm
          ? `确认恢复安全设置 ${key} 为默认值？`
          : `确认恢复 ${key} 为默认值？`,
        description: preview?.description ?? (needsConfirm
          ? '此操作会重置受保护的安全设置并移除未保存草稿，在必要时重新评估访问权限。'
          : '恢复后将清除该设置项的自定义值，并同步移除未保存草稿。'),
        confirmLabel: '确认恢复',
        danger: needsConfirm || Boolean(preview),
        onConfirm: async () => {
          if (isSettingWriteLocked(key)) {
            pushToast(`${key} 正在写入中，请稍后再恢复默认`, 'warn');
            return;
          }
          if (!current()) return;
          if (mountedRef.current) setSaving(true);
          try {
            if (checkLiveBaseline) await requireCurrentSetting(baseline);
            if (!current()) return;
            if (writeBlocked(key)) throw new Error('设置暂不可核实，草稿已保留。');
            await resetSetting(key, needsConfirm || Boolean(preview), preview?.revision ?? baseline?.editRevision);
            if (!current()) return;
            await onSettledRef.current?.([key]);
            if (!current()) return;
            if ((draftRevRef.current[key] ?? 0) === rev) delete draftBaseRef.current[key];
            setDrafts((prev) => {
              if (!(key in prev) || (draftRevRef.current[key] ?? 0) !== rev) {
                return prev;
              }
              const next = { ...prev };
              delete next[key];
              return next;
            });
          } catch (err) {
            throw new Error(formatSettingWriteError(item, err, `恢复 ${key} 默认值失败`));
          } finally {
            if (mountedRef.current) setSaving(false);
          }
        },
      });
    },
    [checkLiveBaseline, openConfirm, resetSetting, writeBlocked, pushToast],
  );

  return {
    drafts,
    dirtyKeys,
    validationErrors,
    hasValidationErrors,
    saving,
    setDraft,
    clearDraft,
    getDraftBaseline,
    discardAll,
    saveAll,
    handleReset,
  };
}

export function useGuardedTab<T extends string>(
  pageId: string,
  defaultTab: T,
  validTabs: readonly T[],
): [T, (nextTab: string) => void] {
  const { activeTabs, setActiveTab, dirtyEntry, openConfirm } = useConsole();
  const rawTab = activeTabs[pageId];
  const currentTab = validTabs.includes(rawTab as T) ? (rawTab as T) : defaultTab;

  const handleTabChange = useCallback(
    (nextTab: string) => {
      if (nextTab === currentTab || !validTabs.includes(nextTab as T)) return;
      if (dirtyEntry && dirtyEntry.count > 0) {
        openConfirm({
          title: '丢弃未保存的更改？',
          description: `${dirtyEntry.label || '当前标签页有未保存的更改'}，切换标签页将会丢失这些修改。`,
          confirmLabel: '放弃并切换',
          danger: true,
          onConfirm: () => {
            dirtyEntry.onDiscard();
            setActiveTab(pageId, nextTab);
          },
        });
        return;
      }
      setActiveTab(pageId, nextTab);
    },
    [currentTab, validTabs, dirtyEntry, openConfirm, setActiveTab, pageId],
  );

  return [currentTab, handleTabChange];
}

/** Keyboard Enter/Space activation handler for clickable table rows, skipping nested interactive elements. */
export function handleInteractiveRowKeyDown(
  event: ReactKeyboardEvent<HTMLTableRowElement>,
  onActivate: () => void,
) {
  if (
    event.target instanceof HTMLElement &&
    event.target !== event.currentTarget &&
    event.target.closest('button,a,input,select,textarea,[role="button"],[role="link"]')
  ) {
    return;
  }
  if (event.key === 'Enter' || event.key === ' ') {
    event.preventDefault();
    onActivate();
  }
}
