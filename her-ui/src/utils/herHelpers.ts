import { type KeyboardEvent as ReactKeyboardEvent, useCallback, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { ApiRequestError, getSessionRevision, fetchSettingsList, isSettingWriteLocked, resetSettingValue, saveSettingValue, SettingItemView } from '../api/client';
import { Timing, isTimingKey, publishTiming, readTiming, sameTiming, timingNotice, timingReview } from '../api/scheduleTiming';
import { useTimingRestore } from './useTimingRestore';
import { getSettingsWriteGen, subscribeSettingsRead } from '../api/system';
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
  useLayoutEffect(() => {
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

export function useSettingsDrafts(
  items: SettingItemView[],
  labelPrefix: string,
  options: {
    manageDirtyBar?: boolean;
    extraDirty?: ExtraDirtySource | null;
    onSettled?: (keys: string[]) => void | Promise<void>;
    activeEndpoint?: string | null;
    checkLiveBaseline?: boolean;
  } = {},
) {
  const { settings, settingsAvailable, resetSetting, openConfirm, pushToast, refreshLiveData, setDirtyEntry } = useConsole();
  const currentTiming = useMemo(() => settingsAvailable ? readTiming(settings) : null, [settings, settingsAvailable]);
  const timingBase = useRef<Timing | null>(null);
  const editVersion = useRef(0);
  const [drafts, setDrafts] = useState<Record<string, unknown>>({});
  const [saving, setSaving] = useState(false);
  const savingRef = useRef(false);
  usePageEditor(saving);
  const mountedRef = useRef(true);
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

  useLayoutEffect(() => {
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
      const err = validateSettingDraft(item, drafts[key]);
      if (err) {
        errors[key] = err;
      }
    }
    return errors;
  }, [dirtyKeys, drafts, items]);

  const hasValidationErrors = Object.keys(validationErrors).length > 0 ||
    (checkLiveBaseline && dirtyKeys.length > 0 && !settingsAvailable);

  const setDraft = useLatestCallback((key: string, value: unknown) => {
    const item = itemsRef.current.find((setting) => setting.key === key);
    if (isTimingKey(key) && !dirtyKeys.some(isTimingKey)) {
      if (!currentTiming) {
        pushToast('请刷新并核对三个日程时间再编辑', 'warn');
        return;
      }
      timingBase.current = currentTiming;
    }
    editVersion.current += 1;
    if (checkLiveBaseline && item) {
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
  });

  const getDraftBaseline = useCallback((key: string) => draftBaseRef.current[key], []);

  const clearDraft = useCallback((key: string) => {
    delete draftBaseRef.current[key];
    editVersion.current += 1;
    draftRevRef.current[key] = (draftRevRef.current[key] ?? 0) + 1;
    setDrafts((prev) => {
      if (!(key in prev)) return prev;
      const next = { ...prev };
      delete next[key];
      return next;
    });
  }, []);

  // A later, trusted refresh can be the first acknowledgement of an interrupted save.
  const reconcileTiming = useLatestCallback((rows: SettingItemView[] | null, writing: boolean) => {
    if (writing || !rows) return;
    for (const item of rows) {
      if (item.scope === 'global' && isTimingKey(item.key) && item.key in drafts &&
          !isSettingDraftDirty(item, drafts[item.key])) clearDraft(item.key);
    }
  });
  useLayoutEffect(() => subscribeSettingsRead(reconcileTiming), [reconcileTiming]);

  const discardAll = useCallback(() => {
    editVersion.current += 1;
    timingBase.current = null;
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
      captured: {
        initialEndpoint: string | null;
        defaultEndpoint: string | null;
        suppressErrorToast?: boolean;
        timing?: { expected: Timing; changes: Record<string, unknown>; valid: () => boolean };
      },
    ): Promise<{
      saved: number;
      failed: string[];
      resolvedEndpoint?: string | null;
      superseded?: boolean;
    }> => {
      if (snapshots.length === 0) {
        return { saved: 0, failed: [] };
      }

      const stillCurrentDraft = ({ key, rev }: { key: string; rev: number }) =>
        (draftRevRef.current[key] ?? 0) === rev;
      const session = getSessionRevision();
      const { timing } = captured;
      const stale = () => timing && !timing.valid();
      const abort = () => {
        const reason = '草稿或日程已变化，请重新核对';
        if (!captured.suppressErrorToast) pushToast(reason, 'warn');
        return { saved: 0, failed: [reason] };
      };
      const superseded = () => ({ saved: 0, failed: [], superseded: true });
      if (stale()) return abort();
      let active = snapshots.filter(stillCurrentDraft);
      if (active.length === 0) return { saved: 0, failed: [] };

      const standalone = active.filter(({ key }) => !isTimingKey(key));
      if (checkLiveBaseline && standalone.length) {
        const baselines = standalone.flatMap(({ key }) =>
          draftBaseRef.current[key] ? [draftBaseRef.current[key]] : [],
        );
        let reason: string | null = null;
        try {
          if (baselines.length !== standalone.length || !await haveCurrentSettings(baselines)) {
            reason = '设置已在别处更改或暂不可读取。草稿已保留，请核对当前值后重新编辑。';
          }
        } catch {
          reason = '无法验证当前设置。草稿已保留。';
        }
        if (session !== getSessionRevision()) return superseded();
        if (reason) {
          if (!captured?.suppressErrorToast) pushToast(reason, 'warn');
          return { saved: 0, failed: [reason] };
        }
        if (stale()) return abort();
        active = active.filter(stillCurrentDraft);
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

      const endpointEntry = active.find((entry) => entry.key === MODEL_ENDPOINT_KEY);
      const otherEntries = active.filter(({ key }) => key !== MODEL_ENDPOINT_KEY && !isTimingKey(key));
      const outcomes: Awaited<ReturnType<typeof saveOne>>[] = [];
      const fallbackEndpoint = captured.defaultEndpoint;
      let resolvedEndpoint = captured.initialEndpoint;

      if (endpointEntry) {
        const epOutcome = await saveOne(endpointEntry);
        outcomes.push(epOutcome);
        if (session !== getSessionRevision()) return superseded();
        if (!epOutcome.ok) {
          if (!captured?.suppressErrorToast) {
            pushToast(`部分${labelPrefix}保存失败：${epOutcome.error}`, 'danger');
          }
          return { saved: 0, failed: [epOutcome.error], resolvedEndpoint };
        }
        resolvedEndpoint =
          epOutcome.value === null || epOutcome.value === undefined
            ? fallbackEndpoint
            : typeof epOutcome.value === 'string'
              ? canonicalModelEndpoint(epOutcome.value) ?? epOutcome.value
              : fallbackEndpoint;
      }

      if (session !== getSessionRevision()) return superseded();
      // Register the whole timing group before starting independent, per-key writes.
      const publishing = timing && !stale() ? publishTiming(timing.changes, timing.expected) : null;
      const restOutcomes = await Promise.all(otherEntries.filter(stillCurrentDraft).map((entry) => {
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
      const settled: { key: string; rev: number }[] = [];
      let saved = 0;
      let committedTimingBase: Timing | null = null;
      let verifiedItems: SettingItemView[] | null = null;
      const result = await publishing;
      if (session !== getSessionRevision()) return superseded();
      if (timing) {
        if (result?.state === 'committed') {
          settled.push(...active.filter(({ key }) => isTimingKey(key)));
          saved = settled.length;
          committedTimingBase = { ...timing.expected, ...timing.changes };
        } else if (result?.state === 'uncertain' && result.current) {
          // A matching readback retires the draft without claiming this write succeeded.
          const current = result.current;
          settled.push(...active.filter(({ key }) => isTimingKey(key) && current[key] === timing.changes[key]));
        }
        const message = result ? timingNotice(result) : '草稿或日程已变化，请重新核对';
        if (message) failed.push(message);
      }

      for (const out of outcomes) {
        if (out.ok) {
          settled.push({ key: out.key, rev: out.rev });
          saved += 1;
          if (out.warn) warnings.push(`${out.key}: ${out.warn}`);
        } else {
          failed.push(out.error);
        }
      }

      if (settled.length || result) verifiedItems = await refreshLiveData();
      if (session !== getSessionRevision()) return superseded();
      if (committedTimingBase) timingBase.current = committedTimingBase;
      if (settled.length > 0) {
        for (const { key, rev } of settled) {
          if ((draftRevRef.current[key] ?? 0) !== rev) continue;
          if (checkLiveBaseline) {
            const verified = verifiedItems?.find((item) => item.key === key);
            if (verified) draftBaseRef.current[key] = verified;
            else delete draftBaseRef.current[key];
          }
        }
        try {
          await onSettledRef.current?.(settled.map((e) => e.key));
        } catch (error) {
          if (session !== getSessionRevision()) return superseded();
          throw error;
        }
        if (session !== getSessionRevision()) return superseded();
        for (const { key, rev } of settled) {
          if ((draftRevRef.current[key] ?? 0) === rev) delete draftBaseRef.current[key];
        }
        if (mountedRef.current) {
          setDrafts((prev) => {
            let changed = false;
            const next = { ...prev };
            for (const { key, rev } of settled) {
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
        if (saved) failed[0] = `已保存 ${saved} 项${labelPrefix}。${failed[0]}`;
        if (!captured.suppressErrorToast) pushToast(failed.join('。'), 'danger');
      } else if (warnings.length > 0) {
        pushToast(
          `已保存 ${saved} 项${labelPrefix}（唤醒计划刷新失败：${warnings.join('；')}）`,
          'warn',
        );
      } else if (saved > 0) {
        pushToast(`已保存 ${saved} 项${labelPrefix}`, 'success');
      }

      return { saved, failed, resolvedEndpoint };
    },
    [checkLiveBaseline, refreshLiveData, pushToast, labelPrefix],
  );

  const saveAll = useCallback(
    async (
      afterExtraSave?: (resolvedEndpoint?: string | null) => Promise<void>,
    ): Promise<{
      saved: number;
      failed: string[];
      deferred?: boolean;
      superseded?: boolean;
      resolvedEndpoint?: string | null;
    }> => {
      if (dirtyKeys.length === 0) {
        return { saved: 0, failed: [] };
      }
      const session = getSessionRevision();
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
        const item = itemsRef.current.find((s) => s.key === key);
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
      const timed = snapshots.filter(({ key }) => isTimingKey(key));
      const version = editVersion.current;
      const generation = getSettingsWriteGen();
      const original = timingBase.current;
      if (timed.length && (!currentTiming || !original)) {
        await refreshLiveData();
        if (session !== getSessionRevision()) {
          return { saved: 0, failed: [], superseded: true };
        }
        const reason = '请核对刷新后的日程时间再保存';
        pushToast(reason, 'warn');
        return { saved: 0, failed: [reason] };
      }
      const timing = timed.length && currentTiming ? {
        expected: currentTiming,
        changes: Object.fromEntries(timed.map(({ item, key, value }) => [key, parseSettingDraftForSave(item, value)])),
        valid: () => mountedRef.current && version === editVersion.current && generation === getSettingsWriteGen(),
      } : undefined;
      const review = timing && original && !sameTiming(original, timing.expected)
        ? timingReview(original, timing.expected, timing.changes) : null;
      const confirmKeys = snapshots.filter((s) => s.confirm).map((s) => s.key);
      const decisionRouteItem = itemsRef.current.find((s) => s.key === 'harness.decision.route');
      const decisionRouteDraft = snapshots.find((s) => s.key === 'harness.decision.route')?.value;
      const activeDecisionRoute =
        typeof decisionRouteDraft === 'string' && decisionRouteDraft.trim()
          ? decisionRouteDraft.trim()
          : typeof decisionRouteItem?.value === 'string' && decisionRouteItem.value.trim()
            ? decisionRouteItem.value.trim()
            : null;
      const routesSnapshot = snapshots.find((s) => s.key === 'harness.routes');
      let removedDecisionRoute: string | null = null;
      if (activeDecisionRoute && routesSnapshot) {
        let nextRoutes: unknown = routesSnapshot.value;
        if (typeof nextRoutes === 'string') {
          try {
            nextRoutes = JSON.parse(nextRoutes);
          } catch {
            nextRoutes = null;
          }
        }
        if (Array.isArray(nextRoutes)) {
          const keepsDecision = nextRoutes.some(
            (r) => r && typeof r === 'object' && (r as Record<string, unknown>).id === activeDecisionRoute,
          );
          if (!keepsDecision) {
            removedDecisionRoute = activeDecisionRoute;
          }
        }
      }
      if (confirmKeys.length > 0 || removedDecisionRoute || review) {
        const title =
          confirmKeys.length > 0
            ? `确认修改 ${confirmKeys.length} 项安全设置？`
            : removedDecisionRoute ? `确认从路由链中移除决策路由 ${removedDecisionRoute}？` : '确认日程时间变更';
        const descParts: string[] = review ? [review] : [];
        if (confirmKeys.length > 0) {
          descParts.push(
            `待保存的受保护设置：${confirmKeys.join('、')}。\n确认后将立即生效，并在必要时重新评估访问权限。`,
          );
        }
        if (removedDecisionRoute) {
          descParts.push(
            `当前决策路由 harness.decision.route 引用了 "${removedDecisionRoute}"。移除后 Decision call 将处于失效状态，直到恢复该路由或更新决策路由设置。`,
          );
        }
        openConfirm({
          title,
          description: descParts.join('\n\n'),
          confirmLabel: review ? '确认并保存' : '确认保存',
          danger: confirmKeys.length > 0 || Boolean(removedDecisionRoute),
          onConfirm: async () => {
            if (session !== getSessionRevision()) return;
            if (mountedRef.current) setSaving(true);
            try {
              const batch = await executeSaveBatch(snapshots, {
                initialEndpoint: capturedEndpoint,
                defaultEndpoint: capturedDefaultEndpoint,
                timing,
                suppressErrorToast: true,
              });
              if (batch.superseded || session !== getSessionRevision()) return;
              if (batch.failed.length > 0) {
                if (!timing) throw new Error(batch.failed.join('；'));
                pushToast(batch.failed.join('。'), 'danger');
                return;
              }
              if (session !== getSessionRevision()) return;
              if (afterExtraSave) {
                try {
                  await afterExtraSave(batch.resolvedEndpoint);
                } catch (error) {
                  if (session !== getSessionRevision()) return;
                  throw error;
                }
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
        timing,
        defaultEndpoint: capturedDefaultEndpoint,
      });
    },
    [checkLiveBaseline, currentTiming, dirtyKeys, drafts, executeSaveBatch, openConfirm, pushToast, refreshLiveData],
  );

  // Publish the dirty entry with the controls so an immediate Ctrl+S sees this edit.
  useLayoutEffect(() => {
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
            const session = getSessionRevision();
            let resolvedEndpoint: string | null | undefined;
            if (dirtyKeys.length > 0) {
              const outcome = await saveAll(runExtra ?? undefined);
              if (outcome.deferred || outcome.superseded || outcome.failed.length > 0) {
                return;
              }
              if (session !== getSessionRevision()) return;
              resolvedEndpoint = outcome.resolvedEndpoint;
            }
            if (session !== getSessionRevision()) return;
            if (runExtra) {
              try {
                await runExtra(resolvedEndpoint);
              } catch (error) {
                if (session !== getSessionRevision()) return;
                throw error;
              }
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

  const confirmTimingRestore = useTimingRestore();
  const handleReset = useCallback(
    (key: string) => {
      const item = itemsRef.current.find((s) => s.key === key);
      const session = getSessionRevision();
      if (item && isTimingKey(key)) {
        const rev = draftRevRef.current[key];
        confirmTimingRestore({
          item,
          expected: currentTiming,
          stillCurrent: () => mountedRef.current && draftRevRef.current[key] === rev,
          onCommitted: () => clearDraft(key),
        });
        return;
      }
      const baseline = checkLiveBaseline ? draftBaseRef.current[key] ?? item : undefined;
      const needsConfirm = Boolean(item?.confirm);
      const decisionRouteVal = itemsRef.current.find(
        (s) => s.key === 'harness.decision.route',
      )?.value;
      const warnsDecisionRoute =
        key === 'harness.routes' &&
        typeof decisionRouteVal === 'string' &&
        decisionRouteVal.trim().length > 0;
      openConfirm({
        title: needsConfirm
          ? `确认恢复安全设置 ${key} 为默认值？`
          : warnsDecisionRoute
            ? `确认重置路由链（当前决策路由为 ${decisionRouteVal}）？`
            : `确认恢复 ${key} 为默认值？`,
        description: needsConfirm
          ? '此操作会重置受保护的安全设置并移除未保存草稿，在必要时重新评估访问权限。'
          : warnsDecisionRoute
            ? `当前决策路由 harness.decision.route 引用了 "${decisionRouteVal}"。重置路由链后 Decision call 将失效，直到重新配置路由。`
            : '恢复后将清除该设置项的自定义值，并同步移除未保存草稿。',
        confirmLabel: '确认恢复',
        danger: needsConfirm || warnsDecisionRoute,
        onConfirm: async () => {
          if (session !== getSessionRevision()) return;
          if (isSettingWriteLocked(key)) {
            pushToast(`${key} 正在写入中，请稍后再恢复默认`, 'warn');
            return;
          }
          const rev = draftRevRef.current[key] ?? 0;
          if (mountedRef.current) setSaving(true);
          try {
            if (checkLiveBaseline) await requireCurrentSetting(baseline);
            if (session !== getSessionRevision()) return;
            const verifiedItems = await resetSetting(key, needsConfirm, baseline?.editRevision);
            if (session !== getSessionRevision()) return;
            if (checkLiveBaseline && (draftRevRef.current[key] ?? 0) === rev) {
              const verified = verifiedItems?.find((candidate) => candidate.key === key);
              if (verified) draftBaseRef.current[key] = verified;
              else delete draftBaseRef.current[key];
            }
            await onSettledRef.current?.([key]);
            if (session !== getSessionRevision()) return;
            if (!mountedRef.current) return;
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
            if (session !== getSessionRevision()) return;
            throw new Error(formatSettingWriteError(item, err, `恢复 ${key} 默认值失败`));
          } finally {
            if (mountedRef.current) setSaving(false);
          }
        },
      });
    },
    [checkLiveBaseline, clearDraft, confirmTimingRestore, currentTiming, openConfirm, resetSetting, pushToast],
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
