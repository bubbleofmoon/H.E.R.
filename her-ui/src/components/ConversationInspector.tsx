import React, { useCallback, useEffect, useId, useRef, useState } from 'react';
import { AlertTriangle, Eye, History, RefreshCw, Zap } from 'lucide-react';
import { ApiRequestError } from '../api/client';
import {
  ConversationStateDetail,
  InboundGap,
  ModelRoutesResponse,
  PersonaListResponse,
  SendOutboxBatch,
  SettingsHistoryEntry,
  TurnRecord,
  assignConversationPersona,
  changeConversationScope,
  fetchConversationSettings,
  fetchConversationSettingsHistory,
  fetchConversationState,
  fetchInboundGaps,
  fetchInitialPrompt,
  fetchModelRoutes,
  fetchPersonasList,
  fetchSendOutbox,
  fetchSessions,
  fetchTurns,
  persistLiveRestartBanner,
  clearConversationHistory,
  resetConversationSetting,
  resetSession,
  resolveTurn,
  retryInboundGaps,
  saveInitialPrompt,
  setConversationSetting,
  undoSetting,
  wakeConversation,
} from '../api/run';
import {
  Badge,
  Button,
  Callout,
  Card,
  Select,
  Tabs,
  Textarea,
} from './Primitives';
import { useConsole } from '../stores/consoleStore';
import { InspectTurnButton, RetainedTurnDialog, type TurnInspection } from './RetainedTurnList';
import { useLatestCallback } from '../utils/herHelpers';
import {
  ConversationPolicyFields,
  conversationRow,
  matchesPolicy,
  type PolicyDrafts,
  type PolicyValues,
  policyKeys,
  policyChoiceSettled,
  routePolicyKey,
  readPolicyValues,
} from './ConversationPolicy';

type TriStateOverride = '' | 'true' | 'false';
type ForwardLongRepliesOverride = '' | 'on' | 'off';
type VoiceToggleField = 'voiceTranscription' | 'voiceTts';
type InspectorFieldKey = 'prompt' | 'persona' | 'voiceTranscription' | 'voiceTts' | 'forwardLongReplies';

const VOICE_TOGGLE_FIELDS: readonly VoiceToggleField[] = ['voiceTranscription', 'voiceTts'];

const VOICE_TOGGLE_CONFIG: Record<
  VoiceToggleField,
  {
    settingKey: 'conversation.voiceTranscription' | 'conversation.voiceTts';
    globalSettingKey: 'voiceTranscription.enabled' | 'socialV2.voice.tts.enabled';
    errorLabel: string;
    label: string;
    onOptionLabel: string;
    offOptionLabel: string;
    description: string;
  }
> = {
  voiceTranscription: {
    settingKey: 'conversation.voiceTranscription',
    globalSettingKey: 'voiceTranscription.enabled',
    errorLabel: '语音转文字',
    label: '单会话语音转文字',
    onOptionLabel: '开启（仅本会话转写）',
    offOptionLabel: '关闭（本会话不转写）',
    description:
      '默认关闭；对二代仿真（mimic）、chatonly 和 closed-agent 会话的入站 QQ 语音生效，在本地转写为文本。',
  },
  voiceTts: {
    settingKey: 'conversation.voiceTts',
    globalSettingKey: 'socialV2.voice.tts.enabled',
    errorLabel: '语音合成',
    label: '单会话语音合成',
    onOptionLabel: '开启（允许本会话合成语音）',
    offOptionLabel: '关闭（本会话禁用语音合成）',
    description:
      '默认关闭；仅对二代仿真（mimic）会话生效，允许通过本地语音合成工具说出语音，失败时自动退回文本。',
  },
};

const TriStateOverrideField: React.FC<{
  label: string;
  value: TriStateOverride;
  savedValue: TriStateOverride;
  globalEnabled: boolean;
  admitted: boolean;
  busy: boolean;
  onOptionLabel: string;
  offOptionLabel: string;
  description: string;
  onChange: (next: TriStateOverride) => void;
  onReset: () => void;
}> = ({
  label,
  value,
  savedValue,
  globalEnabled,
  admitted,
  busy,
  onOptionLabel,
  offOptionLabel,
  description,
  onChange,
  onReset,
}) => {
  const selectId = useId();
  return (
    <div className="space-y-1">
      <div className="flex items-center justify-between gap-2">
        <label htmlFor={selectId} className="block font-medium text-fg">
          {label}
        </label>
        {admitted && (value !== '' || savedValue !== '') && (
          <Button size="sm" variant="ghost" disabled={busy} onClick={onReset}>
            恢复跟随全局
          </Button>
        )}
      </div>
      <Select
        id={selectId}
        value={value}
        onChange={(e) => {
          const val = e.target.value;
          onChange(val === 'true' || val === 'false' ? val : '');
        }}
        disabled={!admitted}
      >
        <option value="">
          （跟随全局设置：当前{globalEnabled ? '开启' : '关闭'}）
        </option>
        <option value="true">{onOptionLabel}</option>
        <option value="false">{offOptionLabel}</option>
      </Select>
      <p className="text-micro text-fg-muted">
        {description}
        {!admitted ? ' 需先接入会话才可修改此项。' : ''}
      </p>
    </div>
  );
};

