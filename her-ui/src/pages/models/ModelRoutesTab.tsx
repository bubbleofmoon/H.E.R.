import React, { useCallback, useEffect, useId, useMemo, useRef, useState } from 'react';
import { ArrowDown, ArrowUp, KeyRound, RefreshCw, Star } from 'lucide-react';
import { isSettingWriteLocked, sessionRevisionNow, SettingItemView, subscribeSession } from '../../api/client';
import {
  DetailedModelRoute,
  DetailedModelsResponse,
  fetchDetailedModelRoutes,
} from '../../api/config';
import {
  applyRouteEdits,
  isRouteKey,
  previewRouteEdits,
} from '../../api/routeEdits';
import { EmptyState, SkeletonLines } from '../../components/ConsoleWidgets';
import {
  Badge,
  Button,
  Callout,
  Card,
  CardHeader,
  IconButton,
  SettingField,
  TextInput,
} from '../../components/Primitives';
import { useConsole, usePageEditor } from '../../stores/consoleStore';
import {
  buildConversationNameMap,
  formatAppliesLabel,
  formatDateTimeMs,
  formatErrorMessage,
  formatTokenUnit,
} from '../../utils/format';
import {
  ExtraDirtySource,
  MODEL_CREDENTIAL_KEYS,
  MODEL_ENDPOINT_KEY,
  canonicalModelEndpoint,
  haveCurrentSettings,
  formatSettingWriteError,
  requireCurrentSetting,
  normalizeEndpointDraftValue,
  resolveActiveModelEndpoint,
  useSettingsDrafts,
} from '../../utils/herHelpers';
import { localizeSettingItem } from '../../utils/settingSearch';
import { validateSettingDraft } from '../../utils/settingValidation';
import { TurnBudgetPreview } from './TurnBudgetPreview';
import { ModelWorkStatus } from './ModelWorkStatus';
import { DigestScheduleStatus } from './DigestScheduleStatus';

const MODEL_SETTING_KEYS = new Set([
  'harness.apiBaseUrl',
  'harness.firstRoute',
  'harness.decision.route',
  'harness.decision.timeoutMs',
  'harness.model',
  'webSearch.model',
  'memory.enabled',
  'memory.autoFlush.enabled',
  'memory.learning.mode',
  'memory.temporary',
  'memory.digest.time',
  'memory.digest.checkMinute',
  'memory.digest.dailyTokenCap',
  'wake.turnHardCapMs',
  'wake.turnCeilingMs',
]);

