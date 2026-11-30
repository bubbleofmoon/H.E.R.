import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { AlertTriangle, Plus, RefreshCw, X } from 'lucide-react';
import {
  SocialV1Config,
  SocialV1Snapshot,
  fetchSocialV1,
  flushSocialV1,
  saveSocialV1,
  setSocialV1Phase,
} from '../api/legacy';
import {
  Badge,
  BadgeTone,
  Button,
  Card,
  CardHeader,
  PageHeader,
  Switch,
} from '../components/Primitives';
import { useConsole } from '../stores/consoleStore';

type BooleanSocialKey =
  | 'enabled'
  | 'activeDurationEnabled'
  | 'burstEnabled'
  | 'proactiveEnabled';

type NumericSocialKey = Exclude<keyof SocialV1Config, BooleanSocialKey | 'mustReplyKeywords'>;

const BOOLEAN_KEYS: readonly BooleanSocialKey[] = [
  'enabled',
  'activeDurationEnabled',
  'burstEnabled',
  'proactiveEnabled',
];

const DEFAULT_SOCIAL_V1_CONFIG: SocialV1Config = {
  enabled: true,
  triggerProbability: 0.1,
  contextWindow: 20,
  activeCheckMinMs: 10000,
  activeCheckMaxMs: 30000,
  activeReplyDelayMinMs: 2000,
  activeReplyDelayMaxMs: 8000,
  activeDurationEnabled: true,
  activeDurationMinMs: 900000,
  activeDurationMaxMs: 1800 * 1000,
  idleWindowMs: 360000,
  idleRetryProbability: 0.25,
  idleRetryWaitMs: 120000,
  proactiveEnabled: true,
  proactiveIdleThresholdMs: 1800 * 1000,
  proactiveCheckMinMs: 2700 * 1000,
  proactiveCheckMaxMs: 5400 * 1000,
  proactiveProbability: 0.2,
  skipProbability: 0.15,
  surrenderProbability: 0,
  maxReplyChars: 500,
  mustReplyKeywords: ['deepseek', '小鲸鱼', '大肥鱼', '鲸鱼', 'd指导', '在吗'],
  burstEnabled: true,
  burstIntervalMinMs: 1000,
  burstIntervalMaxMs: 3000,
  longGapProbability: 0.1,
  longGapMinMs: 2500,
  longGapMaxMs: 5000,
};

interface NumberFieldSpec {
  key: NumericSocialKey;
  label: string;
  step?: string;
  min?: number;
  max?: number;
  integer?: boolean;
}

const RESERVED1_FIELDS: NumberFieldSpec[] = [
  { key: 'triggerProbability', label: '触发概率 (0-1)', step: '0.01', min: 0, max: 1 },
  { key: 'contextWindow', label: '上下文窗口条数 (1-100)', step: '1', min: 1, max: 100, integer: true },
  { key: 'activeCheckMinMs', label: '活跃检查最小间隔 (ms)', step: '100', min: 0, integer: true },
  { key: 'activeCheckMaxMs', label: '活跃检查最大间隔 (ms)', step: '100', min: 0, integer: true },
  { key: 'activeReplyDelayMinMs', label: '活跃回复最小延迟 (ms)', step: '100', min: 0, integer: true },
  { key: 'activeReplyDelayMaxMs', label: '活跃回复最大延迟 (ms)', step: '100', min: 0, integer: true },
  { key: 'activeDurationMinMs', label: '活跃持续最小时长 (ms)', step: '100', min: 0, integer: true },
  { key: 'activeDurationMaxMs', label: '活跃持续最大时长 (ms)', step: '100', min: 0, integer: true },
  { key: 'idleWindowMs', label: '进入空闲窗口 (ms)', step: '1000', min: 0, integer: true },
  { key: 'idleRetryProbability', label: '空闲重试概率 (0-1)', step: '0.01', min: 0, max: 1 },
  { key: 'idleRetryWaitMs', label: '空闲重试等待 (ms)', step: '1000', min: 0, integer: true },
  { key: 'burstIntervalMinMs', label: '分条间隔最小 (ms)', step: '100', min: 0, integer: true },
  { key: 'burstIntervalMaxMs', label: '分条间隔最大 (ms)', step: '100', min: 0, integer: true },
  { key: 'longGapProbability', label: '长停顿概率 (0-1)', step: '0.01', min: 0, max: 1 },
  { key: 'longGapMinMs', label: '长停顿最小 (ms)', step: '100', min: 0, integer: true },
  { key: 'longGapMaxMs', label: '长停顿最大 (ms)', step: '100', min: 0, integer: true },
  { key: 'proactiveIdleThresholdMs', label: '主动开口空闲阈值 (ms)', step: '1000', min: 0, integer: true },
  { key: 'proactiveCheckMinMs', label: '主动检查最小间隔 (ms)', step: '1000', min: 0, integer: true },
  { key: 'proactiveCheckMaxMs', label: '主动检查最大间隔 (ms)', step: '1000', min: 0, integer: true },
  { key: 'proactiveProbability', label: '主动开话题概率 (0-1)', step: '0.01', min: 0, max: 1 },
  { key: 'skipProbability', label: '跳过回复概率 (0-1)', step: '0.01', min: 0, max: 1 },
  { key: 'surrenderProbability', label: '让出话题概率 (0-1)', step: '0.01', min: 0, max: 1 },
  { key: 'maxReplyChars', label: '单次回复最大字符数 (0 默认 500)', step: '10', min: 0, integer: true },
];