export const ConversationInspector: React.FC<{ conversationKey: string }> = ({
  conversationKey,
}) => {
  const { settings, setInspector, setInspectorDirty, openConfirm, pushToast, refreshLiveData } =
    useConsole();
  const promptInputId = useId();
  const personaSelectId = useId();
  const routeSelectId = useId();
  const forwardSelectId = useId();

  const [tab, setTab] = useState<'interact' | 'recovery' | 'settings'>('interact');
  const [inspection, setInspection] = useState<TurnInspection | null>(null);
  const turnHeading = useRef<HTMLDivElement>(null);
  const [loading, setLoading] = useState(true);
  const [loadNotice, setLoadNotice] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  // Tab 1 state
  const [stateDetail, setStateDetail] = useState<ConversationStateDetail | null>(null);
  const [initialPromptSaved, setInitialPromptSaved] = useState('');
  const [initialPromptDraft, setInitialPromptDraft] = useState('');

  // Tab 2 state
  const [sessionId, setSessionId] = useState<string | null>(null);
  const [turns, setTurns] = useState<TurnRecord[]>([]);
  const [gaps, setGaps] = useState<InboundGap[]>([]);
  const [outbox, setOutbox] = useState<SendOutboxBatch[]>([]);

  // Tab 3 state
  const [personas, setPersonas] = useState<PersonaListResponse['personas']>([]);
  const [savedPersona, setSavedPersona] = useState<string>('');
  const [draftPersona, setDraftPersona] = useState<string>('');
  const [routes, setRoutes] = useState<ModelRoutesResponse['routes']>([]);
  const [globalFirstRoute, setGlobalFirstRoute] = useState<string | null>(null);
  const [routeRow, setRouteRow] = useState<ModelRoutesResponse['conversations'][number] | null>(null);
  const [savedVoiceOverrides, setSavedVoiceOverrides] = useState<
    Record<VoiceToggleField, TriStateOverride>
  >({
    voiceTranscription: '',
    voiceTts: '',
  });
  const [draftVoiceOverrides, setDraftVoiceOverrides] = useState<
    Record<VoiceToggleField, TriStateOverride>
  >({
    voiceTranscription: '',
    voiceTts: '',
  });
  const [globalVoiceFallbacks, setGlobalVoiceFallbacks] = useState<
    Record<VoiceToggleField, boolean | null>
  >({
    voiceTranscription: null,
    voiceTts: null,
  });
  const [savedForwardLongReplies, setSavedForwardLongReplies] =
    useState<ForwardLongRepliesOverride>('');
  const [draftForwardLongReplies, setDraftForwardLongReplies] =
    useState<ForwardLongRepliesOverride>('');
  const [admitted, setAdmitted] = useState(false);
  const [policyValues, setPolicyValues] = useState<PolicyValues>({});
  const [policyDrafts, setPolicyDrafts] = useState<PolicyDrafts>({});
  const rejectedPolicies = useRef<PolicyValues>({});
  const [historyOpen, setHistoryOpen] = useState(false);
  const [historyEntries, setHistoryEntries] = useState<SettingsHistoryEntry[]>([]);
  const [historyLoading, setHistoryLoading] = useState(false);

  const loadSeqRef = useRef(0);
  const mountedRef = useRef(true);
  const editGenRef = useRef({
    prompt: 0,
    persona: 0,
    voiceTranscription: 0,
    voiceTts: 0,
    forwardLongReplies: 0,
  });
  const hasLoadedRef = useRef({
    prompt: false,
    persona: false,
    voiceTranscription: false,
    voiceTts: false,
    forwardLongReplies: false,
  });
  const savedRef = useRef({
    prompt: '',
    persona: '',
    voiceTranscription: '' as TriStateOverride,
    voiceTts: '' as TriStateOverride,
    forwardLongReplies: '' as ForwardLongRepliesOverride,
  });
  const draftRef = useRef({
    prompt: '',
    persona: '',
    voiceTranscription: '' as TriStateOverride,
    voiceTts: '' as TriStateOverride,
    forwardLongReplies: '' as ForwardLongRepliesOverride,
  });

  useEffect(() => {
    savedRef.current = {
      prompt: initialPromptSaved,
      persona: savedPersona,
      voiceTranscription: savedVoiceOverrides.voiceTranscription,
      voiceTts: savedVoiceOverrides.voiceTts,
      forwardLongReplies: savedForwardLongReplies,
    };
    draftRef.current = {
      prompt: initialPromptDraft,
      persona: draftPersona,
      voiceTranscription: draftVoiceOverrides.voiceTranscription,
      voiceTts: draftVoiceOverrides.voiceTts,
      forwardLongReplies: draftForwardLongReplies,
    };
  }, [
    initialPromptSaved,
    savedPersona,
    savedVoiceOverrides,
    savedForwardLongReplies,
    initialPromptDraft,
    draftPersona,
    draftVoiceOverrides,
    draftForwardLongReplies,
  ]);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const loadHistory = useCallback(async () => {
    setHistoryLoading(true);
    try {
      const res = await fetchConversationSettingsHistory(conversationKey);
      if (mountedRef.current) {
        setHistoryEntries(Array.isArray(res.entries) ? res.entries : []);
      }
    } catch (err) {
      if (mountedRef.current) {
        pushToast(err instanceof Error ? err.message : '读取会话设置历史失败', 'warn');
      }
    } finally {
      if (mountedRef.current) {
        setHistoryLoading(false);
      }
    }
  }, [conversationKey, pushToast]);

  const loadAll = useCallback(
    async (opts?: {
      forceSync?: InspectorFieldKey[];
      expectedGen?: Partial<Record<InspectorFieldKey, number>>;
      writtenPolicies?: PolicyDrafts;
    }) => {
      const seq = ++loadSeqRef.current;
      const startGen = { ...editGenRef.current };
      const expectedGen = opts?.expectedGen;
      const force = new Set(opts?.forceSync || []);
      setLoading(true);
      const [
        stateRes,
        promptRes,
        sessionsRes,
        turnsRes,
        gapsRes,
        outboxRes,
        personasRes,
        convSettingsRes,
        modelsRes,
      ] = await Promise.allSettled([
        fetchConversationState(conversationKey),
        fetchInitialPrompt(conversationKey),
        fetchSessions(),
        fetchTurns(),
        fetchInboundGaps(),
        fetchSendOutbox(conversationKey),
        fetchPersonasList(),
        fetchConversationSettings(),
        fetchModelRoutes(),
      ]);

      if (!mountedRef.current || seq !== loadSeqRef.current) return;

      const warnings: string[] = [];

      if (stateRes.status === 'fulfilled') {
        setStateDetail(stateRes.value);
      } else {
        warnings.push('唤醒状态');
      }

      if (promptRes.status === 'fulfilled') {
        const txt = promptRes.value.text || '';
        const prevSaved = savedRef.current.prompt;
        const wasLoaded = hasLoadedRef.current.prompt;
        hasLoadedRef.current.prompt = true;
        setInitialPromptSaved(txt);
        if (
          editGenRef.current.prompt === (expectedGen?.prompt ?? startGen.prompt) &&
          (force.has('prompt') || (!wasLoaded ? editGenRef.current.prompt === 0 : draftRef.current.prompt === prevSaved))
        ) {
          setInitialPromptDraft(txt);
        }
      } else {
        warnings.push('初始提示词');
      }

      if (sessionsRes.status === 'fulfilled') {
        const hit = sessionsRes.value.sessions.find((s) => s.key === conversationKey);
        setSessionId(hit?.sessionId || null);
      } else {
        warnings.push('当前会话');
      }

      if (turnsRes.status === 'fulfilled') {
        const recent = turnsRes.value.turns.filter((t) => t.key === conversationKey);
        const mergedTurns = [...recent];
        const seenIds = new Set(mergedTurns.map((t) => t.turnId));
        for (const p of turnsRes.value.paused || []) {
          if (p.key === conversationKey && !seenIds.has(p.turnId)) {
            mergedTurns.push({
              turnId: p.turnId,
              code: p.code,
              key: p.key,
              state: 'paused',
              pauseReason: p.reason,
              pauseDetail: p.detail ?? null,
            });
          }
        }
        mergedTurns.sort((a, b) => {
          const aPaused = a.pauseReason || a.state === 'paused' ? 1 : 0;
          const bPaused = b.pauseReason || b.state === 'paused' ? 1 : 0;
          if (aPaused !== bPaused) return bPaused - aPaused;
          return (b.beganAt ?? 0) - (a.beganAt ?? 0);
        });
        const pausedList = mergedTurns.filter((t) => t.pauseReason || t.state === 'paused');
        const otherList = mergedTurns
          .filter((t) => !t.pauseReason && t.state !== 'paused')
          .slice(0, 10);
        setTurns([...pausedList, ...otherList]);
      } else {
        warnings.push('轮次历史');
      }

      if (gapsRes.status === 'fulfilled') {
        const convGaps = gapsRes.value.gaps.filter((g) => g.conversation === conversationKey);
        convGaps.sort((a, b) => {
          const aUnres = a.status !== 'recovered' ? 1 : 0;
          const bUnres = b.status !== 'recovered' ? 1 : 0;
          if (aUnres !== bUnres) return bUnres - aUnres;
          return b.id - a.id;
        });
        const unresolved = convGaps.filter((g) => g.status !== 'recovered');
        const recovered = convGaps.filter((g) => g.status === 'recovered').slice(0, 5);
        setGaps([...unresolved, ...recovered]);
      } else {
        warnings.push('入站缺口');
      }

      if (outboxRes.status === 'fulfilled') {
        setOutbox(outboxRes.value.batches || []);
      } else {
        warnings.push('发件箱');
      }

      if (personasRes.status === 'fulfilled') {
        setPersonas(personasRes.value.personas || []);
        const cur = personasRes.value.overrides?.[conversationKey] || '';
        const prevSaved = savedRef.current.persona;
        const wasLoaded = hasLoadedRef.current.persona;
        hasLoadedRef.current.persona = true;
        setSavedPersona(cur);
        if (
          editGenRef.current.persona === (expectedGen?.persona ?? startGen.persona) &&
          (force.has('persona') || (!wasLoaded ? editGenRef.current.persona === 0 : draftRef.current.persona === prevSaved))
        ) {
          setDraftPersona(cur);
        }
      } else {
        warnings.push('人设列表');
      }

      if (modelsRes.status === 'fulfilled' && modelsRes.value.ok &&
          !modelsRes.value.error && !modelsRes.value.storeError &&
          Array.isArray(modelsRes.value.conversations) && Array.isArray(modelsRes.value.routes)) {
        setRoutes(modelsRes.value.routes || []);
        setGlobalFirstRoute(modelsRes.value.firstRoute ?? null);
        const row = modelsRes.value.conversations.find((c) => c.conversation === conversationKey);
        setRouteRow(row ?? null);
      } else {
        setRouteRow(null);
        warnings.push('模型路由');
      }

      if (convSettingsRes.status === 'fulfilled') {
        const view = convSettingsRes.value;
        const row = conversationRow(view, conversationKey);
        setAdmitted(row?.admitted === true);
        const values = readPolicyValues(view, conversationKey, rejectedPolicies.current);
        setPolicyValues(values);
        setPolicyDrafts((drafts) => {
          const next = { ...drafts };
          for (const key of policyKeys) {
            const current = values[key];
            const draft = next[key];
            if (!current || !draft) continue;
            if (policyChoiceSettled(key, current, draft.choice)) delete next[key];
            else if (opts?.writtenPolicies?.[key] && policyChoiceSettled(key, current, opts.writtenPolicies[key].choice)) {
              next[key] = { ...draft, baseline: current };
            }
          }
          return next;
        });
        for (const field of VOICE_TOGGLE_FIELDS) {
          const cfg = VOICE_TOGGLE_CONFIG[field];
          const entry = row?.settings?.[cfg.settingKey];
          const stored: TriStateOverride =
            entry?.stored === true ? 'true' : entry?.stored === false ? 'false' : '';
          if (entry?.stored === null && typeof entry?.value === 'boolean') {
            setGlobalVoiceFallbacks((prev) => ({ ...prev, [field]: entry.value as boolean }));
          }
          const prevSaved = savedRef.current[field];
          const wasLoaded = hasLoadedRef.current[field];
          hasLoadedRef.current[field] = true;
          setSavedVoiceOverrides((prev) => ({ ...prev, [field]: stored }));
          if (
            editGenRef.current[field] === (expectedGen?.[field] ?? startGen[field]) &&
            (force.has(field) ||
              (!wasLoaded
                ? editGenRef.current[field] === 0
                : draftRef.current[field] === prevSaved))
          ) {
            setDraftVoiceOverrides((prev) => ({ ...prev, [field]: stored }));
          }
        }
        const fwdEntry = row?.settings?.['conversation.forwardLongReplies'];
        const storedFwd: ForwardLongRepliesOverride =
          fwdEntry?.stored === 'on' || fwdEntry?.stored === 'off' ? fwdEntry.stored : '';
        const prevSavedFwd = savedRef.current.forwardLongReplies;
        const wasLoadedFwd = hasLoadedRef.current.forwardLongReplies;
        hasLoadedRef.current.forwardLongReplies = true;
        setSavedForwardLongReplies(storedFwd);
        if (
          editGenRef.current.forwardLongReplies ===
            (expectedGen?.forwardLongReplies ?? startGen.forwardLongReplies) &&
          (force.has('forwardLongReplies') ||
            (!wasLoadedFwd
              ? editGenRef.current.forwardLongReplies === 0
              : draftRef.current.forwardLongReplies === prevSavedFwd))
        ) {
          setDraftForwardLongReplies(storedFwd);
        }
      } else {
        setPolicyValues({});
        setAdmitted(false);
        warnings.push('单会话设置');
      }

      setLoadNotice(warnings.length > 0 ? `以下详情暂不可用：${warnings.join('、')}` : null);
      setLoading(false);
    },
    [conversationKey],
  );

  useEffect(() => {
    let cancelled = false;
    void Promise.resolve().then(() => {
      if (!cancelled) {
        void loadAll();
      }
    });
    return () => {
      cancelled = true;
    };
  }, [loadAll]);

  const promptDirty = initialPromptDraft !== initialPromptSaved;
  const personaDirty = draftPersona !== savedPersona;
  const routePolicy = policyValues[routePolicyKey];
  const savedRoute = routePolicy?.stored ?? '';
  const routeStoredNone = routePolicy?.storedNone ?? false;
  const routeDraft = policyDrafts[routePolicyKey];
  const draftRoute = routeDraft?.choice ?? savedRoute;
  const voiceOverridesDirty = VOICE_TOGGLE_FIELDS.some(
    (field) => draftVoiceOverrides[field] !== savedVoiceOverrides[field],
  );
  const forwardDirty = draftForwardLongReplies !== savedForwardLongReplies;
  const policyDirty = Object.keys(policyDrafts).length > 0;
  const policyUnavailable = policyKeys.some((key) => policyDrafts[key] &&
    (!policyValues[key] || (key === routePolicyKey && !policyValues[key]?.revision)));
  const policyConflict = policyKeys.some((key) => {
    const draft = policyDrafts[key];
    return draft && !matchesPolicy(policyValues[key], draft.baseline);
  });
  const saveBlocked = policyUnavailable || policyConflict || (loading && policyDirty);
  const hasAnyDirty = promptDirty || personaDirty || voiceOverridesDirty || forwardDirty || policyDirty;
  const handleSaveAll = async () => {
    if (busy || !hasAnyDirty || saveBlocked) return;
    const saveStartGen = { ...editGenRef.current };
    setBusy(true);
    let wroteAny = false;
    const forceSync: InspectorFieldKey[] = [];
    const errors: string[] = [];

    if (promptDirty) {
      try {
        await saveInitialPrompt(conversationKey, initialPromptDraft);
        wroteAny = true;
        if (editGenRef.current.prompt === saveStartGen.prompt) {
          forceSync.push('prompt');
          if (mountedRef.current) setInitialPromptSaved(initialPromptDraft);
        }
      } catch (err) {
        errors.push(
          `初始提示词：${err instanceof Error ? err.message : '保存失败'}`,
        );
      }
    }

    if (personaDirty) {
      try {
        const res = await assignConversationPersona(conversationKey, draftPersona || null);
        wroteAny = true;
        if (editGenRef.current.persona === saveStartGen.persona) {
          forceSync.push('persona');
          if (mountedRef.current) setSavedPersona(draftPersona);
        }
        if (Array.isArray(res.rebriefFailed) && res.rebriefFailed.length > 0) {
          pushToast(
            `人设已更新，但 ${res.rebriefFailed.length} 项会话重发引导未完成`,
            'warn',
          );
        }
      } catch (err) {
        errors.push(`人设：${err instanceof Error ? err.message : '保存失败'}`);
      }
    }

    for (const field of VOICE_TOGGLE_FIELDS) {
      const draftVal = draftVoiceOverrides[field];
      if (draftVal === savedVoiceOverrides[field]) continue;
      const cfg = VOICE_TOGGLE_CONFIG[field];
      try {
        if (draftVal === 'true' || draftVal === 'false') {
          await setConversationSetting(conversationKey, cfg.settingKey, draftVal === 'true');
        } else {
          await resetConversationSetting(conversationKey, cfg.settingKey);
        }
        wroteAny = true;
        if (editGenRef.current[field] === saveStartGen[field]) {
          forceSync.push(field);
          if (mountedRef.current) {
            setSavedVoiceOverrides((prev) => ({ ...prev, [field]: draftVal }));
          }
        }
      } catch (err) {
        errors.push(`${cfg.errorLabel}：${err instanceof Error ? err.message : '保存失败'}`);
      }
    }

    if (forwardDirty) {
      try {
        if (draftForwardLongReplies === 'on' || draftForwardLongReplies === 'off') {
          await setConversationSetting(
            conversationKey,
            'conversation.forwardLongReplies',
            draftForwardLongReplies,
          );
        } else {
          await resetConversationSetting(conversationKey, 'conversation.forwardLongReplies');
        }
        wroteAny = true;
        if (editGenRef.current.forwardLongReplies === saveStartGen.forwardLongReplies) {
          forceSync.push('forwardLongReplies');
          if (mountedRef.current) setSavedForwardLongReplies(draftForwardLongReplies);
        }
      } catch (err) {
        errors.push(`长回复合并转发：${err instanceof Error ? err.message : '保存失败'}`);
      }
    }

    const writtenPolicies: PolicyDrafts = {};
    let refreshPolicies = false;
    for (const key of policyKeys) {
      const draft = policyDrafts[key];
      if (!draft) continue;
      try {
        const latest = readPolicyValues(await fetchConversationSettings(), conversationKey, rejectedPolicies.current);
        if (!mountedRef.current) return;
        if (!matchesPolicy(latest[key], draft.baseline)) {
          setPolicyValues(latest);
          errors.push('会话设置已更改或暂不可用，请核对草稿');
          break;
        }
        const { choice, baseline } = draft;
        if (choice === '') {
          await resetConversationSetting(conversationKey, key, baseline.revision);
        } else {
          const value = key === routePolicyKey || key === 'conversation.search' ? choice : choice === 'true';
          await setConversationSetting(conversationKey, key, value, baseline.revision);
        }
        // Reset can restore the same unset revision that a prior conflict rejected.
        delete rejectedPolicies.current[key];
        writtenPolicies[key] = draft;
        wroteAny = true;
      } catch (err) {
        refreshPolicies = true;
        const stale = err instanceof ApiRequestError && err.status === 409 &&
          err.payload.code === 'settingsRevisionConflict';
        if (stale) rejectedPolicies.current[key] = draft.baseline;
        errors.push(stale ? '会话设置已在别处更改，请核对草稿' : '会话设置保存失败，请核对当前值');
        break;
      }
    }

    if (errors.length > 0) {
      pushToast(`部分或全部更改保存失败：${errors.join('；')}`, 'danger');
    } else if (wroteAny) {
      pushToast('已保存单会话更改', 'success');
    }

    if (wroteAny || refreshPolicies) {
      const safeForceSync = forceSync.filter((f) => editGenRef.current[f] === saveStartGen[f]);
      if (wroteAny) window.dispatchEvent(new CustomEvent('her-scope-updated', { detail: {} }));
      await loadAll({ forceSync: safeForceSync, expectedGen: saveStartGen, writtenPolicies });
      if (historyOpen) {
        void loadHistory();
      }
    }

    if (mountedRef.current) setBusy(false);
  };

  const stableSaveAll = useLatestCallback(handleSaveAll);

  useEffect(() => {
    setInspectorDirty(hasAnyDirty, {
      busy,
      hasValidationErrors: saveBlocked,
      onSave: hasAnyDirty && !saveBlocked ? stableSaveAll : undefined,
    });
    return () => setInspectorDirty(false);
  }, [
    hasAnyDirty, saveBlocked, setInspectorDirty, stableSaveAll, busy, policyDrafts,
    initialPromptDraft, draftPersona, draftVoiceOverrides, draftForwardLongReplies,
  ]);

  const handleDiscardAll = () => {
    setInitialPromptDraft(initialPromptSaved);
    setDraftPersona(savedPersona);
    setDraftVoiceOverrides(savedVoiceOverrides);
    setDraftForwardLongReplies(savedForwardLongReplies);
    setPolicyDrafts({});
  };

  const handleWakeNow = async () => {
    if (busy) return;
    setBusy(true);
    try {
      const res = await wakeConversation(conversationKey);
      pushToast(`已排队立即唤醒（reason=${res.reason}）`, 'success');
      const [sRes, oRes] = await Promise.allSettled([
        fetchConversationState(conversationKey),
        fetchSendOutbox(conversationKey),
      ]);
      if (mountedRef.current) {
        if (sRes.status === 'fulfilled') setStateDetail(sRes.value);
        if (oRes.status === 'fulfilled') setOutbox(oRes.value.batches || []);
      }
    } catch (err) {
      pushToast(err instanceof Error ? err.message : '触发唤醒失败', 'danger');
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  };

  const confirmSessionAction = (action: 'reset' | 'clearHistory') => {
    const clear = action === 'clearHistory';
    openConfirm({
      title: clear
        ? `清除 ${conversationKey} 的本地聊天记录？`
        : `重置 ${conversationKey} 的当前会话？`,
      description: clear
        ? '将重置当前会话并删除这个会话的本地聊天原文和搜索索引，旧的原文引用将失效。其他会话、提炼的记忆、运行日志和现有备份仍会保留。恢复旧的完整备份可能让这些聊天记录重新出现。'
        : '当前会话令牌将失效，社交状态将重置，可终止的轮次将取消。下次来信会建立新上下文，本地聊天记录仍会保留并可搜索。',
      confirmLabel: clear ? '确认清除' : '确认重置',
      danger: true,
      onConfirm: async () => {
        setBusy(true);
        try {
          if (clear) await clearConversationHistory(conversationKey);
          else await resetSession(conversationKey);
          pushToast(clear ? '本地聊天记录已清除' : '会话与状态已重置', 'success');
          window.dispatchEvent(new CustomEvent('her-scope-updated', { detail: {} }));
          await loadAll();
        } finally {
          if (mountedRef.current) setBusy(false);
        }
      },
    });
  };

  const handleResolveTurn = (turn: TurnRecord, action: 'abandon' | 'retry') => {
    const isSendUnresolved = turn.pauseReason === 'send-unresolved';
    openConfirm({
      title:
        action === 'abandon'
          ? '确认放弃暂停轮次？'
          : isSendUnresolved
            ? '确认带风险重试未决发送轮次？'
            : '确认重试该暂停轮次？',
      description:
        action === 'abandon'
          ? '放弃该轮次会关闭当前暂停状态并释放会话队列，无法恢复。'
          : isSendUnresolved
            ? '该轮次停在 send-unresolved 状态，外部发送结果可能已送达；确认重试可能导致重复发送。'
            : '确认后将把该暂停轮次的事件重新放回队列处理。',
      confirmLabel: action === 'abandon' ? '确认放弃' : '确认重试',
      danger: action === 'abandon' || isSendUnresolved,
      onConfirm: async () => {
        setBusy(true);
        try {
          await resolveTurn(turn.turnId, action, action === 'retry' && isSendUnresolved);
          pushToast(action === 'abandon' ? '已放弃该卡住轮次' : '已重试该轮次', 'success');
          window.dispatchEvent(new CustomEvent('her-scope-updated', { detail: {} }));
          await loadAll();
        } catch (err) {
          pushToast(err instanceof Error ? err.message : '处理轮次失败', 'danger');
        } finally {
          if (mountedRef.current) setBusy(false);
        }
      },
    });
  };

  const handleRetryGaps = async () => {
    if (busy) return;
    setBusy(true);
    try {
      const res = await retryInboundGaps(conversationKey);
      pushToast(`已重置 ${res.reset} 条入站消息缺口`, 'success');
      window.dispatchEvent(new CustomEvent('her-scope-updated', { detail: {} }));
      await loadAll();
    } catch (err) {
      pushToast(err instanceof Error ? err.message : '重试入站缺口失败', 'danger');
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  };

  const formatHistoryValue = (val: unknown, storedNone?: boolean): string => {
    if (val === undefined) return '（未定义）';
    if (val === null) return storedNone ? 'null（已设为空）' : 'null（无存储值）';
    if (typeof val === 'string') return val;
    return JSON.stringify(val);
  };

  const handleUndoSettingEntry = (entry: SettingsHistoryEntry) => {
    openConfirm({
      title: `撤销配置变更 ${entry.setting}？`,
      description: `将回退至修改前的值（${formatHistoryValue(entry.old, entry.oldStoredNone)}）。`,
      confirmLabel: '确认撤销',
      danger: true,
      onConfirm: async () => {
        const actionStartGen = { ...editGenRef.current };
        setBusy(true);
        try {
          await undoSetting(entry.entry);
          pushToast('已撤销该配置变更', 'success');
          const candidateSync: InspectorFieldKey[] =
            entry.setting === 'conversation.voiceTranscription'
                ? ['voiceTranscription']
                : entry.setting === 'conversation.voiceTts'
                  ? ['voiceTts']
                  : entry.setting === 'conversation.forwardLongReplies'
                    ? ['forwardLongReplies']
                    : [];
          const safeForceSync = candidateSync.filter(
            (f) => editGenRef.current[f] === actionStartGen[f],
          );
          window.dispatchEvent(new CustomEvent('her-scope-updated', { detail: {} }));
          await loadAll({ forceSync: safeForceSync, expectedGen: actionStartGen });
          await loadHistory();
        } catch (err) {
          pushToast(err instanceof Error ? err.message : '撤销配置变更失败', 'danger');
        } finally {
          if (mountedRef.current) setBusy(false);
        }
      },
    });
  };

  const handleRemoveFromScope = () => {
    openConfirm({
      title: `从允许范围移出会话 ${conversationKey}？`,
      description:
        '移出会立即吊销其会话凭据、清除该会话作用域配置并停止响应消息；需再次手动接入才会恢复。',
      confirmLabel: '确认移出',
      danger: true,
      onConfirm: async () => {
        setBusy(true);
        try {
          const res = await changeConversationScope(conversationKey, 'remove', true);
          pushToast(`已移出会话 ${conversationKey}`, 'success');
          if (res.liveRestart?.state === 'required') {
            persistLiveRestartBanner(res.liveRestart, null);
          }
          setInspectorDirty(false);
          window.dispatchEvent(
            new CustomEvent('her-scope-updated', { detail: { liveRestart: res.liveRestart } }),
          );
          await refreshLiveData();
          setInspector(null);
        } catch (err) {
          pushToast(err instanceof Error ? err.message : '移出会话失败', 'danger');
        } finally {
          if (mountedRef.current) setBusy(false);
        }
      },
    });
  };

  return (
    <div className="flex min-h-0 flex-1 flex-col">
      <div className="border-b border-hairline px-4 pt-2">
        <Tabs
          tabs={[
            { id: 'interact', label: '互动与状态' },
            { id: 'recovery', label: '恢复与队列' },
            { id: 'settings', label: '单会话设置' },
          ]}
          active={tab}
          onChange={(id) => setTab(id as 'interact' | 'recovery' | 'settings')}
          className="mb-0 border-b-0"
        />
      </div>

      <div className="flex-1 space-y-4 overflow-y-auto p-4 text-compact">
        {loading && !stateDetail ? (
          <div className="py-6 text-center text-fg-muted">读取会话详情中…</div>
        ) : null}

        {loadNotice && (
          <Callout tone="warn" role="status" compact>
            {loadNotice}
          </Callout>
        )}

        {tab === 'interact' && (
          <>
            <Card className="p-3 space-y-2.5">
              <div className="flex items-center justify-between">
                <div className="font-semibold text-fg">唤醒状态与控制</div>
                <Button size="sm" variant="primary" disabled={busy} onClick={() => void handleWakeNow()}>
                  <Zap className="h-3.5 w-3.5" />
                  立即唤醒
                </Button>
              </div>
              <dl className="grid grid-cols-2 gap-2 text-micro">
                <div>
                  <dt className="text-fg-muted">唤醒模式</dt>
                  <dd className="font-medium text-fg">
                    {stateDetail?.wakeConfig?.mode || '默认'}
                    {stateDetail?.wakeConfig?.infinite ? '（无限休眠）' : ''}
                  </dd>
                </div>
                <div>
                  <dt className="text-fg-muted">未读 / 最近 / 未回应唤醒</dt>
                  <dd className="tabular-nums text-fg">
                    {stateDetail?.unreadCount ?? 0} / {stateDetail?.recentCount ?? 0} /{' '}
                    {stateDetail?.wakeConfig?.noActionCount ?? 0}
                  </dd>
                </div>
                <div>
                  <dt className="text-fg-muted">上次唤醒原因</dt>
                  <dd className="truncate font-mono">{stateDetail?.lastWakeReason || '—'}</dd>
                </div>
                <div>
                  <dt className="text-fg-muted">下次预计唤醒</dt>
                  <dd className="truncate font-mono">{stateDetail?.wakeConfig?.sleepUntil || '—'}</dd>
                </div>
              </dl>
            </Card>

            <div className="space-y-1.5">
              <div className="flex items-center justify-between">
                <label htmlFor={promptInputId} className="font-semibold text-fg">
                  首轮初始提示词
                </label>
                {initialPromptDraft && (
                  <Button
                    size="sm"
                    variant="ghost"
                    onClick={() => {
                      editGenRef.current.prompt += 1;
                      setInitialPromptDraft('');
                    }}
                  >
                    清空草稿
                  </Button>
                )}
              </div>
              <Textarea
                id={promptInputId}
                rows={4}
                value={initialPromptDraft}
                onChange={(e) => {
                  editGenRef.current.prompt += 1;
                  setInitialPromptDraft(e.target.value);
                }}
                placeholder="为该会话下一次新建立时注入一次性引导说明…"
              />
            </div>
          </>
        )}

        {tab === 'recovery' && (
          <>
            <Card className="p-3 space-y-2">
              <div className="flex items-center justify-between">
                <div className="font-semibold text-fg">当前会话 ID</div>
                <Button size="sm" variant="secondary" disabled={busy} onClick={() => confirmSessionAction('reset')}>
                  <RefreshCw className="h-3.5 w-3.5" />
                  重置当前会话
                </Button>
              </div>
              <div className="font-mono text-micro text-fg-secondary break-all">
                {sessionId || '尚未建立当前会话'}
              </div>
              <p className="text-micro text-fg-secondary">重置会话和自动轮换都会保留可搜索的本地聊天记录。</p>
            </Card>

            <Card className="p-3 space-y-2">
              <div className="font-semibold text-fg">本地聊天记录</div>
              <p className="text-micro text-fg-secondary">
                仅清除 {conversationKey} 的聊天原文与搜索索引，同时重置当前会话。
              </p>
              <Button
                size="sm"
                variant="danger"
                disabled={busy}
                onClick={() => confirmSessionAction('clearHistory')}
              >
                清除本地聊天记录
              </Button>
            </Card>

            <Card className="p-3 space-y-2">
              <div ref={turnHeading} tabIndex={-1} className="font-semibold text-fg">近期与暂停轮次</div>
              {turns.length === 0 ? (
                <div className="text-micro text-fg-muted">暂无轮次记录</div>
              ) : (
                <div className="space-y-2">
                  {turns.map((turn) => (
                    <div
                      key={turn.turnId}
                      className="rounded-md border border-hairline p-2.5 space-y-1.5"
                    >
                      <div className="flex items-center justify-between gap-2">
                        <span className="font-mono font-medium">
                          {turn.code || turn.turnId?.slice(0, 10) || '—'}
                        </span>
                        <Badge tone={turn.pauseReason ? 'danger' : 'neutral'}>
                          {turn.pauseReason || turn.state}
                        </Badge>
                      </div>
                      {turn.key === conversationKey && <InspectTurnButton turn={turn} onOpen={setInspection} />}
                      {turn.pauseDetail && (
                        <div className="text-micro text-warn-fg break-all">
                          {turn.pauseDetail}
                        </div>
                      )}
                      {turn.sends && turn.sends.length > 0 && (
                        <div className="text-micro text-fg-muted tabular-nums">
                          {turn.sends.map((s) => (
                            <span key={s.batchId} className="mr-2">
                              批次 {s.batchId.slice(0, 8)} 已发 {s.sent}/{s.total}
                              {Array.isArray(s.unknown) && s.unknown.length > 0
                                ? ` · 未知 ${s.unknown.length}`
                                : ''}
                              {Array.isArray(s.pending) && s.pending.length > 0
                                ? ` · 待发 ${s.pending.length}`
                                : ''}
                            </span>
                          ))}
                        </div>
                      )}
                      {(turn.pauseReason || turn.state === 'paused') && (
                        <div className="flex items-center gap-2 pt-1">
                          <Button
                            size="sm"
                            variant="primary"
                            disabled={busy}
                            onClick={() => handleResolveTurn(turn, 'retry')}
                          >
                            重试
                          </Button>
                          <Button
                            size="sm"
                            variant="danger"
                            disabled={busy}
                            onClick={() => handleResolveTurn(turn, 'abandon')}
                          >
                            放弃
                          </Button>
                        </div>
                      )}
                    </div>
                  ))}
                </div>
              )}
            </Card>

            <Card className="p-3 space-y-2">
              <div className="flex items-center justify-between">
                <span className="font-semibold text-fg">入站消息缺口</span>
                {gaps.some((g) => g.status !== 'recovered') && (
                  <Button size="sm" variant="secondary" disabled={busy} onClick={() => void handleRetryGaps()}>
                    立即重试恢复
                  </Button>
                )}
              </div>
              {gaps.length === 0 ? (
                <div className="text-micro text-fg-muted">暂无入站缺口记录</div>
              ) : (
                gaps.map((gap) => (
                  <div
                    key={gap.id}
                    className="flex items-center justify-between rounded-md bg-subtle/60 px-2.5 py-1.5 text-micro"
                  >
                    <span className="truncate">{gap.reason || `#${gap.id}`}</span>
                    <Badge tone={gap.status === 'recovered' ? 'success' : 'warn'}>
                      {gap.status}
                    </Badge>
                  </div>
                ))
              )}
            </Card>

            <Card className="p-3 space-y-2">
              <div className="font-semibold text-fg">近期发送发件箱</div>
              {outbox.length === 0 ? (
                <div className="text-micro text-fg-muted">暂无发送批次记录</div>
              ) : (
                outbox.slice(0, 5).map((batch) => (
                  <div
                    key={batch.batchId}
                    className="flex items-center justify-between rounded-md bg-subtle/60 px-2.5 py-1.5 text-micro"
                  >
                    <span className="font-mono">{batch.batchId.slice(0, 12)}</span>
                    <span className="tabular-nums">
                      已发 {batch.sent}/{batch.total}
                      {Array.isArray(batch.unknown) && batch.unknown.length > 0
                        ? ` · 未知 ${batch.unknown.length}`
                        : ''}
                    </span>
                  </div>
                ))
              )}
            </Card>

            <Card className="p-3">
              <Button onClick={event => setInspection({ conversation: conversationKey, origin: event.currentTarget })}>
                <Eye aria-hidden className="h-3.5 w-3.5" />
                检视保留轮次
              </Button>
              {inspection?.conversation === conversationKey && (
                <RetainedTurnDialog {...inspection} fallback={turnHeading} onReturn={() => setInspection(null)} />
              )}
            </Card>
          </>
        )}

        {tab === 'settings' && (
          <>
            <div className="space-y-3">
              <div className="space-y-1">
                <label htmlFor={personaSelectId} className="block font-medium text-fg">
                  单会话人设覆盖
                </label>
                <Select
                  id={personaSelectId}
                  value={draftPersona}
                  onChange={(e) => {
                    editGenRef.current.persona += 1;
                    setDraftPersona(e.target.value);
                  }}
                >
                  <option value="">（跟随全局默认人设）</option>
                  {personas
                    .filter((p) => p.activeVersion !== null)
                    .map((p) => (
                      <option key={p.id} value={p.id}>
                        {p.name} (v{p.activeVersion})
                      </option>
                    ))}
                </Select>
              </div>

              <div className="space-y-1">
                <label htmlFor={routeSelectId} className="block font-medium text-fg">
                  单会话模型路由
                </label>
                <Select
                  id={routeSelectId}
                  mono
                  value={routePolicy || routeDraft ? draftRoute : '(unavailable)'}
                  onChange={(e) => {
                    if (!routePolicy?.revision) return;
                    const choice = e.target.value;
                    const next = { ...policyDrafts };
                    if (!busy && choice === savedRoute && (!routeDraft || matchesPolicy(routePolicy, routeDraft.baseline))) {
                      delete next[routePolicyKey];
                    } else {
                      next[routePolicyKey] = { choice, baseline: routeDraft?.baseline ?? routePolicy };
                    }
                    setPolicyDrafts(next);
                  }}
                  disabled={!admitted || !routePolicy?.revision || !routeRow?.admitted || loading}
                >
                  {!routePolicy && <option value="(unavailable)">暂不可用</option>}
                  <option value="">
                    {savedRoute || (routeDraft?.choice === '' && !routeStoredNone)
                      ? '（设为空：按路由链配置顺序，不跟随全局首选）'
                      : routeStoredNone
                        ? '（已设为空：按路由链配置顺序）'
                        : globalFirstRoute
                          ? `（跟随全局首选：${globalFirstRoute}）`
                          : '（跟随全局配置顺序）'}
                  </option>
                  {savedRoute && !routes.some((r) => r.id === savedRoute) && (
                    <option value={savedRoute}>{savedRoute}（不在当前路由链中）</option>
                  )}
                  {routeDraft?.choice && routeDraft.choice !== savedRoute &&
                    !routes.some((r) => r.id === routeDraft.choice) && (
                    <option value={routeDraft.choice}>{routeDraft.choice}（不在当前路由链中）</option>
                  )}
                  {routes.map((r) => (
                    <option key={r.id} value={r.id}>
                      {r.id} — {r.model} ({r.health.state})
                    </option>
                  ))}
                </Select>
                <p className="text-micro text-fg-muted">
                  {!routePolicy ? '当前值暂不可用。' : savedRoute
                    ? routeRow && !routeRow.inChain
                      ? `当前生效来源：本会话指定（${savedRoute}，不在当前路由链中，已回落${routeRow.order[0] ? `至 ${routeRow.order[0]}` : ''}）。`
                      : `当前生效来源：本会话指定（${savedRoute}）。`
                    : routeStoredNone
                      ? `当前生效来源：本会话已设为空（覆盖全局首选，按路由链配置顺序${routeRow?.order[0] ? `：${routeRow.order[0]}` : ''}）。`
                      : globalFirstRoute
                        ? `当前生效来源：全局首选（harness.firstRoute = ${globalFirstRoute}）${routeRow && !routeRow.inChain ? `（不在当前路由链中，已回落${routeRow.order[0] ? `至 ${routeRow.order[0]}` : ''}）` : ''}。`
                        : `当前生效来源：全局配置顺序${routeRow?.order[0] ? `（首条：${routeRow.order[0]}）` : ''}。`}
                  {routePolicy && !routePolicy.revision && ' 当前版本暂不可用，请刷新后编辑。'}
                </p>
              </div>

              <ConversationPolicyFields
                current={loading ? {} : policyValues}
                drafts={policyDrafts}
                firstRoute={routeRow?.admitted
                  ? routes.find((route) => route.id === routeRow.order?.[0])
                  : undefined}
                onChange={(key, value) => {
                  const saved = policyValues[key];
                  if (!saved) return;
                  const next = { ...policyDrafts };
                  if (!busy && value === saved.stored) delete next[key];
                  else next[key] = { choice: value, baseline: policyDrafts[key]?.baseline ?? saved };
                  setPolicyDrafts(next);
                }}
              />
              {policyUnavailable ? (
                <Callout compact tone="warn" role="alert">
                  会话设置暂不可用。草稿已保留。
                  <Button size="sm" disabled={busy || loading} onClick={() => void loadAll()}>
                    重新读取会话设置
                  </Button>
                </Callout>
              ) : policyConflict && (
                <Callout compact tone="warn" role="alert">
                  设置已在别处更改。草稿已保留，请核对当前值。
                  <Button size="sm" variant="secondary" disabled={busy} onClick={() => {
                    const next = { ...policyDrafts };
                    for (const key of policyKeys) {
                      const draft = next[key];
                      const current = policyValues[key];
                      if (draft && current) next[key] = { ...draft, baseline: current };
                    }
                    setPolicyDrafts(next);
                  }}>
                    核对后保留草稿
                  </Button>
                </Callout>
              )}

              {VOICE_TOGGLE_FIELDS.map((field) => {
                const cfg = VOICE_TOGGLE_CONFIG[field];
                const globalSetting = settings.find((s) => s.key === cfg.globalSettingKey);
                const globalEnabled =
                  typeof globalSetting?.value === 'boolean'
                    ? globalSetting.value
                    : (globalVoiceFallbacks[field] ?? false);
                return (
                  <TriStateOverrideField
                    key={field}
                    label={cfg.label}
                    value={draftVoiceOverrides[field]}
                    savedValue={savedVoiceOverrides[field]}
                    globalEnabled={globalEnabled}
                    admitted={admitted}
                    busy={busy}
                    onOptionLabel={cfg.onOptionLabel}
                    offOptionLabel={cfg.offOptionLabel}
                    description={cfg.description}
                    onChange={(next) => {
                      editGenRef.current[field] += 1;
                      setDraftVoiceOverrides((prev) => ({ ...prev, [field]: next }));
                    }}
                    onReset={() => {
                      editGenRef.current[field] += 1;
                      setDraftVoiceOverrides((prev) => ({ ...prev, [field]: '' }));
                    }}
                  />
                );
              })}

              <div className="space-y-1">
                <div className="flex items-center justify-between gap-2">
                  <label htmlFor={forwardSelectId} className="block font-medium text-fg">
                    单会话长回复合并转发
                  </label>
                  {admitted &&
                    (draftForwardLongReplies !== '' || savedForwardLongReplies !== '') && (
                      <Button
                        size="sm"
                        variant="ghost"
                        disabled={busy}
                        onClick={() => {
                          editGenRef.current.forwardLongReplies += 1;
                          setDraftForwardLongReplies('');
                        }}
                      >
                        恢复默认 (inherit)
                      </Button>
                    )}
                </div>
                <Select
                  id={forwardSelectId}
                  value={draftForwardLongReplies}
                  onChange={(e) => {
                    const val = e.target.value;
                    editGenRef.current.forwardLongReplies += 1;
                    setDraftForwardLongReplies(val === 'on' || val === 'off' ? val : '');
                  }}
                  disabled={!admitted}
                >
                  <option value="">inherit（默认：仅管理员私聊开启，其余会话关闭）</option>
                  <option value="on">on（始终将超长回复合并转发）</option>
                  <option value="off">off（始终发送普通文本气泡）</option>
                </Select>
                <p className="text-micro text-fg-muted">
                  超过 send.forwardLongReplies.minChars 的回复将合并为单层转发节点发送（仅在非禁言且未触及红线时允许回落分条文本）。
                  {!admitted ? ' 需先接入会话才可修改此项。' : ''}
                </p>
              </div>
            </div>

            <Card className="p-3 space-y-2">
              <div className="flex items-center justify-between">
                <span className="inline-flex items-center gap-1.5 font-medium text-fg">
                  <History className="h-3.5 w-3.5 text-fg-secondary" />
                  本会话设置历史与撤销
                </span>
                <Button
                  size="sm"
                  variant="ghost"
                  onClick={() => {
                    const next = !historyOpen;
                    setHistoryOpen(next);
                    if (next) void loadHistory();
                  }}
                >
                  {historyOpen ? '收起' : '查看历史'}
                </Button>
              </div>
              {historyOpen && (
                <div className="space-y-1.5">
                  {historyLoading ? (
                    <div className="text-micro text-fg-muted">读取变更历史中…</div>
                  ) : historyEntries.length === 0 ? (
                    <div className="text-micro text-fg-muted">暂无单会话设置历史</div>
                  ) : (
                    historyEntries.slice(0, 10).map((entry) => (
                      <div
                        key={String(entry.entry)}
                        className="flex items-center justify-between gap-2 rounded-md bg-subtle/60 px-2.5 py-1.5 text-micro"
                      >
                        <div className="min-w-0">
                          <div className="font-mono text-fg">{entry.setting}</div>
                          <div className="truncate text-fg-muted">
                            {formatHistoryValue(entry.old, entry.oldStoredNone)} →{' '}
                            {formatHistoryValue(entry.new, entry.newStoredNone)}
                          </div>
                        </div>
                        <Button
                          size="sm"
                          variant="ghost"
                          disabled={busy || policyKeys.some((key) =>
                            key === entry.setting && (loading || !policyValues[key] || policyConflict),
                          )}
                          onClick={() => handleUndoSettingEntry(entry)}
                        >
                          撤销
                        </Button>
                      </div>
                    ))
                  )}
                </div>
              )}
            </Card>

            <Card danger className="p-3 space-y-2">
              <div className="flex items-center gap-1.5 font-semibold text-danger-fg">
                <AlertTriangle className="h-3.5 w-3.5" />
                <span>危险操作</span>
              </div>
              <p className="text-micro text-fg-secondary">
                移出会话会将其从允许列表与实时服务列表移除并立即吊销凭据。
              </p>
              <Button size="sm" variant="danger" disabled={busy} onClick={handleRemoveFromScope}>
                移出会话
              </Button>
            </Card>
          </>
        )}
      </div>

      <footer className="flex shrink-0 items-center justify-between gap-2 border-t border-hairline bg-subtle/60 px-4 py-2.5 text-compact">
        {hasAnyDirty ? (
          <>
            <span className="text-micro font-medium text-accent-fg">有未保存的更改</span>
            <div className="flex items-center gap-2">
              <Button size="sm" variant="ghost" disabled={busy} onClick={handleDiscardAll}>
                放弃
              </Button>
              <Button
                size="sm"
                variant="primary"
                disabled={busy || saveBlocked}
                onClick={() => void handleSaveAll()}
              >
                保存
              </Button>
            </div>
          </>
        ) : (
          <div className="ml-auto">
            <Button size="sm" variant="secondary" onClick={() => setInspector(null)}>
              关闭
            </Button>
          </div>
        )}
      </footer>
    </div>
  );
};