export const ModelRoutesTab: React.FC = () => {
  const secretIdPrefix = useId();
  const {
    settings,
    settingsAvailable,
    settingsSearchPolicy,
    settingsMutationSeq,
    conversations,
    saveSetting,
    resetSetting,
    refreshLiveData,
    setInspector,
    navigate,
    jumpToSetting,
    openConfirm,
    pushToast,
  } = useConsole();
  const routeRevision = settings.find((s) => s.key === 'harness.routes')?.routeRevision ?? null;
  const modelsVersion = `${settingsMutationSeq}:${routeRevision ?? ''}`;

  const [modelsData, setModelsData] = useState<DetailedModelsResponse | null>(null);
  const [modelsSyncedVersion, setModelsSyncedVersion] = useState<string | null>(null);
  const [loadState, setLoadState] = useState<'loading' | 'ready' | 'error'>('loading');
  const loading = loadState === 'loading';
  const [reordering, setReordering] = useState(false);

  const [secretDrafts, setSecretDrafts] = useState<Record<string, string>>({});
  const secretEndpointRef = useRef<string | null>(null);
  const secretDraftRevisions = useRef<Record<string, string | undefined>>({});

  const [secretBusyKey, setSecretBusyKey] = useState<string | null>(null);
  usePageEditor(secretBusyKey !== null || reordering);

  const mountedRef = useRef(true);
  const loadSeqRef = useRef(0);
  const modelsVersionRef = useRef(modelsVersion);
  const secretDraftsRef = useRef(secretDrafts);

  useEffect(() => {
    secretDraftsRef.current = secretDrafts;
  }, [secretDrafts]);

  const loadModels = useCallback(
    async (opts?: { syncSettings?: boolean }): Promise<DetailedModelsResponse | null> => {
      const seq = ++loadSeqRef.current;
      const capturedVersion = modelsVersionRef.current;
      const capturedSession = sessionRevisionNow();
      setLoadState('loading');
      let fetchedModels: DetailedModelsResponse | null = null;
      try {
        const [modelsRes] = await Promise.allSettled([
          fetchDetailedModelRoutes(),
          ...(opts?.syncSettings ? [refreshLiveData()] : []),
        ]);
        if (!mountedRef.current || seq !== loadSeqRef.current) return null;
        if (capturedSession !== sessionRevisionNow() || capturedVersion !== modelsVersionRef.current) {
          return null;
        }
        if (modelsRes.status === 'fulfilled') {
          setModelsData(modelsRes.value);
          setModelsSyncedVersion(capturedVersion);
          fetchedModels = modelsRes.value;
        } else {
          pushToast(formatErrorMessage(modelsRes.reason, '加载模型路由详情失败'), 'danger');
        }
        return fetchedModels;
      } finally {
        if (mountedRef.current && seq === loadSeqRef.current) {
          setLoadState(fetchedModels ? 'ready' : 'error');
        }
      }
    },
    [pushToast, refreshLiveData],
  );

  useEffect(() => {
    mountedRef.current = true;
    let cancelled = false;
    void Promise.resolve().then(() => {
      if (!cancelled) {
        void loadModels({ syncSettings: true });
      }
    });
    return () => {
      cancelled = true;
      mountedRef.current = false;
    };
  }, [loadModels]);

  useEffect(() => {
    return subscribeSession(() => {
      loadSeqRef.current += 1;
      setModelsData(null);
      setModelsSyncedVersion(null);
      setLoadState('error');
    });
  }, []);

  useEffect(() => {
    if (modelsVersion === modelsVersionRef.current) return;
    modelsVersionRef.current = modelsVersion;
    void loadModels();
  }, [modelsVersion, loadModels]);

  const harnessRoutesItem = useMemo(
    () => settings.find((s) => s.key === 'harness.routes') ?? null,
    [settings],
  );
  const firstRouteItem = useMemo(
    () => settings.find((s) => s.key === 'harness.firstRoute') ?? null,
    [settings],
  );

  const curatedModelSettings = useMemo(
    () =>
      settings
        .filter(
          (s) =>
            s.kind.type !== 'password' &&
            s.kind.type !== 'password list' &&
            (s.group === 'model and cost' || MODEL_SETTING_KEYS.has(s.key)),
        )
        .map(localizeSettingItem),
    [settings],
  );

  const secretSettings = useMemo(
    () =>
      settings
        .filter(
          (s) =>
            s.kind.type === 'password' &&
            s.managedBy !== 'consoleAuth',
        )
        .map(localizeSettingItem),
    [settings],
  );

  const apiBaseUrlItem = useMemo(
    () => settings.find((s) => s.key === 'harness.apiBaseUrl') ?? null,
    [settings],
  );

  const activeEndpointInfo = useMemo(() => {
    const staleModelsEndpoint = modelsSyncedVersion !== modelsVersion;
    if (!staleModelsEndpoint && modelsData && 'effectiveModelEndpoint' in modelsData) {
      if (typeof modelsData.effectiveModelEndpoint === 'string' && modelsData.effectiveModelEndpoint) {
        return {
          endpoint:
            canonicalModelEndpoint(modelsData.effectiveModelEndpoint) ??
            modelsData.effectiveModelEndpoint,
          source: modelsData.effectiveModelEndpointSource ?? null,
        };
      }
      return {
        endpoint: null,
        source: modelsData.effectiveModelEndpointSource ?? null,
      };
    }
    if (typeof apiBaseUrlItem?.value === 'string' && apiBaseUrlItem.value) {
      return {
        endpoint: canonicalModelEndpoint(apiBaseUrlItem.value) ?? apiBaseUrlItem.value,
        source: 'settings' as const,
      };
    }
    const itemEndpoint = resolveActiveModelEndpoint(settings);
    if (itemEndpoint) {
      return {
        endpoint: itemEndpoint,
        source: 'dependencies.json' as const,
      };
    }
    return {
      endpoint: null,
      source: null,
    };
  }, [settings, apiBaseUrlItem, modelsData, modelsSyncedVersion, modelsVersion]);

  const setSecretDraft = (item: SettingItemView, value: string) => {
    if (!value) delete secretDraftRevisions.current[item.key];
    else if (!Object.hasOwn(secretDraftRevisions.current, item.key)) {
      secretDraftRevisions.current[item.key] = item.editRevision;
      if (MODEL_CREDENTIAL_KEYS.has(item.key)) secretEndpointRef.current = activeEndpointInfo.endpoint;
    }
    setSecretDrafts((prev) => ({ ...prev, [item.key]: value }));
  };

  const dirtySecretKeys = useMemo(
    () => Object.entries(secretDrafts).filter(([, v]) => v.length > 0).map(([k]) => k),
    [secretDrafts],
  );

  const persistValidatedSecret = useCallback(
    async (item: SettingItemView, raw: string, expectedEndpoint?: string): Promise<boolean> => {
      try {
        await saveSetting(item.key, raw, Boolean(item.confirm), expectedEndpoint, item.editRevision);
        if (!mountedRef.current) return true;
        if (secretDraftsRef.current[item.key] === raw) delete secretDraftRevisions.current[item.key];
        setSecretDrafts((prev) => {
          if (prev[item.key] !== raw) return prev;
          const next = { ...prev };
          delete next[item.key];
          return next;
        });
        await loadModels();
        return true;
      } catch (err) {
        if (mountedRef.current) {
          pushToast(formatSettingWriteError(item, err, `保存 ${item.key} 失败`), 'danger');
        }
        return false;
      }
    },
    [saveSetting, pushToast, loadModels],
  );

  const savingRef = useRef(false);
  const modelSaveTargetEndpointRef = useRef<string | null>(null);
  const endpointDraftPendingRef = useRef(false);

  const prepareSecretSave = useCallback((): ((resolvedEndpoint?: string | null) => Promise<void>) | null => {
    if (secretBusyKey !== null || savingRef.current) return null;
    const frozenEntries: { item: SettingItemView; raw: string }[] = [];
    for (const key of dirtySecretKeys) {
      const item = secretSettings.find((s) => s.key === key);
      if (!item) continue;
      const raw = secretDraftsRef.current[key] ?? '';
      const validationErr = validateSettingDraft(item, raw);
      if (validationErr) {
        pushToast(`${key}: ${validationErr}`, 'warn');
        return null;
      }
      frozenEntries.push({ item: { ...item, editRevision: secretDraftRevisions.current[key] }, raw });
    }
    const hasModelSecret = frozenEntries.some(({ item }) => MODEL_CREDENTIAL_KEYS.has(item.key));
    const endpointDraftPending = endpointDraftPendingRef.current;
    const plannedEndpoint = endpointDraftPending ? modelSaveTargetEndpointRef.current : secretEndpointRef.current;
    if (hasModelSecret && !plannedEndpoint) {
      pushToast('当前模型接口地址不可用，请刷新后再保存密钥', 'warn');
      return null;
    }
    return async (resolvedEndpoint?: string | null) => {
      const currentEndpoint = resolvedEndpoint !== undefined ? resolvedEndpoint : activeEndpointInfo.endpoint;
      for (const { item, raw } of frozenEntries) {
        if (!mountedRef.current || secretDraftsRef.current[item.key] !== raw) break;
        const isModelSecret = MODEL_CREDENTIAL_KEYS.has(item.key);
        if (isModelSecret && currentEndpoint !== plannedEndpoint) {
          pushToast('模型接口地址已更改。密钥草稿已保留，请核对接口地址。', 'warn');
          break;
        }
        if (isModelSecret) secretEndpointRef.current = plannedEndpoint;
        setSecretBusyKey(item.key);
        let ok = false;
        try {
          ok = await persistValidatedSecret(
            item,
            raw,
            isModelSecret ? plannedEndpoint ?? undefined : undefined,
          );
        } finally {
          if (mountedRef.current) {
            setSecretBusyKey(null);
          }
        }
        if (!ok) break;
      }
    };
  }, [
    secretBusyKey,
    dirtySecretKeys,
    secretSettings,
    pushToast,
    activeEndpointInfo.endpoint,
    persistValidatedSecret,
  ]);

  const saveAllSecrets = useCallback(
    async (resolvedEndpoint?: string | null) => {
      const runner = prepareSecretSave();
      if (runner) {
        await runner(resolvedEndpoint);
      }
    },
    [prepareSecretSave],
  );

  const discardAllSecrets = useCallback(() => {
    secretDraftRevisions.current = {};
    setSecretDrafts({});
  }, []);

  const hasSecretValidationErrors = useMemo(
    () =>
      dirtySecretKeys.some((key) => {
        const item = secretSettings.find((s) => s.key === key);
        return !item || validateSettingDraft(item, secretDrafts[key] ?? '') !== null;
      }),
    [dirtySecretKeys, secretDrafts, secretSettings],
  );

  const extraSecretDirty = useMemo<ExtraDirtySource | null>(() => {
    if (dirtySecretKeys.length === 0) return null;
    return {
      count: dirtySecretKeys.length,
      editIdentity: secretDrafts,
      label: `${dirtySecretKeys.length} 项未保存 API 密钥草稿`,
      hasValidationErrors: !settingsAvailable || hasSecretValidationErrors,
      prepareSave: prepareSecretSave,
      onSave: saveAllSecrets,
      onDiscard: discardAllSecrets,
    };
  }, [
    dirtySecretKeys.length,
    secretDrafts,
    hasSecretValidationErrors,
    settingsAvailable,
    prepareSecretSave,
    saveAllSecrets,
    discardAllSecrets,
  ]);

  const onModelSettingSettled = useCallback(
    async (keys: string[]) => {
      if (keys.includes(MODEL_ENDPOINT_KEY) || keys.includes('harness.firstRoute') || keys.some(isRouteKey)) {
        await loadModels();
      }
    },
    [loadModels],
  );

  const currentModels = settingsAvailable && loadState === 'ready' && modelsSyncedVersion === modelsVersion &&
    modelsData && modelsData.ok !== false && !modelsData.storeError ? modelsData : null;
  const routeWritable = currentModels && (
    currentModels.chainState === 'ready' || currentModels.chainState === 'invalid-list' ||
    currentModels.chainState === 'missing-model'
  );
  const routeBlocked = (key: string) => !routeWritable && (isRouteKey(key) || key === 'harness.firstRoute');

  const { drafts, dirtyKeys, saving, setDraft, clearDraft, getDraftBaseline, handleReset } = useSettingsDrafts(
    curatedModelSettings,
    '模型设置',
    {
      extraDirty: extraSecretDirty,
      onSettled: onModelSettingSettled,
      activeEndpoint: activeEndpointInfo.endpoint,
      checkLiveBaseline: true,
      writeBlocked: routeBlocked,
    },
  );
  const draftsRef = useRef(drafts);

  const modelSaveTargetEndpoint = useMemo<string | null>(() => {
    if (dirtyKeys.includes(MODEL_ENDPOINT_KEY)) {
      const urlToSave = normalizeEndpointDraftValue(
        apiBaseUrlItem ?? { key: MODEL_ENDPOINT_KEY, kind: { type: 'model endpoint' } },
        drafts[MODEL_ENDPOINT_KEY],
      );
      return typeof urlToSave === 'string'
        ? canonicalModelEndpoint(urlToSave) ?? urlToSave
        : (resolveActiveModelEndpoint(settings, null) ?? null);
    }
    return activeEndpointInfo.endpoint;
  }, [dirtyKeys, apiBaseUrlItem, drafts, settings, activeEndpointInfo.endpoint]);

  useEffect(() => {
    savingRef.current = saving;
    draftsRef.current = drafts;
    modelSaveTargetEndpointRef.current = modelSaveTargetEndpoint;
    endpointDraftPendingRef.current = dirtyKeys.includes(MODEL_ENDPOINT_KEY);
  }, [saving, drafts, modelSaveTargetEndpoint, dirtyKeys]);

  const handleSaveSecret = useCallback(
    async (item: SettingItemView) => {
      if (secretBusyKey !== null || saving) return;
      const raw = secretDraftsRef.current[item.key] ?? '';
      const validationErr = validateSettingDraft(item, raw);
      if (validationErr) {
        pushToast(`${item.key}: ${validationErr}`, 'warn');
        return;
      }
      const isModelSecret = MODEL_CREDENTIAL_KEYS.has(item.key);
      const shouldSaveEndpoint = isModelSecret && dirtyKeys.includes(MODEL_ENDPOINT_KEY);
      if (isModelSecret && !shouldSaveEndpoint && (!secretEndpointRef.current || secretEndpointRef.current !== activeEndpointInfo.endpoint)) {
        pushToast('模型接口地址已更改或不可用。密钥草稿已保留，请核对接口地址。', 'warn');
        return;
      }
      const rawEndpointDraft = shouldSaveEndpoint ? draftsRef.current[MODEL_ENDPOINT_KEY] : undefined;
      const urlToSave = shouldSaveEndpoint
        ? normalizeEndpointDraftValue(
            apiBaseUrlItem ?? { key: MODEL_ENDPOINT_KEY, kind: { type: 'model endpoint' } },
            rawEndpointDraft,
          )
        : undefined;
      const defaultEndpoint = resolveActiveModelEndpoint(settings, null);
      const originalSecretRevision = secretDraftRevisions.current[item.key];
      let targetEndpoint = isModelSecret ? secretEndpointRef.current ?? undefined : undefined;
      setSecretBusyKey(item.key);
      try {
        let endpointSaved = false;
        if (shouldSaveEndpoint) {
          try {
            const baseline = getDraftBaseline(MODEL_ENDPOINT_KEY);
            await requireCurrentSetting(baseline);
            if (!mountedRef.current || draftsRef.current[MODEL_ENDPOINT_KEY] !== rawEndpointDraft) return;
            if (urlToSave === null) {
              await resetSetting(MODEL_ENDPOINT_KEY, false, baseline?.editRevision);
            } else {
              await saveSetting(MODEL_ENDPOINT_KEY, urlToSave, false, undefined, baseline?.editRevision);
            }
            endpointSaved = true;
          } catch (err) {
            if (mountedRef.current) {
              pushToast(
                formatSettingWriteError(apiBaseUrlItem ?? undefined, err, '保存模型接口地址失败，已中止保存密钥'),
                'danger',
              );
            }
            return;
          }
          if (!mountedRef.current) return;
          if (draftsRef.current[MODEL_ENDPOINT_KEY] === rawEndpointDraft) {
            clearDraft(MODEL_ENDPOINT_KEY);
          }
          targetEndpoint =
            typeof urlToSave === 'string'
              ? canonicalModelEndpoint(urlToSave) ?? urlToSave
              : defaultEndpoint;
          secretEndpointRef.current = targetEndpoint ?? null;
        }
        try {
          if ((isModelSecret && !targetEndpoint) || secretDraftsRef.current[item.key] !== raw) return;
          await persistValidatedSecret({ ...item, editRevision: originalSecretRevision }, raw, targetEndpoint);
        } finally {
          if (endpointSaved && mountedRef.current) {
            await loadModels({ syncSettings: true });
          }
        }
      } finally {
        if (mountedRef.current) {
          setSecretBusyKey(null);
        }
      }
    },
    [
      secretBusyKey,
      saving,
      getDraftBaseline,
      activeEndpointInfo.endpoint,
      dirtyKeys,
      apiBaseUrlItem,
      resetSetting,
      saveSetting,
      clearDraft,
      loadModels,
      settings,
      pushToast,
      persistValidatedSecret,
    ],
  );

  const rawRoutesStored = useMemo(() => {
    if (!harnessRoutesItem || harnessRoutesItem.redacted) return null;
    return Array.isArray(harnessRoutesItem.value)
      ? (harnessRoutesItem.value as Record<string, unknown>[])
      : null;
  }, [harnessRoutesItem]);

  const routesAlignedWithStored = useMemo(() => {
    if (!modelsData || modelsData.error || harnessRoutesItem?.redacted || !rawRoutesStored) {
      return false;
    }
    if (rawRoutesStored.length !== modelsData.routes.length) return false;
    return modelsData.routes.every((route, idx) => {
      const storedItem = rawRoutesStored[idx];
      if (!storedItem || typeof storedItem !== 'object') return false;
      if (Object.values(storedItem).some(value => typeof value === 'string' && value.includes('[REDACTED]'))) return false;
      const storedEffort =
        typeof storedItem.reasoningEffort === 'string' ? storedItem.reasoningEffort : null;
      const liveEffort = route.reasoningEffort ?? null;
      const storedMaxOut =
        typeof storedItem.maxOutputTokens === 'number' ? storedItem.maxOutputTokens : null;
      const liveMaxOut = route.maxOutputTokens ?? null;
      return (
        String(storedItem.id ?? '') === route.id &&
        String(storedItem.model ?? '') === route.model &&
        storedEffort === liveEffort &&
        (storedMaxOut ?? 4096) === (liveMaxOut ?? 4096) &&
        (storedItem.maxInputTokens ?? null) === (route.maxInputTokens ?? null) &&
        (storedItem.protocol ?? 'chat_completions') === (route.protocol ?? 'chat_completions') &&
        (storedItem.search ?? null) === (route.search ?? null) &&
        (storedItem.retry429 ?? true) === (route.retry429 ?? true)
      );
    });
  }, [modelsData, harnessRoutesItem, rawRoutesStored]);

  const checkedModels = currentModels && !currentModels.error ? currentModels : null;
  const readyChain = checkedModels?.chainState === 'ready';
  const authoritativeFirstRouteIndex = readyChain ? checkedModels.firstRouteIndex : null;
  const authoritativeDecisionRouteIndex = readyChain && checkedModels.decisionState === 'matched'
    ? checkedModels.decisionRouteIndex : null;
  const canReorderStoredRoutes = Boolean(
    routeRevision && readyChain && routesAlignedWithStored && checkedModels.routes.length > 1 &&
    !dirtyKeys.includes('harness.routes') && !saving,
  );
  const canPin = readyChain && !reordering && !saving && firstRouteItem && !firstRouteItem.redacted &&
    harnessRoutesItem && !harnessRoutesItem.redacted && !dirtyKeys.includes('harness.firstRoute') &&
    !dirtyKeys.includes('harness.routes');

  const handleMoveRoute = async (index: number, delta: -1 | 1) => {
    if (
      !canReorderStoredRoutes || !rawRoutesStored || !modelsData || !harnessRoutesItem ||
      reordering || isSettingWriteLocked('harness.routes')
    ) return;
    const nextIdx = index + delta;
    if (nextIdx < 0 || nextIdx >= rawRoutesStored.length) return;
    const nextArr = [...rawRoutesStored];
    const [moved] = nextArr.splice(index, 1);
    nextArr.splice(nextIdx, 0, moved);
    setReordering(true);
    try {
      const plan = await previewRouteEdits([
        { key: 'harness.routes', value: nextArr, baseline: harnessRoutesItem },
      ]);
      if (plan.decisionEffect !== 'unchanged' || plan.repairInvalidList || plan.losesLastModel) {
        throw new Error('路由顺序以外的配置会改变，请刷新设置后核对。');
      }
      const result = await applyRouteEdits(plan);
      if (result === 'verified' && mountedRef.current) pushToast('已回读确认路由顺序。', 'success');
    } catch (err) {
      if (mountedRef.current) pushToast(formatErrorMessage(err, '更新路由顺序失败'), 'danger');
    } finally {
      await refreshLiveData();
      if (mountedRef.current) setReordering(false);
    }
  };

  const handlePinFirstRoute = async (routeId: string) => {
    if (!canPin || !firstRouteItem || !harnessRoutesItem || !routeId || routeId.includes('[REDACTED]')) return;
    setReordering(true);
    try {
      if (!await haveCurrentSettings([firstRouteItem, harnessRoutesItem])) {
        throw new Error('设置已在别处更改或暂不可读取。请刷新路由。');
      }
      await saveSetting('harness.firstRoute', routeId, false, undefined, firstRouteItem.editRevision);
      if (!mountedRef.current) return;
      clearDraft('harness.firstRoute');
      await loadModels();
    } catch (err) {
      if (mountedRef.current) {
        pushToast(formatErrorMessage(err, '设置首选路由失败'), 'danger');
      }
    } finally {
      if (mountedRef.current) {
        setReordering(false);
      }
    }
  };

  const handleClearSecret = (item: SettingItemView) => {
    if (secretBusyKey !== null) return;
    const expectedRevision = Object.hasOwn(secretDraftRevisions.current, item.key)
      ? secretDraftRevisions.current[item.key]
      : item.editRevision;
    openConfirm({
      title: `确认清空凭据 ${item.key}？`,
      description: '清空后该外部端点凭据将恢复为未设置状态，对应工具可能暂停服务。',
      confirmLabel: '确认清空',
      danger: true,
      onConfirm: async () => {
        setSecretBusyKey(item.key);
        try {
          await resetSetting(item.key, Boolean(item.confirm), expectedRevision);
          if (!mountedRef.current) return;
          delete secretDraftRevisions.current[item.key];
          setSecretDrafts((prev) => {
            const next = { ...prev };
            delete next[item.key];
            return next;
          });
        } catch (err) {
          if (mountedRef.current) {
            pushToast(formatSettingWriteError(item, err, `清空 ${item.key} 失败`), 'danger');
          }
        } finally {
          if (mountedRef.current) {
            setSecretBusyKey(null);
          }
        }
      },
    });
  };

  const healthTone = (state?: string): 'success' | 'danger' | 'neutral' => {
    if (state === 'ok') return 'success';
    if (state === 'failed') return 'danger';
    return 'neutral';
  };

  const overallChainBadge = useMemo((): {
    tone: 'success' | 'warn' | 'danger' | 'neutral';
    label: string;
  } | null => {
    if (!modelsData) return null;
    if (modelsData.error) return { tone: 'danger', label: '路由配置无效' };
    if (modelsData.routes.length === 0) return { tone: 'warn', label: '未配置路由' };
    if (modelsData.allFailed) return { tone: 'danger', label: '全部路由异常' };
    if (modelsData.routes.some((r) => r.health?.state === 'failed')) {
      return { tone: 'warn', label: '部分路由异常' };
    }
    if (modelsData.routes.some((r) => r.health?.state === 'ok')) {
      return { tone: 'success', label: '链路可用' };
    }
    return { tone: 'warn', label: '尚未观测' };
  }, [modelsData]);

  const convNameMap = useMemo(() => buildConversationNameMap(conversations), [conversations]);

  const formatPriceLine = (route: DetailedModelRoute): string => {
    const p = route.price;
    if (!p) return '—';
    const sym = p.symbol || '';
    const unit = formatTokenUnit(p.unit);
    const parts: string[] = [];
    if (p.cacheMiss != null) parts.push(`输入 ${sym}${p.cacheMiss}`);
    if (p.cacheHit != null) parts.push(`命中 ${sym}${p.cacheHit}`);
    if (p.cacheWrite != null) parts.push(`写入 ${sym}${p.cacheWrite}`);
    if (p.output != null) parts.push(`输出 ${sym}${p.output}`);
    const prefix = p.label ? `${p.label} · ` : '';
    return `${prefix}${parts.join(' / ')} (${unit}${p.estimated ? ', 估算' : ''})`;
  };

  const decisionStatus = loading ? 'loading' : currentModels?.decisionState ?? 'unavailable';

  const routeErrors = [
    modelsData?.error,
    modelsData?.healthError,
    modelsData?.storeError,
  ].filter((e): e is string => Boolean(e));

  return (
    <div className="space-y-4">
      <Card className="p-4">
        <CardHeader
          title="全局模型路由链（Model route）"
          subtitle="通过设置索引 harness.routes 与 harness.firstRoute 控制路由优先级与实时健康状态"
          actions={
            <div className="flex flex-wrap items-center gap-2">
              {overallChainBadge && (
                <Badge tone={overallChainBadge.tone}>{overallChainBadge.label}</Badge>
              )}
              <Button
                size="sm"
                variant="secondary"
                disabled={loading}
                onClick={() => void loadModels({ syncSettings: true })}
              >
                <RefreshCw className={`h-3.5 w-3.5 ${loading ? 'animate-spin' : ''}`} />
                刷新路由
              </Button>
            </div>
          }
        />

        {routeErrors.length > 0 && (
          <Callout tone="warn" role="alert" compact className="mb-3">
            <div className="space-y-1">
              {routeErrors.map((errMsg, idx) => (
                <div key={idx}>{errMsg}</div>
              ))}
            </div>
          </Callout>
        )}

        {currentModels?.chainState === 'invalid-list' && (
          <Callout tone="warn" role="alert" compact className="mb-3">
            模型路由列表无效，决策路由暂不可核实。请修复 harness.routes 配置后刷新路由。
          </Callout>
        )}

        {currentModels?.chainState === 'missing-model' && (
          <Callout tone="warn" role="alert" compact className="mb-3">
            尚未配置普通对话模型。请配置 harness.model 或添加模型路由。
          </Callout>
        )}

        {decisionStatus === 'loading' && (
          <Callout tone="neutral" compact className="mb-3">
            正在加载模型路由详情，加载完成前不会变更路由设置。
          </Callout>
        )}

        {decisionStatus === 'off' && (
          <Callout tone="neutral" compact className="mb-3">
            决策调用已关闭。如需启用请配置 harness.decision.route 后刷新路由。
          </Callout>
        )}

        {decisionStatus === 'matched' && (
          <Callout tone="neutral" compact className="mb-3">
            决策调用使用下方标为「决策路由」的模型。
          </Callout>
        )}

        {decisionStatus === 'missing' && (
          <Callout tone="warn" role="alert" compact className="mb-3">
            已保存的决策路由不在当前列表中{currentModels?.decisionRoute ? `（${currentModels.decisionRoute}）` : ''}。请恢复对应模型路由后刷新路由，或将 harness.decision.route 设为空以关闭决策调用。
          </Callout>
        )}

        {decisionStatus === 'unavailable' && currentModels?.chainState !== 'invalid-list' && (
          <Callout tone="warn" role="alert" compact className="mb-3">
            {loadState === 'error'
              ? '决策路由暂不可核实。模型路由详情加载失败，请检查网络后刷新路由重试。'
              : '决策路由暂不可核实。请刷新路由或检查配置读取状态后再试。'}
          </Callout>
        )}

        {harnessRoutesItem?.redacted && (
          <Callout tone="neutral" compact className="mb-3">
            当前路由列表已脱敏，无法安全地重新排序或设置首选模型。
          </Callout>
        )}

        {!harnessRoutesItem?.redacted &&
          rawRoutesStored &&
          modelsData &&
          !modelsData.error &&
          !routesAlignedWithStored && (
            <Callout tone="warn" compact className="mb-3">
              当前设置缓存与实时模型路由列表尚未对齐，请点击「刷新路由」后再执行上下移排序。
            </Callout>
          )}

        {loading && !modelsData ? (
          <SkeletonLines lines={3} />
        ) : !modelsData || modelsData.routes.length === 0 ? (
          <EmptyState title="暂无配置模型路由" />
        ) : (
          <div className="space-y-2">
            {modelsData.routes.map((route, idx) => {
              const isFirst = authoritativeFirstRouteIndex === idx;
              const isDecisionRoute = authoritativeDecisionRouteIndex === idx;
              return (
                <div
                  key={`${route.id}-${idx}`}
                  className="rounded-md border border-hairline bg-subtle/35 p-3 text-compact"
                >
                  <div className="flex flex-wrap items-start justify-between gap-2">
                    <div className="space-y-1">
                      <div className="flex flex-wrap items-center gap-2">
                        <span className="font-mono font-semibold text-fg">
                          #{idx + 1} · {route.id}
                        </span>
                        <Badge tone={healthTone(route.health?.state)}>
                          {route.health?.state || 'unknown'}
                        </Badge>
                        {isFirst && <Badge tone="accent">当前首选</Badge>}
                        {isDecisionRoute && <Badge tone="accent">决策路由</Badge>}
                        {route.retry429 && <Badge tone="neutral">429 自动重试</Badge>}
                      </div>
                      <div className="font-mono text-micro text-fg-secondary">
                        model: {route.model} · effort: {route.reasoningEffort || 'default'} · maxOutputTokens:{' '}
                        {route.maxOutputTokens ?? 'default'}
                      </div>
                      <div className="text-micro text-fg-muted">
                        费率: {formatPriceLine(route)}
                        {route.health?.class ? ` · 异常类型: ${route.health.class}` : ''}
                        {route.health?.since
                          ? ` · 状态变更时间: ${formatDateTimeMs(route.health.since)}`
                          : ''}
                      </div>
                    </div>

                    <div className="flex flex-wrap items-center gap-1.5">
                      {firstRouteItem && !isFirst && (
                        <Button
                          size="sm"
                          variant="secondary"
                          disabled={!canPin || route.id.includes('[REDACTED]')}
                          onClick={() => void handlePinFirstRoute(route.id)}
                        >
                          <Star className="h-3 w-3" />
                          设为首选
                        </Button>
                      )}
                      {canReorderStoredRoutes && (
                        <>
                          <IconButton
                            size="sm"
                            variant="ghost"
                            label={`上移 ${route.id}`}
                            disabled={reordering || idx === 0}
                            onClick={() => void handleMoveRoute(idx, -1)}
                          >
                            <ArrowUp className="h-3.5 w-3.5" aria-hidden="true" />
                          </IconButton>
                          <IconButton
                            size="sm"
                            variant="ghost"
                            label={`下移 ${route.id}`}
                            disabled={reordering || idx === modelsData.routes.length - 1}
                            onClick={() => void handleMoveRoute(idx, 1)}
                          >
                            <ArrowDown className="h-3.5 w-3.5" aria-hidden="true" />
                          </IconButton>
                        </>
                      )}
                    </div>
                  </div>
                </div>
              );
            })}
          </div>
        )}
      </Card>

      <Card className="p-4">
        <CardHeader
          title="模型与推理参数"
          subtitle="路由、检索、时限和后台任务设置"
          actions={<Badge tone="neutral">{curatedModelSettings.length} 项</Badge>}
        />
        <TurnBudgetPreview
          routes={
            checkedModels && (!rawRoutesStored || routesAlignedWithStored) && !harnessRoutesItem?.redacted
              ? checkedModels.routes
              : null
          }
          implicit={harnessRoutesItem?.value === null}
          settings={curatedModelSettings}
          searchPolicy={settingsSearchPolicy}
          drafts={drafts}
          dirtyKeys={dirtyKeys}
        />
        <ModelWorkStatus models={checkedModels} />
        {settingsAvailable && curatedModelSettings.some(({ key }) => key === 'memory.digest.time') && (
          <DigestScheduleStatus revision={settingsMutationSeq} />
        )}
        {curatedModelSettings.length === 0 ? (
          <EmptyState title="暂无模型参数设置" />
        ) : (
          <div className="grid gap-3 md:grid-cols-2">
            {curatedModelSettings.map((item) => (
              <div
                key={item.key}
                data-setting-key={item.key}
                role={item.key === 'harness.routes' ? 'group' : undefined}
                aria-label={item.key === 'harness.routes' ? '路由链设置项' : undefined}
                className="rounded-md border border-hairline bg-subtle/35 p-3"
              >
                <div className="mb-2 flex items-center justify-between gap-2">
                  <div className="flex flex-wrap items-center gap-1.5">
                    <Badge tone="neutral">{formatAppliesLabel(item.applies)}</Badge>
                    {item.overriddenBy?.source && (
                      <Badge tone="warn">覆盖: {item.overriddenBy.source}</Badge>
                    )}
                  </div>
                  <button
                    type="button"
                    onClick={() => jumpToSetting(item.key)}
                    className="text-micro font-medium text-accent-fg hover:underline"
                  >
                    在设置库中定位
                  </button>
                </div>
                <SettingField
                  setting={item}
                  draftValue={drafts[item.key]}
                  disabled={secretBusyKey !== null || saving || !settingsAvailable || routeBlocked(item.key)}
                  onDraftChange={(next) => setDraft(item.key, next)}
                  onReset={() => handleReset(item.key)}
                />
              </div>
            ))}
          </div>
        )}
      </Card>

      <Card className="p-4">
        <CardHeader
          title="机密设置（端点 API 密钥）"
          subtitle="密钥须为 8–4096 字节可打印 ASCII（不含任何空格）；已保存密钥不在界面回显"
          actions={<KeyRound className="h-4 w-4 text-fg-muted" />}
        />
        {activeEndpointInfo.endpoint && (
          <div className="mb-3 flex flex-wrap items-center justify-between gap-2 rounded-md border border-hairline bg-subtle/50 px-3 py-2 text-compact">
            <div className="flex flex-wrap items-center gap-2">
              <span className="text-fg-secondary">当前生效模型接口地址：</span>
              <span className="font-mono font-medium text-fg">
                {activeEndpointInfo.endpoint}
              </span>
            </div>
            <Badge tone={activeEndpointInfo.source === 'settings' ? 'accent' : 'neutral'}>
              来源：
              {activeEndpointInfo.source === 'settings'
                ? '设置库覆盖 (harness.apiBaseUrl)'
                : activeEndpointInfo.source === 'config'
                  ? '配置文件覆盖 (config.json)'
                  : '默认基线 (dependencies.json)'}
            </Badge>
          </div>
        )}
        {secretSettings.length === 0 ? (
          <EmptyState title="当前设置索引中没有可编辑的端点凭据" />
        ) : (
          <div className="space-y-3">
            {secretSettings.map((item) => {
              const draft = secretDrafts[item.key] ?? '';
              const anySecretBusy = secretBusyKey !== null || saving || !settingsAvailable;
              const isFileFallback = item.key === 'harness.apiKey' && !item.isSet && item.source === 'file';
              const secretErr = draft.length > 0 ? validateSettingDraft(item, draft) : null;
              const inputId = `${secretIdPrefix}-${item.key}`;
              const errorId = `${secretIdPrefix}-${item.key}-err`;
              return (
                <div
                  key={item.key}
                  className="rounded-md border border-hairline bg-subtle/35 p-3 text-compact"
                >
                  <div className="mb-2 flex flex-wrap items-center justify-between gap-2">
                    <div>
                      <div className="flex flex-wrap items-center gap-2">
                        <label
                          htmlFor={inputId}
                          className="font-semibold text-fg"
                        >
                          {item.label}
                        </label>
                        {item.isSet ? (
                          <Badge tone="success">已设置（设置库绑定）</Badge>
                        ) : isFileFallback ? (
                          <Badge tone="accent">已设置（配置文件兜底）</Badge>
                        ) : item.boundElsewhere ? (
                          <Badge tone="warn">端点已变更，需重新输入</Badge>
                        ) : (
                          <Badge tone="warn">未设置</Badge>
                        )}
                        {isFileFallback && item.boundElsewhere && (
                          <Badge tone="neutral">另有其他端点绑定</Badge>
                        )}
                        <Badge tone="neutral">{formatAppliesLabel(item.applies)}</Badge>
                      </div>
                      <div className="mt-0.5 font-mono text-micro text-fg-muted">
                        {item.key}
                      </div>
                    </div>
                  </div>
                  <div className="flex flex-wrap items-center gap-2">
                    <TextInput
                      id={inputId}
                      type="password"
                      autoComplete="new-password"
                      value={draft}
                      disabled={anySecretBusy}
                      invalid={Boolean(secretErr)}
                      aria-describedby={secretErr ? errorId : undefined}
                      onChange={(e) => setSecretDraft(item, e.target.value)}
                      placeholder={
                        item.isSet
                          ? '输入新密钥以覆盖旧值'
                          : isFileFallback
                            ? '当前由 config/harness-api-key 兜底，输入新密钥可写入设置库'
                            : item.boundElsewhere
                              ? '端点已变更，请重新输入当前端点密钥（8-4096 ASCII）'
                              : '输入新密钥（8-4096 ASCII）'
                      }
                      className="min-w-[240px] flex-1"
                    />
                    <Button
                      size="sm"
                      variant="primary"
                      disabled={
                        anySecretBusy ||
                        draft.length === 0 ||
                        Boolean(secretErr) ||
                        (MODEL_CREDENTIAL_KEYS.has(item.key) && modelSaveTargetEndpoint === null)
                      }
                      onClick={() => void handleSaveSecret(item)}
                    >
                      保存密钥
                    </Button>
                    <Button
                      size="sm"
                      variant="ghost"
                      disabled={anySecretBusy || (!item.isSet && !item.boundElsewhere)}
                      onClick={() => handleClearSecret(item)}
                    >
                      清空凭据
                    </Button>
                  </div>
                  {secretErr && (
                    <p id={errorId} role="alert" className="mt-1.5 text-micro text-danger-fg">
                      {secretErr}
                    </p>
                  )}
                  <p className="mt-1.5 text-micro text-fg-muted">{item.hint}</p>
                </div>
              );
            })}
          </div>
        )}
      </Card>

      <Card className="p-4">
        <CardHeader
          title="按会话模型路由绑定"
          subtitle="查看各会话覆盖路由及实际解析顺位，可打开检视抽屉或直接跳转至会话页"
          actions={<Badge tone="neutral">{modelsData?.conversations.length ?? 0} 个会话</Badge>}
        />
        {!modelsData || modelsData.conversations.length === 0 ? (
          <EmptyState title="暂无会话路由记录" />
        ) : (
          <div className="overflow-x-auto">
            <table className="w-full border-collapse text-left text-compact">
              <thead className="border-b border-hairline bg-subtle text-fg-muted">
                <tr>
                  <th className="px-3 py-2 font-medium">会话</th>
                  <th className="px-3 py-2 font-medium">准入</th>
                  <th className="px-3 py-2 font-medium">存储覆盖</th>
                  <th className="px-3 py-2 font-medium">生效路由 / 顺位</th>
                  <th className="px-3 py-2 font-medium">链状态</th>
                  <th className="px-3 py-2 text-right font-medium">操作</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-hairline">
                {modelsData.conversations.map((conv) => {
                  const hasStoredRoute = Boolean(conv.stored);
                  const hasStoredNone = Boolean(conv.storedNone);
                  const isFromGlobalFirst = !hasStoredRoute && !hasStoredNone && Boolean(conv.route);
                  const fallbackOrderFirst = conv.order?.[0] || null;
                  const effectiveRoute =
                    conv.inChain && conv.route ? conv.route : fallbackOrderFirst || conv.route || null;
                  const sourceLabel = hasStoredRoute
                    ? '会话指定'
                    : isFromGlobalFirst
                      ? '全局首选'
                      : null;
                  return (
                    <tr key={conv.conversation} className="hover:bg-hover/60">
                      <td className="px-3 py-2">
                        <div className="font-medium text-fg">
                          {convNameMap.get(conv.conversation) || conv.conversation}
                        </div>
                        {convNameMap.get(conv.conversation) && (
                          <div className="font-mono text-micro text-fg-muted">
                            {conv.conversation}
                          </div>
                        )}
                      </td>
                      <td className="px-3 py-2">
                        <Badge tone={conv.admitted ? 'success' : 'neutral'}>
                          {conv.admitted ? '已准入' : '未准入'}
                        </Badge>
                      </td>
                      <td className="px-3 py-2 font-mono text-micro text-fg-secondary">
                        {conv.stored
                          ? conv.stored
                          : hasStoredNone
                            ? '已设为空（按链顺序）'
                            : '跟随全局'}
                      </td>
                      <td className="px-3 py-2 font-mono text-micro font-semibold text-fg">
                        {effectiveRoute ? (
                          conv.inChain ? (
                            <>
                              <span>{effectiveRoute}</span>
                              {sourceLabel && (
                                <span className="ml-1.5 font-sans font-normal text-fg-muted">
                                  ({sourceLabel})
                                </span>
                              )}
                            </>
                          ) : (
                            `顺位: ${effectiveRoute}`
                          )
                        ) : (
                          '—'
                        )}
                      </td>
                      <td className="px-3 py-2">
                        {hasStoredRoute ? (
                          <Badge tone={conv.inChain ? 'accent' : 'warn'}>
                            {conv.inChain ? '在链内（会话指定）' : '链外已回落（会话指定）'}
                          </Badge>
                        ) : hasStoredNone ? (
                          <Badge tone="neutral">
                            {fallbackOrderFirst ? '配置顺序（已设为空）' : '已设为空'}
                          </Badge>
                        ) : isFromGlobalFirst ? (
                          <Badge tone={conv.inChain ? 'accent' : 'warn'}>
                            {conv.inChain ? '在链内（全局首选）' : '链外已回落（全局首选）'}
                          </Badge>
                        ) : (
                          <Badge tone="neutral">
                            {fallbackOrderFirst ? '默认顺位（跟随全局）' : '未指定'}
                          </Badge>
                        )}
                      </td>
                      <td className="px-3 py-2 text-right">
                        <div className="inline-flex items-center gap-2.5">
                          <button
                            type="button"
                            onClick={() =>
                              setInspector({ kind: 'conversation', id: conv.conversation })
                            }
                            className="font-medium text-accent-fg hover:underline"
                          >
                            检视
                          </button>
                          <button
                            type="button"
                            onClick={() => {
                              navigate(
                                'conversations',
                                undefined,
                                `key=${encodeURIComponent(conv.conversation)}`,
                              );
                            }}
                            className="font-medium text-fg-secondary hover:text-accent-fg hover:underline"
                          >
                            前往会话页
                          </button>
                        </div>
                      </td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </div>
        )}
      </Card>
    </div>
  );
};