function createFieldGenMap(): Record<keyof SocialV1Config, number> {
  const gen = {
    enabled: 0,
    activeDurationEnabled: 0,
    burstEnabled: 0,
    proactiveEnabled: 0,
    mustReplyKeywords: 0,
  } as Record<keyof SocialV1Config, number>;
  for (const f of RESERVED1_FIELDS) {
    gen[f.key] = 0;
  }
  return gen;
}

function parseLegacyNumber(v: unknown, fallback: number): number {
  if (typeof v === 'number') {
    return Number.isFinite(v) ? v : fallback;
  }
  if (typeof v === 'string') {
    const trimmed = v.trim();
    if (trimmed === '') return 0;
    const parsed = Number(trimmed);
    return Number.isFinite(parsed) ? parsed : fallback;
  }
  return fallback;
}

function normalizeSocialConfig(raw?: Partial<SocialV1Config> | null): SocialV1Config {
  const src = raw ?? {};
  const bool = (v: unknown, fb: boolean) => (typeof v === 'boolean' ? v : fb);
  return {
    enabled: bool(src.enabled, DEFAULT_SOCIAL_V1_CONFIG.enabled),
    triggerProbability: parseLegacyNumber(
      src.triggerProbability,
      DEFAULT_SOCIAL_V1_CONFIG.triggerProbability,
    ),
    contextWindow: parseLegacyNumber(src.contextWindow, DEFAULT_SOCIAL_V1_CONFIG.contextWindow),
    activeCheckMinMs: parseLegacyNumber(
      src.activeCheckMinMs,
      DEFAULT_SOCIAL_V1_CONFIG.activeCheckMinMs,
    ),
    activeCheckMaxMs: parseLegacyNumber(
      src.activeCheckMaxMs,
      DEFAULT_SOCIAL_V1_CONFIG.activeCheckMaxMs,
    ),
    activeReplyDelayMinMs: parseLegacyNumber(
      src.activeReplyDelayMinMs,
      DEFAULT_SOCIAL_V1_CONFIG.activeReplyDelayMinMs,
    ),
    activeReplyDelayMaxMs: parseLegacyNumber(
      src.activeReplyDelayMaxMs,
      DEFAULT_SOCIAL_V1_CONFIG.activeReplyDelayMaxMs,
    ),
    activeDurationEnabled: bool(
      src.activeDurationEnabled,
      DEFAULT_SOCIAL_V1_CONFIG.activeDurationEnabled,
    ),
    activeDurationMinMs: parseLegacyNumber(
      src.activeDurationMinMs,
      DEFAULT_SOCIAL_V1_CONFIG.activeDurationMinMs,
    ),
    activeDurationMaxMs: parseLegacyNumber(
      src.activeDurationMaxMs,
      DEFAULT_SOCIAL_V1_CONFIG.activeDurationMaxMs,
    ),
    idleWindowMs: parseLegacyNumber(src.idleWindowMs, DEFAULT_SOCIAL_V1_CONFIG.idleWindowMs),
    idleRetryProbability: parseLegacyNumber(
      src.idleRetryProbability,
      DEFAULT_SOCIAL_V1_CONFIG.idleRetryProbability,
    ),
    idleRetryWaitMs: parseLegacyNumber(src.idleRetryWaitMs, DEFAULT_SOCIAL_V1_CONFIG.idleRetryWaitMs),
    proactiveEnabled: bool(src.proactiveEnabled, DEFAULT_SOCIAL_V1_CONFIG.proactiveEnabled),
    proactiveIdleThresholdMs: parseLegacyNumber(
      src.proactiveIdleThresholdMs,
      DEFAULT_SOCIAL_V1_CONFIG.proactiveIdleThresholdMs,
    ),
    proactiveCheckMinMs: parseLegacyNumber(
      src.proactiveCheckMinMs,
      DEFAULT_SOCIAL_V1_CONFIG.proactiveCheckMinMs,
    ),
    proactiveCheckMaxMs: parseLegacyNumber(
      src.proactiveCheckMaxMs,
      DEFAULT_SOCIAL_V1_CONFIG.proactiveCheckMaxMs,
    ),
    proactiveProbability: parseLegacyNumber(
      src.proactiveProbability,
      DEFAULT_SOCIAL_V1_CONFIG.proactiveProbability,
    ),
    skipProbability: parseLegacyNumber(
      src.skipProbability,
      DEFAULT_SOCIAL_V1_CONFIG.skipProbability,
    ),
    surrenderProbability: parseLegacyNumber(
      src.surrenderProbability,
      DEFAULT_SOCIAL_V1_CONFIG.surrenderProbability,
    ),
    maxReplyChars: parseLegacyNumber(src.maxReplyChars, DEFAULT_SOCIAL_V1_CONFIG.maxReplyChars),
    mustReplyKeywords: Array.isArray(src.mustReplyKeywords)
      ? src.mustReplyKeywords.map((item) => String(item)).filter((item) => item.length > 0)
      : [...DEFAULT_SOCIAL_V1_CONFIG.mustReplyKeywords],
    burstEnabled: bool(src.burstEnabled, DEFAULT_SOCIAL_V1_CONFIG.burstEnabled),
    burstIntervalMinMs: parseLegacyNumber(
      src.burstIntervalMinMs,
      DEFAULT_SOCIAL_V1_CONFIG.burstIntervalMinMs,
    ),
    burstIntervalMaxMs: parseLegacyNumber(
      src.burstIntervalMaxMs,
      DEFAULT_SOCIAL_V1_CONFIG.burstIntervalMaxMs,
    ),
    longGapProbability: parseLegacyNumber(
      src.longGapProbability,
      DEFAULT_SOCIAL_V1_CONFIG.longGapProbability,
    ),
    longGapMinMs: parseLegacyNumber(src.longGapMinMs, DEFAULT_SOCIAL_V1_CONFIG.longGapMinMs),
    longGapMaxMs: parseLegacyNumber(src.longGapMaxMs, DEFAULT_SOCIAL_V1_CONFIG.longGapMaxMs),
  };
}

function buildNumberInputs(cfg: SocialV1Config): Record<NumericSocialKey, string> {
  const out = {} as Record<NumericSocialKey, string>;
  for (const field of RESERVED1_FIELDS) {
    out[field.key] = String(cfg[field.key]);
  }
  return out;
}

function buildBoolDraft(cfg: SocialV1Config): Record<BooleanSocialKey, boolean> {
  return {
    enabled: cfg.enabled,
    activeDurationEnabled: cfg.activeDurationEnabled,
    burstEnabled: cfg.burstEnabled,
    proactiveEnabled: cfg.proactiveEnabled,
  };
}

function phaseMeta(phase: string): { label: string; tone: BadgeTone } {
  switch (phase) {
    case 'active':
      return { label: '活跃 (active)', tone: 'success' };
    case 'probing':
      return { label: '探测中 (probing)', tone: 'accent' };
    case 'exiting':
      return { label: '退场中 (exiting)', tone: 'warn' };
    case 'idle':
      return { label: '空闲 (idle)', tone: 'neutral' };
    default:
      return { label: phase, tone: 'neutral' };
  }
}

export const LegacyPage: React.FC = () => {
  const { pushToast, setDirtyEntry } = useConsole();

  const [loading, setLoading] = useState(true);
  const [saving, setSaving] = useState(false);
  const [actionBusy, setActionBusy] = useState(false);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [snapshot, setSnapshot] = useState<SocialV1Snapshot | null>(null);
  const [boolDraft, setBoolDraft] = useState<Record<BooleanSocialKey, boolean> | null>(null);
  const [numberInputs, setNumberInputs] = useState<Record<NumericSocialKey, string> | null>(null);
  const [keywordsDraft, setKeywordsDraft] = useState<string[]>([]);
  const [newKeyword, setNewKeyword] = useState('');

  const loadSeqRef = useRef(0);
  const activeLoadsRef = useRef(0);
  const saveEpochRef = useRef(0);
  const mountedRef = useRef(true);
  const savingRef = useRef(false);
  const snapshotRef = useRef<SocialV1Snapshot | null>(null);
  const boolDraftRef = useRef<Record<BooleanSocialKey, boolean> | null>(null);
  const numberInputsRef = useRef<Record<NumericSocialKey, string> | null>(null);
  const keywordsDraftRef = useRef<string[]>([]);
  const fieldGenRef = useRef<Record<keyof SocialV1Config, number>>(createFieldGenMap());

  useEffect(() => {
    snapshotRef.current = snapshot;
    boolDraftRef.current = boolDraft;
    numberInputsRef.current = numberInputs;
    keywordsDraftRef.current = keywordsDraft;
  }, [snapshot, boolDraft, numberInputs, keywordsDraft]);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const bumpFieldGen = useCallback((key: keyof SocialV1Config) => {
    fieldGenRef.current[key] = (fieldGenRef.current[key] ?? 0) + 1;
  }, []);

  const bumpAllFieldGens = useCallback(() => {
    const next = fieldGenRef.current;
    for (const k of Object.keys(next) as (keyof SocialV1Config)[]) {
      next[k] = (next[k] ?? 0) + 1;
    }
  }, []);

  const syncAllDraftsFromConfig = useCallback((cfg: SocialV1Config) => {
    const normalized = normalizeSocialConfig(cfg);
    setBoolDraft(buildBoolDraft(normalized));
    setNumberInputs(buildNumberInputs(normalized));
    setKeywordsDraft([...normalized.mustReplyKeywords]);
  }, []);

  const mergeServerConfigPreservingDirty = useCallback(
    (
      nextCfg: SocialV1Config,
      preserveDirty: boolean,
      startGen: Record<keyof SocialV1Config, number>,
    ) => {
      const prevBase = snapshotRef.current?.config;
      const curBool = boolDraftRef.current;
      const curNums = numberInputsRef.current;
      const curKw = keywordsDraftRef.current;

      if (!prevBase || !curBool || !curNums) {
        syncAllDraftsFromConfig(nextCfg);
        return;
      }

      const nextBool = buildBoolDraft(nextCfg);
      for (const key of BOOLEAN_KEYS) {
        const editedDuringLoad = fieldGenRef.current[key] !== startGen[key];
        const dirtyBeforeLoad = preserveDirty && curBool[key] !== prevBase[key];
        if (editedDuringLoad || dirtyBeforeLoad) {
          nextBool[key] = curBool[key];
        }
      }

      const nextNums = buildNumberInputs(nextCfg);
      for (const field of RESERVED1_FIELDS) {
        const editedDuringLoad = fieldGenRef.current[field.key] !== startGen[field.key];
        const rawText = curNums[field.key].trim();
        const parsed = rawText === '' ? NaN : Number(rawText);
        const dirtyBeforeLoad =
          preserveDirty && (!Number.isFinite(parsed) || parsed !== prevBase[field.key]);
        if (editedDuringLoad || dirtyBeforeLoad) {
          nextNums[field.key] = curNums[field.key];
        }
      }

      const editedKwDuringLoad =
        fieldGenRef.current.mustReplyKeywords !== startGen.mustReplyKeywords;
      const kwDirtyBeforeLoad =
        preserveDirty && JSON.stringify(curKw) !== JSON.stringify(prevBase.mustReplyKeywords);
      setBoolDraft(nextBool);
      setNumberInputs(nextNums);
      setKeywordsDraft(
        editedKwDuringLoad || kwDirtyBeforeLoad ? [...curKw] : [...nextCfg.mustReplyKeywords],
      );
    },
    [syncAllDraftsFromConfig],
  );

  const loadAll = useCallback(
    async (opts?: { preserveDirty?: boolean }) => {
      const seq = ++loadSeqRef.current;
      const startedDuringSocialSave = savingRef.current;
      const socialEpoch = saveEpochRef.current;
      const startGen = { ...fieldGenRef.current };

      activeLoadsRef.current += 1;
      setLoading(true);
      setLoadError(null);

      try {
        const v1 = await fetchSocialV1();
        if (!mountedRef.current) return;

        if (seq === loadSeqRef.current) {
          const normalized = normalizeSocialConfig(v1.config);
          if (!startedDuringSocialSave && socialEpoch === saveEpochRef.current && !savingRef.current) {
            mergeServerConfigPreservingDirty(normalized, Boolean(opts?.preserveDirty), startGen);
            setSnapshot({ ...v1, config: normalized });
          } else {
            setSnapshot((prev) => ({
              config: prev ? prev.config : normalized,
              pendingSummaries: v1.pendingSummaries,
              states: v1.states,
            }));
          }
        }
      } catch (err) {
        if (mountedRef.current && seq === loadSeqRef.current) {
          setLoadError(err instanceof Error ? err.message : '加载一代仿真配置失败');
        }
      } finally {
        activeLoadsRef.current = Math.max(0, activeLoadsRef.current - 1);
        if (mountedRef.current) {
          setLoading(activeLoadsRef.current > 0);
        }
      }
    },
    [mergeServerConfigPreservingDirty],
  );

  useEffect(() => {
    let cancelled = false;
    void Promise.resolve().then(() => {
      if (!cancelled) {
        void loadAll({ preserveDirty: false });
      }
    });
    return () => {
      cancelled = true;
    };
  }, [loadAll]);

  const dirtyCount = useMemo(() => {
    if (!snapshot || !boolDraft || !numberInputs) return 0;
    const base = snapshot.config;
    let count = 0;
    for (const key of BOOLEAN_KEYS) {
      if (boolDraft[key] !== base[key]) count += 1;
    }
    for (const field of RESERVED1_FIELDS) {
      const rawText = numberInputs[field.key].trim();
      const parsed = rawText === '' ? NaN : Number(rawText);
      if (!Number.isFinite(parsed) || parsed !== base[field.key]) {
        count += 1;
      }
    }
    if (JSON.stringify(keywordsDraft) !== JSON.stringify(base.mustReplyKeywords)) {
      count += 1;
    }
    return count;
  }, [snapshot, boolDraft, numberInputs, keywordsDraft]);

  const handleSaveConfig = useCallback(async () => {
    if (!snapshot || !boolDraft || !numberInputs || savingRef.current) return;

    const saveStartGen = { ...fieldGenRef.current };
    const payload: Partial<SocialV1Config> = {};

    for (const key of BOOLEAN_KEYS) {
      if (boolDraft[key] !== snapshot.config[key]) {
        payload[key] = boolDraft[key];
      }
    }

    for (const field of RESERVED1_FIELDS) {
      const rawText = numberInputs[field.key].trim();
      const parsed = rawText === '' ? NaN : Number(rawText);
      if (Number.isFinite(parsed) && parsed === snapshot.config[field.key]) {
        continue;
      }
      if (!rawText) {
        pushToast(`${field.label} 不能为空`, 'warn');
        return;
      }
      if (!Number.isFinite(parsed)) {
        pushToast(`${field.label} 必须是有效数字`, 'warn');
        return;
      }
      if (field.integer && !Number.isInteger(parsed)) {
        pushToast(`${field.label} 必须是整数`, 'warn');
        return;
      }
      if (field.min !== undefined && parsed < field.min) {
        pushToast(`${field.label} 不能小于 ${field.min}`, 'warn');
        return;
      }
      if (field.max !== undefined && parsed > field.max) {
        pushToast(`${field.label} 不能大于 ${field.max}`, 'warn');
        return;
      }
      payload[field.key] = parsed;
    }

    if (JSON.stringify(keywordsDraft) !== JSON.stringify(snapshot.config.mustReplyKeywords)) {
      payload.mustReplyKeywords = [...keywordsDraft];
    }

    if (Object.keys(payload).length === 0) {
      return;
    }

    saveEpochRef.current += 1;
    savingRef.current = true;
    setSaving(true);
    try {
      const res = await saveSocialV1(payload);
      if (!mountedRef.current) return;
      saveEpochRef.current += 1;
      const normalized = normalizeSocialConfig(res.config);
      setSnapshot((prev) => (prev ? { ...prev, config: normalized } : prev));

      const latestBool = boolDraftRef.current;
      if (latestBool) {
        const nextBool = buildBoolDraft(normalized);
        for (const key of BOOLEAN_KEYS) {
          if (fieldGenRef.current[key] !== saveStartGen[key]) {
            nextBool[key] = latestBool[key];
          }
        }
        setBoolDraft(nextBool);
      }

      const latestNums = numberInputsRef.current;
      if (latestNums) {
        const nextNums = buildNumberInputs(normalized);
        for (const field of RESERVED1_FIELDS) {
          if (fieldGenRef.current[field.key] !== saveStartGen[field.key]) {
            nextNums[field.key] = latestNums[field.key];
          }
        }
        setNumberInputs(nextNums);
      }

      if (fieldGenRef.current.mustReplyKeywords !== saveStartGen.mustReplyKeywords) {
        setKeywordsDraft([...keywordsDraftRef.current]);
      } else {
        setKeywordsDraft([...normalized.mustReplyKeywords]);
      }

      pushToast('已保存一代仿真参数', 'success');
    } catch (err) {
      if (mountedRef.current) {
        pushToast(err instanceof Error ? err.message : '保存失败', 'danger');
      }
    } finally {
      savingRef.current = false;
      if (mountedRef.current) {
        setSaving(false);
      }
    }
  }, [snapshot, boolDraft, numberInputs, keywordsDraft, pushToast]);

  const handleDiscardConfig = useCallback(() => {
    if (snapshot) {
      bumpAllFieldGens();
      syncAllDraftsFromConfig(snapshot.config);
    }
  }, [snapshot, bumpAllFieldGens, syncAllDraftsFromConfig]);

  useEffect(() => {
    if (dirtyCount > 0) {
      setDirtyEntry({
        count: dirtyCount,
        label: '一代仿真配置有未保存的更改',
        onSave: handleSaveConfig,
        onDiscard: handleDiscardConfig,
      });
    } else {
      setDirtyEntry(null);
    }
    return () => setDirtyEntry(null);
  }, [dirtyCount, handleSaveConfig, handleDiscardConfig, setDirtyEntry]);

  const handleAddKeyword = () => {
    if (!newKeyword.trim()) return;
    if (!keywordsDraft.includes(newKeyword)) {
      bumpFieldGen('mustReplyKeywords');
      setKeywordsDraft([...keywordsDraft, newKeyword]);
    }
    setNewKeyword('');
  };

  const handleFlush = async (key?: string) => {
    if (actionBusy) return;
    setActionBusy(true);
    try {
      await flushSocialV1(key);
      if (!mountedRef.current) return;
      pushToast(key ? `已刷新 ${key} 的一代仿真队列` : '已刷新全部一代仿真队列', 'success');
      await loadAll({ preserveDirty: true });
    } catch (err) {
      if (mountedRef.current) {
        pushToast(err instanceof Error ? err.message : '刷新队列失败', 'danger');
      }
    } finally {
      if (mountedRef.current) {
        setActionBusy(false);
      }
    }
  };

  const handlePhaseChange = async (key: string, phase: 'active' | 'idle') => {
    if (actionBusy) return;
    setActionBusy(true);
    try {
      await setSocialV1Phase(key, phase);
      if (!mountedRef.current) return;
      pushToast(`${key} 阶段已切换为 ${phase === 'active' ? '活跃' : '空闲'}`, 'success');
      await loadAll({ preserveDirty: true });
    } catch (err) {
      if (mountedRef.current) {
        pushToast(err instanceof Error ? err.message : '切换阶段失败', 'danger');
      }
    } finally {
      if (mountedRef.current) {
        setActionBusy(false);
      }
    }
  };

  const conversationKeys = useMemo(() => {
    const set = new Set<string>();
    if (snapshot) {
      for (const k of Object.keys(snapshot.states || {})) set.add(k);
      for (const k of Object.keys(snapshot.pendingSummaries || {})) set.add(k);
    }
    return Array.from(set).sort();
  }, [snapshot]);

  return (
    <div className="space-y-4">
      <PageHeader
        title="旧版工具隔离区"
        description="集中收纳将在 #78 移除的一代仿真（reserved）旧工具，日常运维请使用主导航页。"
        badge={<Badge tone="warn">#78 待退役</Badge>}
        actions={
          <Button
            size="sm"
            variant="secondary"
            disabled={loading}
            onClick={() => void loadAll({ preserveDirty: true })}
          >
            <RefreshCw className={`h-3.5 w-3.5 ${loading ? 'animate-spin' : ''}`} />
            刷新状态
          </Button>
        }
      />

      <Card className="border-amber-300 bg-[var(--warn-soft)]/50 px-4 py-3 dark:border-amber-900">
        <div className="flex items-start gap-2.5 text-xs text-[var(--warn)]">
          <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" />
          <div className="space-y-1">
            <div className="font-semibold">隔离区说明：以下旧版功能计划于 #78 统一退役删除</div>
            <p className="text-[var(--text-secondary)]">
              当前隔离仅用于平滑过渡。新一代控制台已在「总览」「会话」「参与模式与参数」与「模型与用量」中提供原生替代能力。
            </p>
          </div>
        </div>
      </Card>

      {loadError && (
        <Card className="px-4 py-3 text-xs text-[var(--danger)]">{loadError}</Card>
      )}

      <Card>
        <CardHeader
          title="一代仿真（reserved）参数与状态"
          subtitle="对应 /api/social* 接口：活跃超时、分条停顿、主动开话题与待摘要队列刷新"
          actions={
            <div className="flex items-center gap-2">
              <Button
                size="sm"
                variant="secondary"
                disabled={actionBusy}
                onClick={() => void handleFlush()}
              >
                刷新全部待处理队列
              </Button>
              <Button
                size="sm"
                variant="primary"
                disabled={saving || dirtyCount === 0}
                onClick={() => void handleSaveConfig()}
              >
                {saving ? '保存中…' : '保存参数'}
              </Button>
            </div>
          }
        />
        {boolDraft && numberInputs ? (
          <div className="space-y-4 p-4">
            <div className="grid gap-3 sm:grid-cols-2 lg:grid-cols-4">
              <div className="flex items-center justify-between rounded-md border border-[var(--border-hairline)] px-3 py-2 text-xs">
                <label htmlFor="legacy-switch-enabled">启用一代仿真</label>
                <Switch
                  id="legacy-switch-enabled"
                  checked={boolDraft.enabled}
                  onChange={(next) => {
                    bumpFieldGen('enabled');
                    setBoolDraft({ ...boolDraft, enabled: next });
                  }}
                  label="启用一代仿真"
                />
              </div>
              <div className="flex items-center justify-between rounded-md border border-[var(--border-hairline)] px-3 py-2 text-xs">
                <label htmlFor="legacy-switch-active-duration">启用活跃持续上限</label>
                <Switch
                  id="legacy-switch-active-duration"
                  checked={boolDraft.activeDurationEnabled}
                  onChange={(next) => {
                    bumpFieldGen('activeDurationEnabled');
                    setBoolDraft({ ...boolDraft, activeDurationEnabled: next });
                  }}
                  label="启用活跃持续上限"
                />
              </div>
              <div className="flex items-center justify-between rounded-md border border-[var(--border-hairline)] px-3 py-2 text-xs">
                <label htmlFor="legacy-switch-burst">启用分条发送（Burst）</label>
                <Switch
                  id="legacy-switch-burst"
                  checked={boolDraft.burstEnabled}
                  onChange={(next) => {
                    bumpFieldGen('burstEnabled');
                    setBoolDraft({ ...boolDraft, burstEnabled: next });
                  }}
                  label="启用分条发送"
                />
              </div>
              <div className="flex items-center justify-between rounded-md border border-[var(--border-hairline)] px-3 py-2 text-xs">
                <label htmlFor="legacy-switch-proactive">启用主动开话题</label>
                <Switch
                  id="legacy-switch-proactive"
                  checked={boolDraft.proactiveEnabled}
                  onChange={(next) => {
                    bumpFieldGen('proactiveEnabled');
                    setBoolDraft({ ...boolDraft, proactiveEnabled: next });
                  }}
                  label="启用主动开话题"
                />
              </div>
            </div>

            <div className="grid gap-3 sm:grid-cols-2 lg:grid-cols-4">
              {RESERVED1_FIELDS.map((field) => (
                <label key={field.key} className="space-y-1 text-xs">
                  <span className="block text-[var(--text-secondary)]">{field.label}</span>
                  <input
                    type="number"
                    step={field.step ?? '1'}
                    min={field.min}
                    max={field.max}
                    value={numberInputs[field.key]}
                    onChange={(e) => {
                      bumpFieldGen(field.key);
                      setNumberInputs({ ...numberInputs, [field.key]: e.target.value });
                    }}
                    className="h-8 w-full rounded border border-[var(--border-strong)] bg-[var(--bg-surface)] px-2.5 text-xs tabular-nums text-[var(--text-primary)] focus:border-[var(--accent)] focus:outline-none"
                  />
                </label>
              ))}
            </div>

            <div className="space-y-2 text-xs">
              <span className="block text-[var(--text-secondary)]">
                必回关键词（按完整词条保存，支持包含逗号与空格的精确匹配）
              </span>
              <div className="flex flex-wrap gap-1.5">
                {keywordsDraft.length === 0 ? (
                  <span className="text-[var(--text-muted)]">暂无必回关键词</span>
                ) : (
                  keywordsDraft.map((kw, index) => (
                    <span
                      key={`${kw}-${index}`}
                      className="inline-flex items-center gap-1 rounded border border-[var(--border-hairline)] bg-[var(--bg-subtle)] px-2 py-0.5 font-mono text-[var(--text-primary)]"
                    >
                      <span className="whitespace-pre">{kw}</span>
                      <button
                        type="button"
                        aria-label={`移除关键词 ${kw}`}
                        onClick={() => {
                          bumpFieldGen('mustReplyKeywords');
                          setKeywordsDraft(keywordsDraft.filter((_, idx) => idx !== index));
                        }}
                        className="rounded p-0.5 text-[var(--text-muted)] hover:text-[var(--danger)]"
                      >
                        <X className="h-3 w-3" />
                      </button>
                    </span>
                  ))
                )}
              </div>
              <div className="flex items-center gap-2">
                <input
                  type="text"
                  value={newKeyword}
                  onChange={(e) => setNewKeyword(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === 'Enter') {
                      e.preventDefault();
                      handleAddKeyword();
                    }
                  }}
                  placeholder="输入新关键词后点击添加…"
                  className="h-8 max-w-xs flex-1 rounded border border-[var(--border-strong)] bg-[var(--bg-surface)] px-2.5 text-xs text-[var(--text-primary)] focus:border-[var(--accent)] focus:outline-none"
                />
                <Button size="sm" variant="secondary" onClick={handleAddKeyword}>
                  <Plus className="h-3.5 w-3.5" />
                  添加关键词
                </Button>
              </div>
            </div>

            <div className="overflow-x-auto rounded-md border border-[var(--border-hairline)]">
              <table className="w-full border-collapse text-left text-xs">
                <thead className="bg-[var(--bg-subtle)] text-[var(--text-secondary)]">
                  <tr>
                    <th className="px-3 py-2 font-medium">会话</th>
                    <th className="px-3 py-2 font-medium">当前阶段</th>
                    <th className="px-3 py-2 font-medium">待摘要条数</th>
                    <th className="px-3 py-2 font-medium text-right">操作</th>
                  </tr>
                </thead>
                <tbody className="divide-y divide-[var(--border-hairline)]">
                  {conversationKeys.length === 0 ? (
                    <tr>
                      <td colSpan={4} className="px-3 py-4 text-center text-[var(--text-muted)]">
                        当前无一代仿真会话状态或待处理摘要
                      </td>
                    </tr>
                  ) : (
                    conversationKeys.map((key) => {
                      const phase = snapshot?.states[key]?.phase || 'idle';
                      const meta = phaseMeta(phase);
                      const pending = snapshot?.pendingSummaries[key] ?? 0;
                      return (
                        <tr key={key}>
                          <td className="px-3 py-2 font-mono">{key}</td>
                          <td className="px-3 py-2">
                            <Badge tone={meta.tone}>{meta.label}</Badge>
                          </td>
                          <td className="px-3 py-2 tabular-nums">{pending}</td>
                          <td className="px-3 py-2 text-right">
                            <div className="inline-flex items-center gap-1.5">
                              {phase !== 'active' && (
                                <Button
                                  size="sm"
                                  variant="ghost"
                                  disabled={actionBusy}
                                  onClick={() => void handlePhaseChange(key, 'active')}
                                >
                                  切换为活跃
                                </Button>
                              )}
                              {phase !== 'idle' && (
                                <Button
                                  size="sm"
                                  variant="ghost"
                                  disabled={actionBusy}
                                  onClick={() => void handlePhaseChange(key, 'idle')}
                                >
                                  切换为空闲
                                </Button>
                              )}
                              <Button
                                size="sm"
                                variant="secondary"
                                disabled={actionBusy}
                                onClick={() => void handleFlush(key)}
                              >
                                刷新队列
                              </Button>
                            </div>
                          </td>
                        </tr>
                      );
                    })
                  )}
                </tbody>
              </table>
            </div>
          </div>
        ) : (
          <div className="p-4 text-xs text-[var(--text-muted)]">
            {loading ? '加载一代仿真状态中…' : '暂无一代仿真配置数据'}
          </div>
        )}
      </Card>
    </div>
  );
};
